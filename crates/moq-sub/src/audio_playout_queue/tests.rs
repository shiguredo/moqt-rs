use shiguredo_moqt::loc::TimestampKind;

use super::*;

fn decoded_pcm(pts_us: i64, sample_frames: usize, sample_rate: u32) -> DecodedAudioFrame {
    DecodedAudioFrame {
        pcm: vec![0; 2 * sample_frames],
        sample_rate,
        channels: 2,
        location: None,
        pts_us,
        arrival_us: 0,
        decoded_us: 0,
        timestamp_kind: TimestampKind::WallClock,
    }
}

fn pcm(pts_us: i64, sample_frames: usize, decoded_at: Instant) -> PendingAudio {
    PendingAudio::new(decoded_pcm(pts_us, sample_frames, 48_000), decoded_at)
}

#[test]
fn pcm_budget_evicts_the_oldest_and_does_not_evict_for_an_oversized_chunk() {
    let mut queue = PlayoutQueue::default();
    let now = Instant::now();

    // 100 ms + 60 ms は境界に収まる。単体で 160 ms を超える音は今の 2 件を追い出さない。
    queue.push(pcm(1, 4_800, now), now);
    queue.push(pcm(2, 2_880, now), now);
    queue.push(pcm(3, 7_728, now), now);
    assert_eq!(queue.pending.len(), 2, "既に並んだ 2 件は残ること");
    assert_eq!(queue.pending_pcm, MAX_PENDING_PCM, "PCM の上限を含むこと");

    // 次に 20 ms 入れると、先頭の 100 ms を捨てて新しい方の 2 件を順に渡す。
    queue.push(pcm(4, 960, now), now);
    let points: Vec<_> = std::iter::from_fn(|| queue.pop_ready(now))
        .map(|(frame, _)| frame.pts_us)
        .collect();
    assert_eq!(points, [2, 4], "古い音から捨て、残った音の順序を守ること");
    assert_eq!(
        queue.pending_pcm,
        Duration::ZERO,
        "取り出した長さを引くこと"
    );
    assert_eq!(
        queue.drops,
        AudioPlayoutQueueDrops {
            overflow: 2,
            expired: 0,
            pcm: Duration::from_millis(261),
        },
        "大きすぎた 161 ms の音と、追い出した 100 ms の音を数えること"
    );
}

#[test]
fn a_low_sample_rate_chunk_longer_than_the_wait_budget_can_play() {
    let mut queue = PlayoutQueue::default();
    let now = Instant::now();
    // 低サンプルレートの AAC-LC を想定した 8 kHz の PCM は 1,024 サンプルで 128 ms。
    // 復号後の待ち時間は 0 なので、PCM 自体の長さが待ち時間上限を超えても捨てない。
    queue.push(PendingAudio::new(decoded_pcm(1, 1_024, 8_000), now), now);
    assert_eq!(
        queue.pending_pcm,
        Duration::from_millis(128),
        "128 ms の音を保持できること"
    );
    assert!(
        queue.pop_ready(now).is_some(),
        "長い音でも、待っていなければ再生へ渡すこと"
    );
    assert_eq!(
        queue.drops,
        AudioPlayoutQueueDrops::default(),
        "破棄に数えないこと"
    );
}

#[test]
fn chunk_limit_keeps_the_newest_even_when_the_pcm_is_short() {
    let mut queue = PlayoutQueue::default();
    let now = Instant::now();
    // 1 サンプルずつなら、件数を超えても PCM の長さの上限には達しない。
    for index in 0..=MAX_PENDING_AUDIO_FRAMES as i64 {
        queue.push(pcm(index, 1, now), now);
    }
    let points: Vec<_> = std::iter::from_fn(|| queue.pop_ready(now))
        .map(|(frame, _)| frame.pts_us)
        .collect();
    assert_eq!(
        points,
        (1..=MAX_PENDING_AUDIO_FRAMES as i64).collect::<Vec<_>>(),
        "件数の上限でも先頭の古い音だけを捨てること"
    );
    assert_eq!(queue.drops.overflow, 1, "件数上限の破棄を数えること");
}

#[test]
fn dequeue_discards_only_excess_local_wait_without_more_input() {
    let mut queue = PlayoutQueue::default();
    let first_decoded_at = Instant::now();
    let next_decoded_at = first_decoded_at + Duration::from_millis(1);
    // 送信時刻が後退したとしても、PTS は待ち時間の判定に使わない。
    queue.push(pcm(9_000_000, 960, first_decoded_at), first_decoded_at);
    queue.push(pcm(1_000_000, 960, next_decoded_at), next_decoded_at);

    // それ以上入力せずに取り出す。最初の音は 121 ms 待ったが、後の音は 120 ms でまだ間に合う。
    let resumed_at = next_decoded_at + MAX_DECODED_WAIT;
    let (frame, wait) = queue
        .pop_ready(resumed_at)
        .expect("上限ちょうどの音は返ること");
    assert_eq!(frame.pts_us, 1_000_000, "古い PTS だけでは捨てないこと");
    assert_eq!(wait, MAX_DECODED_WAIT, "復号完了から取り出すまでを測ること");
    assert!(
        queue.pop_ready(resumed_at).is_none(),
        "期限切れの音を返さないこと"
    );
    assert_eq!(
        queue.drops,
        AudioPlayoutQueueDrops {
            overflow: 0,
            expired: 1,
            pcm: Duration::from_millis(20),
        },
        "期限切れで捨てた音を容量上限とは別に数えること"
    );
}

#[test]
fn push_attributes_expiry_before_checking_the_pcm_budget() {
    let mut queue = PlayoutQueue::default();
    let first_decoded_at = Instant::now();
    queue.push(pcm(1, 7_680, first_decoded_at), first_decoded_at);

    let now = first_decoded_at + MAX_DECODED_WAIT + Duration::from_millis(1);
    // 長く待ってから送出された音も、既に溜まって期限に達した音も、容量超過には数えない。
    queue.push(pcm(2, 960, first_decoded_at), now);
    queue.push(pcm(3, 960, now), now);
    let (frame, wait) = queue.pop_ready(now).expect("新しく復号された音は返ること");
    assert_eq!(frame.pts_us, 3, "期限切れの音を積み直さないこと");
    assert_eq!(wait, Duration::ZERO, "復帰後の新しい音は待っていないこと");
    assert_eq!(
        queue.drops,
        AudioPlayoutQueueDrops {
            overflow: 0,
            expired: 2,
            pcm: Duration::from_millis(180),
        },
        "古い音の待ち時間による破棄を容量超過と区別すること"
    );
}

#[test]
fn channel_disconnects_when_the_last_sender_or_the_receiver_is_dropped() {
    let (sender, receiver) = channel();
    let other_sender = sender.clone();
    drop(sender);
    assert!(
        matches!(receiver.try_recv(), Err(mpsc::TryRecvError::Empty)),
        "送信側が残っていること"
    );
    drop(other_sender);
    assert!(
        matches!(receiver.try_recv(), Err(mpsc::TryRecvError::Disconnected)),
        "最後の送信側が閉じたこと"
    );

    let (sender, receiver) = channel();
    drop(receiver);
    let now = Instant::now();
    assert!(
        !sender.send(pcm(1, 960, now).frame, now),
        "再生停止後は配送を続けないこと"
    );
}
