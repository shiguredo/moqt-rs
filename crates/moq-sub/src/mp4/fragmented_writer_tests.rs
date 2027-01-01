//! mp4 の fragmented writer の単体テスト

use std::path::PathBuf;

use shiguredo_mp4::TrackKind;
use shiguredo_mp4::boxes::{PsshBox, SampleEncryptionInfo, SampleEntry};

use super::*;
use crate::locmaf::test_support::{
    SAMPLE_DURATION, TEST_KID, TIMESCALE, WIDEVINE_SYSTEM_ID, opus_sample_entry,
    protected_opus_sample_entry, protected_vp8_sample_entry, read_fmp4_file, subsample, tenc_box,
    test_pssh,
};

/// テストで使う音声の timescale (48 kHz)
const AUDIO_TIMESCALE: u32 = 48_000;
/// テストで使う音声の 1 sample の尺 (20 ms)
const AUDIO_DURATION: u32 = 960;

/// テストごとに一意な出力パスを作る
fn output_path(name: &str) -> PathBuf {
    std::env::temp_dir().join(format!(
        "moq-sub-fragmented-{name}-{}.mp4",
        std::process::id()
    ))
}

/// per-sample IV と sub-sample map を持つ sample を作る
fn encrypted_sample(
    timestamp: u64,
    duration: u32,
    data: &[u8],
    iv: Vec<u8>,
    subsamples: Vec<shiguredo_mp4::boxes::Subsample>,
) -> FragmentedSample {
    FragmentedSample {
        timestamp,
        duration,
        keyframe: true,
        data: data.to_vec().into(),
        encryption_info: Some(SampleEncryptionInfo {
            iv,
            subsamples,
            kid: None,
            constant_iv: None,
        }),
    }
}

/// 保護された映像トラックのセットアップを作る
fn protected_video_setup(pssh_boxes: Vec<PsshBox>) -> Setup {
    Setup {
        video: Some(VideoSetup {
            codec: "vp8".to_string(),
            fps: 30.0,
            width: 640,
            height: 360,
            sample_entry: Some(protected_vp8_sample_entry(
                *b"cenc",
                tenc_box(8, None, None),
            )),
        }),
        audio: None,
        fragmented: true,
        pssh_boxes,
    }
}

/// 保護された録画が CENC のメタデータと pssh を書き出すこと
///
/// draft-einarsson-moq-locmaf-02 §13: 保護された track は per-sample の `senc` / `saiz` /
/// `saio` を moof に持ち、`tenc` と `pssh` は init segment に入る。
#[test]
fn fragmented_recording_writes_cenc_metadata_and_pssh() {
    let path = output_path("cenc");
    std::fs::remove_file(&path).ok();
    let pssh = test_pssh(WIDEVINE_SYSTEM_ID, b"widevine");
    let recorder = Recorder::start(path.clone(), protected_video_setup(vec![pssh.clone()]))
        .expect("録画を開始できること");
    let sender = recorder.sender();
    assert!(sender.is_fragmented(), "fragmented MP4 で書くこと");
    sender.fragmented_chunk(
        TrackId::Video,
        TIMESCALE,
        vec![encrypted_sample(
            0,
            SAMPLE_DURATION,
            b"keyframe",
            vec![1; 8],
            vec![subsample(2, 6)],
        )],
    );
    sender.fragmented_chunk(
        TrackId::Video,
        TIMESCALE,
        vec![encrypted_sample(
            u64::from(SAMPLE_DURATION),
            SAMPLE_DURATION,
            b"delta",
            vec![2; 8],
            vec![subsample(1, 4)],
        )],
    );
    recorder.finish().expect("録画を確定できること");

    let recorded = read_fmp4_file(&path);
    assert_eq!(
        recorded.tracks,
        vec![TrackKind::Video],
        "映像だけを書くこと"
    );
    assert_eq!(
        recorded.pssh_boxes,
        vec![pssh],
        "init segment に CMAF Header の pssh を引き継ぐこと"
    );
    assert_eq!(recorded.samples.len(), 2, "2 sample を書くこと");
    assert_eq!(
        recorded.samples[0].timestamp, 0,
        "ソースの DTS をそのまま書くこと"
    );
    assert_eq!(
        recorded.samples[1].timestamp,
        u64::from(SAMPLE_DURATION),
        "2 つ目の DTS を duration の累積で書くこと"
    );
    assert_eq!(recorded.samples[0].data, b"keyframe");
    assert_eq!(recorded.samples[1].data, b"delta");
    assert_eq!(
        recorded.samples[0].encryption_info,
        Some(SampleEncryptionInfo {
            iv: vec![1; 8],
            subsamples: vec![subsample(2, 6)],
            kid: None,
            constant_iv: None,
        }),
        "per-sample の IV と sub-sample map を読み戻せること"
    );
    assert_eq!(
        recorded.samples[1].encryption_info,
        Some(SampleEncryptionInfo {
            iv: vec![2; 8],
            subsamples: vec![subsample(1, 4)],
            kid: None,
            constant_iv: None,
        }),
        "2 つ目の sample の暗号化情報も読み戻せること"
    );
    // sample entry は最初の sample にだけ載る
    let entry = recorded.samples[0]
        .sample_entry
        .as_ref()
        .expect("最初の sample は CMAF Header の sample entry を持つこと");
    let SampleEntry::Encv(encv_box) = entry else {
        panic!("保護された映像の sample entry は encv であること: {entry:?}");
    };
    let tenc = encv_box
        .sinf_box
        .schi_box
        .as_ref()
        .and_then(|schi_box| schi_box.tenc_box.as_ref())
        .expect("tenc を持つこと");
    assert_eq!(tenc.default_is_protected, 1, "保護された track であること");
    assert_eq!(tenc.default_kid, TEST_KID, "KID が入力と同じであること");
    assert!(
        recorded.samples[1].sample_entry.is_none(),
        "2 つ目以降の sample は sample entry を持たないこと"
    );
    std::fs::remove_file(&path).ok();
}

