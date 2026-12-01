//! 復号済みの音声を再生スレッドへ渡し、予約前に溜まった音を古い順に捨てる。

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use crate::decoder::DecodedAudioFrame;

/// PCM の長さだけでは制限できない短いフレームや空の復号出力に対する件数上限
pub const MAX_PENDING_AUDIO_FRAMES: usize = 64;

/// 予約前に保持する PCM の長さの上限 (通常の 20 ms の音で 8 件分)
///
/// 8 kHz の AAC-LC などは 1 チャンクの PCM が 120 ms より長い。待ち時間の上限と分け、
/// 長いチャンクでも復号後の待ちが短い間は再生できるようにする。
const MAX_PENDING_PCM: Duration = Duration::from_millis(160);

/// 復号を終えてから予約へ渡すまでの待ち時間の上限
const MAX_DECODED_WAIT: Duration = Duration::from_millis(120);

/// 復号済み音声の送り先
///
/// CLI の再生には [`channel`] を使う。再生以外で全フレームを読む呼び出し側は
/// `std::sync::mpsc::Sender` を変換して渡せる。
#[derive(Clone)]
pub struct AudioFrameSender(AudioFrameDestination);

#[derive(Clone)]
enum AudioFrameDestination {
    Channel(mpsc::Sender<DecodedAudioFrame>),
    Playout(Arc<PlayoutSender>),
}

impl From<mpsc::Sender<DecodedAudioFrame>> for AudioFrameSender {
    fn from(sender: mpsc::Sender<DecodedAudioFrame>) -> Self {
        Self(AudioFrameDestination::Channel(sender))
    }
}

impl AudioFrameSender {
    /// 再生側が閉じていなければ `true`。滞留対策で捨てても送出を止めない。
    pub(crate) fn send(&self, frame: DecodedAudioFrame, decoded_at: Instant) -> bool {
        match &self.0 {
            AudioFrameDestination::Channel(sender) => sender.send(frame).is_ok(),
            AudioFrameDestination::Playout(sender) => {
                let pending = PendingAudio::new(frame, decoded_at);
                let mut queue = sender.queue.lock().expect("audio queue lock poisoned");
                if queue.receiver_closed {
                    return false;
                }
                queue.push(pending, Instant::now());
                true
            }
        }
    }
}

/// 満杯時に新しい音を残す、CLI の再生用チャネルを作る
///
/// 通常の有界チャネルでは、満杯時に送信待ちになるか、新しい音を捨てる。ここでは受信側が
/// 止まっていても先頭の古い音を捨てるため、キューを短いロックで共有する。復号、予約、SDL への
/// 投入をロックの外で行い、音を取り出すまで送信側を待たせない。
pub fn channel() -> (AudioFrameSender, AudioPlayoutReceiver) {
    let queue = Arc::new(Mutex::new(PlayoutQueue::default()));
    let sender = PlayoutSender {
        queue: Arc::clone(&queue),
    };
    (
        AudioFrameSender(AudioFrameDestination::Playout(Arc::new(sender))),
        AudioPlayoutReceiver { queue },
    )
}

/// 最後の送信側が閉じたことを受信側に伝える
struct PlayoutSender {
    queue: Arc<Mutex<PlayoutQueue>>,
}

impl Drop for PlayoutSender {
    fn drop(&mut self) {
        let mut queue = self.queue.lock().expect("audio queue lock poisoned");
        queue.sender_closed = true;
    }
}

/// CLI の再生スレッドが使う音声チャネルの受信側
pub struct AudioPlayoutReceiver {
    queue: Arc<Mutex<PlayoutQueue>>,
}

impl AudioPlayoutReceiver {
    /// 次の音と、復号完了から取り出すまでの単調時計で測った時間を返す
    ///
    /// 後続の音が届かないときにも、待ち時間の上限を超えた音は返さない。
    /// 送信側が閉じた場合も、期限内の音を取り出し終えてから `Disconnected` になる。
    pub fn try_recv(&self) -> Result<(DecodedAudioFrame, Duration), mpsc::TryRecvError> {
        let mut queue = self.queue.lock().expect("audio queue lock poisoned");
        queue
            .pop_ready(Instant::now())
            .ok_or(if queue.sender_closed {
                mpsc::TryRecvError::Disconnected
            } else {
                mpsc::TryRecvError::Empty
            })
    }