/// 録画する全 track の最初の chunk が揃うまでファイルを作らないこと
///
/// fragmented MP4 の init segment は全 track の sample entry が揃ってから書く。
#[test]
fn fragmented_recording_waits_for_every_first_chunk() {
    let path = output_path("waiting");
    std::fs::remove_file(&path).ok();
    let setup = Setup {
        video: Some(VideoSetup {
            codec: "vp8".to_string(),
            fps: 30.0,
            width: 640,
            height: 360,
            sample_entry: Some(protected_vp8_sample_entry(
                *b"cenc",
                tenc_box(8, None, None),
            )),
        }),
        audio: Some(AudioSetup {
            sample_rate: 48_000,
            channels: 1,
            codec: "opus".to_string(),
            sample_entry: Some(protected_opus_sample_entry(
                *b"cenc",
                tenc_box(8, None, None),
            )),
        }),
        fragmented: true,
        pssh_boxes: Vec::new(),
    };
    let recorder = Recorder::start(path.clone(), setup).expect("録画を開始できること");
    let sender = recorder.sender();
    // 音声の最初の chunk だけを送り、映像の最初の chunk を送らない
    sender.fragmented_chunk(
        TrackId::Audio,
        AUDIO_TIMESCALE,
        vec![encrypted_sample(
            0,
            AUDIO_DURATION,
            b"audio",
            vec![3; 8],
            Vec::new(),
        )],
    );
    recorder.finish().expect("録画を確定できること");
    assert!(
        !path.exists(),
        "全 track の最初の chunk が揃うまでファイルを作らないこと"
    );
}

/// 最初の chunk が届かないまま上限に達したら録画を失敗させること
///
/// 全 track の最初の chunk が揃うまでファイルを書かない設計のため、揃わないまま
/// 保持し続けるとメモリを消費し尽くす。上限に達したら、欠落した track を持つ録画を
/// 黙って作らずに失敗させる。
#[test]
fn fragmented_recording_fails_when_a_first_chunk_never_arrives() {
    let path = output_path("pending-cap");
    std::fs::remove_file(&path).ok();
    let setup = Setup {
        video: Some(VideoSetup {
            codec: "vp8".to_string(),
            fps: 30.0,
            width: 640,
            height: 360,
            sample_entry: Some(protected_vp8_sample_entry(
                *b"cenc",
                tenc_box(8, None, None),
            )),
        }),
        audio: Some(AudioSetup {
            sample_rate: 48_000,
            channels: 1,
            codec: "opus".to_string(),
            sample_entry: Some(protected_opus_sample_entry(
                *b"cenc",
                tenc_box(8, None, None),
            )),
        }),
        fragmented: true,
        pssh_boxes: Vec::new(),
    };
    let recorder = Recorder::start(path.clone(), setup).expect("録画を開始できること");
    let sender = recorder.sender();
    // 映像だけを上限を超えて送り、音声の最初の chunk を送らない
    for index in 0..=super::MAX_PENDING_CHUNKS {
        sender.fragmented_chunk(
            TrackId::Video,
            90_000,
            vec![encrypted_sample(
                3_000 * u64::from(index as u32),
                3_000,
                b"video",
                vec![1; 8],
                Vec::new(),
            )],
        );
    }
    assert!(
        recorder.finish().is_err(),
        "最初の chunk が揃わないまま上限に達したら録画を失敗させること"
    );
    assert!(
        !path.exists(),
        "欠落した track を持つ録画ファイルを作らないこと"
    );
}

/// 遅れて始まる track の最初の sample の尺に開始の差を加えること
///
/// 既存の `Mp4FileMuxer` 経路と同じ規則で A/V の開始時刻を揃える。`Fmp4SegmentMuxer` は
/// tfdt を 0 から始めるため、最初の sample の duration を差の分だけ伸ばして相対時刻を
/// 保つ。
#[test]
fn fragmented_recording_aligns_the_first_duration_of_a_late_track() {
    let path = output_path("align");
    std::fs::remove_file(&path).ok();
    let setup = Setup {
        video: Some(VideoSetup {
            codec: "vp8".to_string(),
            fps: 30.0,
            width: 640,
            height: 360,
            sample_entry: Some(protected_vp8_sample_entry(
                *b"cenc",
                tenc_box(8, None, None),
            )),
        }),
        audio: Some(AudioSetup {
            sample_rate: 48_000,
            channels: 1,
            codec: "opus".to_string(),
            sample_entry: Some(protected_opus_sample_entry(
                *b"cenc",
                tenc_box(8, None, None),
            )),
        }),
        fragmented: true,
        pssh_boxes: Vec::new(),
    };
    let recorder = Recorder::start(path.clone(), setup).expect("録画を開始できること");
    let sender = recorder.sender();
    // 音声は 0 から、映像は 1 秒 (90 kHz の 90,000) から始まる
    sender.fragmented_chunk(
        TrackId::Audio,
        AUDIO_TIMESCALE,
        vec![encrypted_sample(
            0,
            AUDIO_DURATION,
            b"audio",
            vec![3; 8],
            Vec::new(),
        )],
    );
    sender.fragmented_chunk(
        TrackId::Video,
        TIMESCALE,
        vec![encrypted_sample(
            u64::from(TIMESCALE),
            SAMPLE_DURATION,
            b"video",
            vec![4; 8],
            Vec::new(),
        )],
    );
    recorder.finish().expect("録画を確定できること");

    let recorded = read_fmp4_file(&path);
    let audio = recorded
        .samples
        .iter()
        .find(|sample| sample.kind == TrackKind::Audio)
        .expect("音声の sample を読めること");
    let video = recorded
        .samples
        .iter()
        .find(|sample| sample.kind == TrackKind::Video)
        .expect("映像の sample を読めること");
    assert_eq!(
        audio.duration, AUDIO_DURATION,
        "基準時刻の音声は尺を変えないこと"
    );
    assert_eq!(
        video.duration,
        SAMPLE_DURATION + TIMESCALE,
        "1 秒遅れて始まる映像の最初の尺に開始の差を加えること"
    );
    std::fs::remove_file(&path).ok();
}

/// 最初の chunk が届く前に放棄した映像を録画対象から外すこと
///
/// 0 でない composition time offset を持つ track は録画しない。映像の最初の chunk が
/// 届かない間は音声を保持し、放棄されたら音声だけで録画を始める。
#[test]
fn fragmented_recording_drops_an_abandoned_video_track() {
    let path = output_path("abandon");
    std::fs::remove_file(&path).ok();
    let setup = Setup {
        video: Some(VideoSetup {
            codec: "vp8".to_string(),
            fps: 30.0,
            width: 640,
            height: 360,
            sample_entry: Some(protected_vp8_sample_entry(
                *b"cenc",
                tenc_box(8, None, None),
            )),
        }),
        audio: Some(AudioSetup {
            sample_rate: 48_000,
            channels: 1,
            codec: "opus".to_string(),
            sample_entry: Some(protected_opus_sample_entry(
                *b"cenc",
                tenc_box(8, None, None),
            )),
        }),
        fragmented: true,
        pssh_boxes: Vec::new(),
    };
    let recorder = Recorder::start(path.clone(), setup).expect("録画を開始できること");
    let sender = recorder.sender();
    sender.fragmented_chunk(
        TrackId::Audio,
        AUDIO_TIMESCALE,
        vec![encrypted_sample(
            0,
            AUDIO_DURATION,
            b"audio",
            vec![5; 8],
            Vec::new(),
        )],
    );
    sender.abandon_video();
    recorder.finish().expect("録画を確定できること");

    let recorded = read_fmp4_file(&path);
    assert_eq!(
        recorded.tracks,
        vec![TrackKind::Audio],
        "放棄した映像を録画対象から外すこと"
    );
    assert_eq!(recorded.samples.len(), 1, "音声だけを書くこと");
    assert_eq!(recorded.samples[0].data, b"audio");
    std::fs::remove_file(&path).ok();
}