    /// 再生予約前に捨てた音の累計を返す
    pub fn drops(&self) -> AudioPlayoutQueueDrops {
        self.queue.lock().expect("audio queue lock poisoned").drops
    }
}

impl Drop for AudioPlayoutReceiver {
    fn drop(&mut self) {
        let pending = {
            let mut queue = self.queue.lock().expect("audio queue lock poisoned");
            queue.receiver_closed = true;
            queue.pending_pcm = Duration::ZERO;
            std::mem::take(&mut queue.pending)
        };
        drop(pending);
    }
}

/// 再生予約前に捨てた音の累計
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AudioPlayoutQueueDrops {
    /// PCM の合計またはチャンク数の上限で捨てた件数
    pub overflow: u64,
    /// 復号完了からの待ち時間の上限で捨てた件数
    pub expired: u64,
    /// 両方の理由で捨てた音の長さの合計
    pub pcm: Duration,
}

struct PendingAudio {
    frame: DecodedAudioFrame,
    decoded_at: Instant,
    duration: Duration,
}

impl PendingAudio {
    fn new(frame: DecodedAudioFrame, decoded_at: Instant) -> Self {
        // サンプル数から保持する PCM の長さを求める。PTS の間隔は欠落や時計補正で変わる。
        let duration = if frame.channels == 0 || frame.sample_rate == 0 {
            Duration::ZERO
        } else {
            let frames = frame.pcm.len() / usize::from(frame.channels);
            // キューの上限を過大に使わないよう、長さの端数はナノ秒単位で切り上げる。
            let nanos = (frames as u128 * 1_000_000_000).div_ceil(u128::from(frame.sample_rate));
            Duration::from_nanos(u64::try_from(nanos).unwrap_or(u64::MAX))
        };
        Self {
            frame,
            decoded_at,
            duration,
        }
    }

    fn wait_at(&self, now: Instant) -> Duration {
        now.saturating_duration_since(self.decoded_at)
    }
}

#[derive(Default)]
struct PlayoutQueue {
    pending: VecDeque<PendingAudio>,
    pending_pcm: Duration,
    drops: AudioPlayoutQueueDrops,
    sender_closed: bool,
    receiver_closed: bool,
}

impl PlayoutQueue {
    fn push(&mut self, audio: PendingAudio, now: Instant) {
        self.discard_expired(now);
        if audio.wait_at(now) > MAX_DECODED_WAIT {
            // 復号直後の処理が長引いた音は、待機している新しい音を追い出さない。
            self.record_expired(audio.duration);
            return;
        }
        if audio.duration > MAX_PENDING_PCM {
            // 単体で上限を超える音を入れるために、既に待機している音まで捨てない。
            self.record_overflow(audio.duration);
            return;
        }
        while self.pending.len() >= MAX_PENDING_AUDIO_FRAMES
            || self.pending_pcm.saturating_add(audio.duration) > MAX_PENDING_PCM
        {
            let oldest = self.pop_front().expect("the new audio fits alone");
            self.record_overflow(oldest.duration);
        }
        self.pending_pcm += audio.duration;
        self.pending.push_back(audio);
    }

    fn pop_ready(&mut self, now: Instant) -> Option<(DecodedAudioFrame, Duration)> {
        self.discard_expired(now);
        let audio = self.pop_front()?;
        let wait = audio.wait_at(now);
        Some((audio.frame, wait))
    }

    fn pop_front(&mut self) -> Option<PendingAudio> {
        let audio = self.pending.pop_front()?;
        self.pending_pcm -= audio.duration;
        Some(audio)
    }

    fn discard_expired(&mut self, now: Instant) {
        // パイプラインは共有の復号器を保持したまま配送するので、復号完了の順に積まれる。
        while self
            .pending
            .front()
            .is_some_and(|audio| audio.wait_at(now) > MAX_DECODED_WAIT)
        {
            let oldest = self.pop_front().expect("the audio queue has a head");
            self.record_expired(oldest.duration);
        }
    }

    fn record_overflow(&mut self, pcm: Duration) {
        self.drops.overflow = self.drops.overflow.saturating_add(1);
        self.drops.pcm = self.drops.pcm.saturating_add(pcm);
    }

    fn record_expired(&mut self, pcm: Duration) {
        self.drops.expired = self.drops.expired.saturating_add(1);
        self.drops.pcm = self.drops.pcm.saturating_add(pcm);
    }
}

#[cfg(test)]
mod tests;