/// cbcs の constant IV と full-sample 暗号化を fragmented MP4 に書くこと
///
/// draft-einarsson-moq-locmaf-02 §13.1: `cbcs` は per-sample IV を持たず、constant IV と
/// パターンを tenc に持つ。sub-sample map が無い sample は暗号化情報の全フィールドが空に
/// なり、読み戻しても同じ値になる。
#[test]
fn fragmented_recording_writes_cbcs_constant_iv_without_subsamples() {
    let path = output_path("cbcs-full");
    std::fs::remove_file(&path).ok();
    let constant_iv = vec![0x55; 16];
    let setup = Setup {
        video: Some(VideoSetup {
            codec: "vp8".to_string(),
            fps: 30.0,
            width: 640,
            height: 360,
            sample_entry: Some(protected_vp8_sample_entry(
                *b"cbcs",
                tenc_box(0, Some(constant_iv.clone()), Some((1, 9))),
            )),
        }),
        audio: None,
        fragmented: true,
        pssh_boxes: Vec::new(),
    };
    let recorder = Recorder::start(path.clone(), setup).expect("録画を開始できること");
    let sender = recorder.sender();
    sender.fragmented_chunk(
        TrackId::Video,
        TIMESCALE,
        vec![FragmentedSample {
            timestamp: 0,
            duration: SAMPLE_DURATION,
            keyframe: true,
            data: b"keyframe".to_vec().into(),
            encryption_info: Some(SampleEncryptionInfo {
                iv: Vec::new(),
                subsamples: Vec::new(),
                kid: None,
                constant_iv: None,
            }),
        }],
    );
    recorder.finish().expect("録画を確定できること");

    let recorded = read_fmp4_file(&path);
    assert_eq!(recorded.samples.len(), 1, "1 sample を書くこと");
    assert_eq!(
        recorded.samples[0].encryption_info,
        Some(SampleEncryptionInfo {
            iv: Vec::new(),
            subsamples: Vec::new(),
            kid: None,
            constant_iv: None,
        }),
        "補助情報の無い sample は全フィールドが空の暗号化情報として読み戻すこと"
    );
    let entry = recorded.samples[0]
        .sample_entry
        .as_ref()
        .expect("最初の sample は sample entry を持つこと");
    let SampleEntry::Encv(encv_box) = entry else {
        panic!("保護された映像の sample entry は encv であること: {entry:?}");
    };
    let tenc = encv_box
        .sinf_box
        .schi_box
        .as_ref()
        .and_then(|schi_box| schi_box.tenc_box.as_ref())
        .expect("tenc を持つこと");
    assert_eq!(
        tenc.default_per_sample_iv_size, 0,
        "constant IV の track は per-sample IV を持たないこと"
    );
    assert_eq!(
        tenc.default_constant_iv.as_deref(),
        Some(constant_iv.as_slice()),
        "constant IV を引き継ぐこと"
    );
    assert_eq!(
        tenc.default_crypt_byte_block.map(|value| value.get()),
        Some(1),
        "パターン値を引き継ぐこと"
    );
    assert_eq!(
        tenc.default_skip_byte_block.map(|value| value.get()),
        Some(9),
        "パターン値を引き継ぐこと"
    );
    std::fs::remove_file(&path).ok();
}

/// cbcs の constant IV と sub-sample map を fragmented MP4 に書くこと
///
/// draft-einarsson-moq-locmaf-02 §15.8: per-sample IV が無く sub-sample map がある場合も
/// `senc` / `saiz` / `saio` を書き、読み戻した暗号化情報に sub-sample map が残る。
#[test]
fn fragmented_recording_writes_cbcs_subsamples() {
    let path = output_path("cbcs-subsamples");
    std::fs::remove_file(&path).ok();
    let setup = Setup {
        video: Some(VideoSetup {
            codec: "vp8".to_string(),
            fps: 30.0,
            width: 640,
            height: 360,
            sample_entry: Some(protected_vp8_sample_entry(
                *b"cbcs",
                tenc_box(0, Some(vec![0x66; 16]), Some((1, 9))),
            )),
        }),
        audio: None,
        fragmented: true,
        pssh_boxes: Vec::new(),
    };
    let recorder = Recorder::start(path.clone(), setup).expect("録画を開始できること");
    let sender = recorder.sender();
    sender.fragmented_chunk(
        TrackId::Video,
        TIMESCALE,
        vec![FragmentedSample {
            timestamp: 0,
            duration: SAMPLE_DURATION,
            keyframe: true,
            data: b"keyframe".to_vec().into(),
            encryption_info: Some(SampleEncryptionInfo {
                iv: Vec::new(),
                subsamples: vec![subsample(2, 6)],
                kid: None,
                constant_iv: None,
            }),
        }],
    );
    recorder.finish().expect("録画を確定できること");

    let recorded = read_fmp4_file(&path);
    assert_eq!(
        recorded.samples[0].encryption_info,
        Some(SampleEncryptionInfo {
            iv: Vec::new(),
            subsamples: vec![subsample(2, 6)],
            kid: None,
            constant_iv: None,
        }),
        "sub-sample map が入力と同じであること"
    );
    std::fs::remove_file(&path).ok();
}

/// 保護されていない track を保護された track と一緒に fragmented MP4 で書くこと
///
/// 保護の有無で録画対象を変えない。保護されていない track の sample は
/// `encryption_info` を持たないまま書く。
#[test]
fn fragmented_recording_mixes_protected_and_clear_tracks() {
    let path = output_path("mixed");
    std::fs::remove_file(&path).ok();
    let setup = Setup {
        video: Some(VideoSetup {
            codec: "vp8".to_string(),
            fps: 30.0,
            width: 640,
            height: 360,
            sample_entry: Some(protected_vp8_sample_entry(
                *b"cenc",
                tenc_box(8, None, None),
            )),
        }),
        audio: Some(AudioSetup {
            sample_rate: 48_000,
            channels: 1,
            codec: "opus".to_string(),
            sample_entry: Some(opus_sample_entry()),
        }),
        fragmented: true,
        pssh_boxes: Vec::new(),
    };
    let recorder = Recorder::start(path.clone(), setup).expect("録画を開始できること");
    let sender = recorder.sender();
    sender.fragmented_chunk(
        TrackId::Video,
        TIMESCALE,
        vec![encrypted_sample(
            0,
            SAMPLE_DURATION,
            b"video",
            vec![6; 8],
            Vec::new(),
        )],
    );
    sender.fragmented_chunk(
        TrackId::Audio,
        AUDIO_TIMESCALE,
        vec![FragmentedSample {
            timestamp: 0,
            duration: AUDIO_DURATION,
            keyframe: true,
            data: b"audio".to_vec().into(),
            encryption_info: None,
        }],
    );
    recorder.finish().expect("録画を確定できること");

    let recorded = read_fmp4_file(&path);
    assert_eq!(recorded.tracks.len(), 2, "映像と音声の 2 track を書くこと");
    let video = recorded
        .samples
        .iter()
        .find(|sample| sample.kind == TrackKind::Video)
        .expect("映像の sample を読めること");
    let audio = recorded
        .samples
        .iter()
        .find(|sample| sample.kind == TrackKind::Audio)
        .expect("音声の sample を読めること");
    assert!(
        video.encryption_info.is_some(),
        "保護された映像は暗号化情報を持つこと"
    );
    assert!(
        audio.encryption_info.is_none(),
        "保護されていない音声は暗号化情報を持たないこと"
    );
    assert_eq!(audio.data, b"audio");
    let entry = audio
        .sample_entry
        .as_ref()
        .expect("音声の sample entry を持つこと");
    assert!(
        matches!(entry, SampleEntry::Opus(_)),
        "音声は CMAF Header の平文 sample entry を使うこと"
    );
    std::fs::remove_file(&path).ok();
}
