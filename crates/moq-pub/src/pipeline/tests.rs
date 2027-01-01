//! pipeline の単体テストと統合テストの入口

use super::*;

use shiguredo_moqt::fetch_cache::CachedObject;
use shiguredo_moqt::loc::{LocProperty, LocPropertyValue, PROP_TIMESTAMP};

// `--cache-duration` の既定値は告知値の期待に使う
use crate::cli::DEFAULT_CACHE_DURATION_MS;

/// テスト用の設定を、接続先 URL を指定して組み立てる
///
/// `--url` と `--namespace` の 2 つは既存のテストと統合テストで共通に使う。統合テストは
/// `TestPeerServer` のアドレスを渡し、ピアを必要としない単体テストは既定の
/// `127.0.0.1:4443` を指す URL を渡す。
fn config_for_url(url: &str, extra: &[&str]) -> Config {
    let mut args = vec!["--url", url, "--namespace", "moq-example"];
    args.extend_from_slice(extra);
    crate::cli::parse_args(&args)
        .expect("オプションの解析に成功すること")
        .expect("設定が返ること")
}

/// `--namespace moq-example` を含むテスト用の設定を組み立てる
fn config_with(extra: &[&str]) -> Config {
    config_for_url("moqt://127.0.0.1:4443", extra)
}

/// フィールド列から Track Namespace を作る
///
/// `--namespace moq-example` は §8.8 の表現として `["moq", "example"]` の 2 フィールドになる。
fn namespace(fields: &[&str]) -> TrackNamespace {
    TrackNamespace::new(
        fields
            .iter()
            .map(|field| field.as_bytes().to_vec())
            .collect(),
    )
    .expect("テスト用の namespace を作れること")
}

/// cmaf の Event Message box が version 1 の絶対時刻と track 内で単調増加する id を持つこと
///
/// draft-ietf-moq-cmsf-02 §3.7.5 (Event messages): `--emsg-value` の省略時は box の
/// `value` を空文字列にし、`message_data` は CLI の Base64 を decode した値を使う。
/// `id` は track 内で 0 から単調増加し、`presentation_time` は Object の timestamp を
/// track の timescale で表した絶対時刻 (version 1) にする。
#[test]
fn cmaf_emsg_state_emits_monotonic_ids_and_absolute_times() {
    let mut state = CmafEmsgState {
        scheme_id_uri: "urn:example:emsg".to_string(),
        value: None,
        message_data: vec![0x01, 0x02],
        next_id: 0,
    };
    let first_bytes = state
        .encode_next(90_000, 90_000)
        .expect("1 つ目の Event Message box を組み立てられること");
    let (first, _) = moq_codec::emsg::EventMessage::decode_box(&first_bytes)
        .expect("1 つ目の Event Message box を decode できること");
    assert_eq!(first.version(), 1, "version 1 の絶対時刻であること");
    assert_eq!(first.flags, 0, "flags が 0 であること");
    assert_eq!(first.scheme_id_uri, "urn:example:emsg");
    assert_eq!(first.value, "", "value を省略した場合は空文字列にすること");
    assert_eq!(
        first.timescale, 90_000,
        "timescale が track のものであること"
    );
    assert_eq!(
        first.presentation_time,
        moq_codec::emsg::EventMessagePresentationTime::Absolute(90_000),
        "presentation_time が Object の timestamp の絶対時刻であること"
    );
    assert_eq!(first.event_duration, 0, "event_duration が 0 であること");
    assert_eq!(first.id, 0, "最初の id が 0 であること");
    assert_eq!(
        first.message_data,
        vec![0x01, 0x02],
        "message_data が CLI の値であること"
    );

    let second_bytes = state
        .encode_next(180_000, 90_000)
        .expect("2 つ目の Event Message box を組み立てられること");
    let (second, _) = moq_codec::emsg::EventMessage::decode_box(&second_bytes)
        .expect("2 つ目の Event Message box を decode できること");
    assert_eq!(second.id, 1, "id が 0 から単調増加すること");
    assert_eq!(
        second.presentation_time,
        moq_codec::emsg::EventMessagePresentationTime::Absolute(180_000),
        "2 つ目の presentation_time も Object の timestamp であること"
    );
}

/// cmaf の chunk に prft を付けるのは live capture だけであること
///
/// live capture の cmaf の tfdt だけが Unix epoch マイクロ秒であり、prft で壁時計を
/// 伝える。再エンコードの cmaf は入力 track のメディア時刻を tfdt に使うため、
/// Object の payload は moof から始まる (prft を付けない)。
#[test]
fn cmaf_chunks_carry_prft_only_for_live_capture() {
    let config = config_with(&["--packaging", "cmaf", "--no-video"]);
    assert_eq!(config.packaging, Packaging::Cmaf, "cmaf で配信すること");
    let inputs = PreparedInputs {
        mp4_reader: None,
        reencode_reader: None,
        cmaf_reader: None,
        cmaf_audio_reader: None,
    };

    let mut live = new_cmaf_audio_track(
        &config,
        &PreparedAudioEncoder {
            encoder: None,
            samples_per_frame: Some(960),
            // live capture の音声は PROP_TIMESCALE を載せず、tfdt が epoch マイクロ秒になる
            timescale: None,
            config_bytes: Some(Vec::new()),
        },
        None,
    )
    .expect("live capture の音声 track を組み立てられること");
    let (payload, tfdt) = match &mut live.writer {
        DeferredTrackWriter::Cmaf(writer) => writer
            .write(&[0x01], live.duration, true, 1_700_000_000_000_000)
            .expect("live capture の chunk を組み立てられること"),
        DeferredTrackWriter::Locmaf(_) => panic!("cmaf の writer であること"),
    };
    assert_eq!(
        payload.get(4..8),
        Some(b"prft".as_slice()),
        "live capture の Object は prft から始まること"
    );
    let (prft, _) =
        moq_codec::prft::ProducerReferenceTime::decode(&payload).expect("prft を解析できること");
    assert_eq!(
        prft.media_time, tfdt,
        "prft の media_time が tfdt と一致すること"
    );
    assert!(
        moq_codec::prft::is_live_capture_flags(prft.flags),
        "prft の flags が live capture の値であること"
    );

    let mut reencode = new_cmaf_audio_track(
        &config,
        &PreparedAudioEncoder {
            encoder: None,
            samples_per_frame: Some(960),
            // 再エンコードの音声は入力 track の timescale を持ち、tfdt が壁時計ではない
            timescale: Some(48_000),
            config_bytes: Some(Vec::new()),
        },
        None,
    )
    .expect("再エンコードの音声 track を組み立てられること");
    let (payload, _) = match &mut reencode.writer {
        DeferredTrackWriter::Cmaf(writer) => writer
            .write(&[0x01], reencode.duration, true, 48_000)
            .expect("再エンコードの chunk を組み立てられること"),
        DeferredTrackWriter::Locmaf(_) => panic!("cmaf の writer であること"),
    };
    assert_eq!(
        payload.get(4..8),
        Some(b"moof".as_slice()),
        "再エンコードの Object は moof から始まること"
    );

    // 映像も同じ規則である。live capture は prft を付け、再エンコードは付けない
    let video_config = config_with(&["--packaging", "cmaf", "--no-audio"]);
    let mut live_video = new_cmaf_video_track(
        &video_config,
        &inputs,
        &PreparedVideoEncoder {
            encoder: Some(encoder::VideoEncoder::Vp8(
                encoder::vpx::VpxEncoder::new(encoder::vpx::VpxCodec::Vp8, 64, 64, 30, 200, 60)
                    .expect("VP8 エンコーダを生成できること"),
            )),
            // live capture の映像は PROP_TIMESCALE を載せず、tfdt が epoch マイクロ秒になる
            timescale: None,
            reencode_timescale: None,
            encode_width: 64,
            encode_height: 64,
            encode_fps: 30,
        },
        None,
    )
    .expect("live capture の映像 track を組み立てられること");
    let (payload, _) = match &mut live_video.writer {
        DeferredTrackWriter::Cmaf(writer) => writer
            .write(&[0x01], live_video.duration, true, 1_700_000_000_000_000)
            .expect("live capture の映像 chunk を組み立てられること"),
        DeferredTrackWriter::Locmaf(_) => panic!("cmaf の writer であること"),
    };
    assert_eq!(
        payload.get(4..8),
        Some(b"prft".as_slice()),
        "live capture の映像 Object は prft から始まること"
    );

    let mut reencode_video = new_cmaf_video_track(
        &video_config,
        &inputs,
        &PreparedVideoEncoder {
            encoder: Some(encoder::VideoEncoder::Vp8(
                encoder::vpx::VpxEncoder::new(encoder::vpx::VpxCodec::Vp8, 64, 64, 30, 200, 60)
                    .expect("VP8 エンコーダを生成できること"),
            )),
            // 再エンコードの映像は入力 track の timescale を持ち、tfdt が壁時計ではない
            timescale: Some(90_000),
            reencode_timescale: Some(90_000),
            encode_width: 64,
            encode_height: 64,
            encode_fps: 30,
        },
        None,
    )
    .expect("再エンコードの映像 track を組み立てられること");
    let (payload, _) = match &mut reencode_video.writer {
        DeferredTrackWriter::Cmaf(writer) => writer
            .write(&[0x01], reencode_video.duration, true, 90_000)
            .expect("再エンコードの映像 chunk を組み立てられること"),
        DeferredTrackWriter::Locmaf(_) => panic!("cmaf の writer であること"),
    };
    assert_eq!(
        payload.get(4..8),
        Some(b"moof".as_slice()),
        "再エンコードの映像 Object は moof から始まること"
    );
}

/// ライブ LOCMAF の映像暗号化が復号で元に戻ること
///
/// H.264 の SPS と IDR を含むサンプルを CENC で暗号化し、clear の範囲が変わらず、
/// 復号すると元のサンプルに戻ることを確かめる。
#[test]
fn live_locmaf_video_encryption_round_trips() {
    use shiguredo_mp4::bitstream::h264::{H264SampleEntryConfig, LengthSize, build_avc1_box};

    const SPS: &[u8] = &[
        0x67, 0x64, 0x00, 0x1e, 0xac, 0xd9, 0x40, 0xa0, 0x3d, 0xb0, 0x11, 0x00, 0x00, 0x03, 0x00,
        0x01, 0x00, 0x00, 0x03, 0x00, 0x32, 0x0f, 0x16, 0x2d, 0x96,
    ];
    const PPS: &[u8] = &[0x68, 0xeb, 0xe3, 0xcb, 0x22, 0xc0];

    let entry = SampleEntry::Avc1(
        build_avc1_box(
            &[SPS.to_vec()],
            &[PPS.to_vec()],
            &H264SampleEntryConfig {
                length_size: LengthSize::from_length_size_minus_one(3)
                    .expect("4 バイトの長さプレフィックスであること"),
            },
        )
        .expect("H.264 の sample entry を作れること"),
    );

    // SPS (非 VCL) と IDR (VCL) を 4 バイト長で連結する
    let mut sample = Vec::new();
    for nalu in [SPS, PPS, &[0x65u8; 50]] {
        sample.extend_from_slice(
            &u32::try_from(nalu.len())
                .expect("NAL の長さが u32 に収まること")
                .to_be_bytes(),
        );
        sample.extend_from_slice(nalu);
    }

    let encryption = test_live_encryption();
    let mut track = test_video_track(entry, &encryption);
    assert_video_encryption_round_trips(&mut track, &encryption, &sample, "H.264 の IDR");
}

/// 映像サンプルの暗号化と復号が往復することを確かめる補助
///
/// `track` の subsample 状態を使い、暗号化で clear の範囲が変わらないことと、復号で
/// 元のサンプルに戻ることを確かめる。`case` はテスト対象の名前で、失敗時のメッセージに
/// だけ使う。
fn assert_video_encryption_round_trips(
    track: &mut CmafVideoTrack,
    encryption: &LiveEncryption,
    sample: &[u8],
    case: &str,
) {
    let (payload, cenc) = test_encrypt_video_sample(track, encryption, sample)
        .unwrap_or_else(|e| panic!("{case} の映像サンプルを暗号化できること: {e}"));

    let map = cenc
        .subsample_map
        .as_ref()
        .unwrap_or_else(|| panic!("{case}: subsample map を持つこと"));
    assert_eq!(
        map.counts.len(),
        1,
        "{case}: LOCMAF の cenc は 1 サンプル 1 エントリであること"
    );
    // AV1 / VP9 は 16 バイト単位で保護する。H.264 / H.265 は VCL NAL のスライス
    // ヘッダを clear にした残りを保護するため、protected が 16 の倍数になるとは限らない
    let block_aligned = !matches!(track.subsample, Some(VideoSubsampleState::Nal { .. }));

    // clear の範囲が暗号化で変わらないことを確かめつつ、subsample を復元する
    let mut data_offset = 0usize;
    let mut subsamples = Vec::new();
    for subsample_index in 0..usize::from(map.counts[0]) {
        let clear = map.bytes_of_clear_data[subsample_index];
        let protected = map.bytes_of_protected_data[subsample_index];
        let clear_end = data_offset + usize::from(clear);
        assert_eq!(
            &payload[data_offset..clear_end],
            &sample[data_offset..clear_end],
            "{case}: clear の範囲が暗号化で変わらないこと"
        );
        if block_aligned {
            assert_eq!(
                usize::try_from(protected).unwrap_or(usize::MAX) % 16,
                0,
                "{case}: protected の長さが 16 の倍数であること"
            );
        }
        subsamples.push(Subsample {
            bytes_of_clear_data: clear,
            bytes_of_protected_data: protected,
        });
        data_offset = clear_end + usize::try_from(protected).unwrap_or(usize::MAX);
    }
    assert_eq!(
        data_offset,
        sample.len(),
        "{case}: subsample の合計がサンプル長と一致すること"
    );
    // 保護区間が無いサンプル (16 バイト未満のタイル / フレームや、VCL NAL を含まない
    // サンプル) は全体が clear になり、暗号化してもバイト列は変わらない
    let protected_total: usize = subsamples
        .iter()
        .map(|subsample| usize::try_from(subsample.bytes_of_protected_data).unwrap_or(usize::MAX))
        .sum();
    if protected_total == 0 {
        assert_eq!(
            payload, sample,
            "{case}: 保護区間が無ければ暗号文は平文と同じであること"
        );
    } else {
        assert_ne!(payload, sample, "{case}: 暗号文が平文と異なること");
    }

    let sample_encryption = SampleEncryption {
        iv: cenc.initialization_vectors.clone(),
        subsamples,
    };
    let decrypted = cenc::decrypt_sample(
        &encryption.key,
        &encryption.track,
        &sample_encryption,
        &payload,
    )
    .unwrap_or_else(|e| panic!("{case}: 復号できること: {e}"));
    assert_eq!(
        decrypted, sample,
        "{case}: 復号すると元のサンプルに戻ること"
    );
}

/// テスト用の ClearKey 暗号化設定を作る
fn test_live_encryption() -> LiveEncryption {
    const KID: [u8; 16] = [0x42; 16];
    const KEY: [u8; 16] = [0x24; 16];
    let track = TrackEncryption::cenc(KID, LIVE_CLEARKEY_PER_SAMPLE_IV_SIZE)
        .expect("8 バイト IV の cenc を作れること");
    LiveEncryption {
        key: ClearKey::new(KID, KEY),
        tenc: live_tenc_defaults(&track),
        track,
        pssh: moq_cenc::mp4::clear_key_pssh(KID),
    }
}

/// テスト用の映像 track を作る
///
/// track の `codec` は暗号化の経路では使わないが、sample entry と食い違わないよう
/// entry から決める。
fn test_video_track(entry: SampleEntry, encryption: &LiveEncryption) -> CmafVideoTrack {
    let codec = match &entry {
        SampleEntry::Avc1(_) => VideoCodec::H264,
        SampleEntry::Hvc1(_) | SampleEntry::Hev1(_) => VideoCodec::H265,
        SampleEntry::Av01(_) => VideoCodec::Av1,
        SampleEntry::Vp09(_) => VideoCodec::Vp9,
        _ => panic!("暗号化に対応した映像の sample entry であること"),
    };
    let subsample = video_subsample_state(&entry);
    let protected = protect_entry(&entry, encryption).expect("sample entry を保護できること");
    CmafVideoTrack {
        from_encoder: true,
        sample_entry: Some(protected),
        codec,
        timescale: 90_000,
        duration: 3_000,
        writer: DeferredTrackWriter::Locmaf(LocmafWriter::new()),
        subsample,
        emsg: None,
    }
}

/// テスト用に 1 サンプル分の映像を暗号化する
///
/// `track` の subsample 状態を更新しながら 1 サンプルを暗号化する。
fn test_encrypt_video_sample(
    track: &mut CmafVideoTrack,
    encryption: &LiveEncryption,
    sample: &[u8],
) -> Result<(Vec<u8>, LocmafCenc)> {
    let subsamples = track
        .subsample
        .as_mut()
        .expect("テスト用 track は subsample 状態を持つこと")
        .subsamples(sample)?;
    encrypt_locmaf_sample(encryption, sample, subsamples)
}

/// テスト用に AV1 の sample entry を組み立てる
///
/// `config_obus` は AV1 の Sequence Header OBU を含む config OBUs である。
fn test_av1_sample_entry(config_obus: &[u8]) -> SampleEntry {
    use shiguredo_mp4::bitstream::av1::{Av1SampleEntryConfig, build_av01_box_from_config_obus};

    SampleEntry::Av01(
        build_av01_box_from_config_obus(
            config_obus,
            &Av1SampleEntryConfig {
                initial_presentation_delay_minus_one: None,
            },
        )
        .expect("AV1 の sample entry を作れること"),
    )
}

/// テスト用に VP9 の sample entry を組み立てる
///
/// `header` は解像度を含むキーフレームの VP9 frame header である。
fn test_vp9_sample_entry(header: &shiguredo_mp4::bitstream::vp9::Vp9FrameHeader) -> SampleEntry {
    use shiguredo_mp4::bitstream::vp9::{Vp9FrameSize, Vp9SampleEntryConfig, build_vp09_box};

    let Vp9FrameSize::Resolved { width, height } = header.frame_size else {
        panic!("キーフレームの frame size が header に載っていること");
    };
    SampleEntry::Vp09(
        build_vp09_box(
            header,
            &Vp9SampleEntryConfig {
                level: Vp9SampleEntryConfig::LEVEL_UNDEFINED,
                colour_primaries: Vp9SampleEntryConfig::COLOUR_PRIMARIES_UNSPECIFIED,
                transfer_characteristics:
                    Vp9SampleEntryConfig::TRANSFER_CHARACTERISTICS_UNSPECIFIED,
                matrix_coefficients: Vp9SampleEntryConfig::MATRIX_COEFFICIENTS_UNSPECIFIED,
                width: u16::try_from(width).expect("VP9 の幅が u16 に収まること"),
                height: u16::try_from(height).expect("VP9 の高さが u16 に収まること"),
            },
        )
        .expect("VP9 の sample entry を作れること"),
    )
}

/// 実エンコーダの AV1 出力で暗号化と復号が往復すること
///
/// libaom で 2 フレームをエンコードし、1 フレーム目 (キーフレーム、Sequence Header を
/// 含む) と 2 フレーム目 (inter frame) のそれぞれについて、subsample の合計がサンプル
/// 長と一致し、復号で元に戻ることを確かめる。参照フレームの状態をサンプルをまたいで
/// 保持できることもここで確かめる。
#[test]
fn av1_live_locmaf_encryption_round_trips() {
    let mut encoder = crate::encoder::av1::Av1Encoder::new(64, 48, 30, 500, 30)
        .expect("AV1 エンコーダを作成できること");
    let frames = encoder
        .encode(&crate::encoder::test_frame(64, 48), 0, true)
        .expect("キーフレームをエンコードできること");
    let keyframe = frames.first().expect("キーフレームが出力されること");
    let config = keyframe
        .video_config
        .as_ref()
        .expect("キーフレームが Sequence Header を持つこと");
    let entry = test_av1_sample_entry(config);

    let encryption = test_live_encryption();
    let mut track = test_video_track(entry, &encryption);
    assert_video_encryption_round_trips(
        &mut track,
        &encryption,
        &keyframe.data,
        "AV1 のキーフレーム",
    );

    let frames = encoder
        .encode(&crate::encoder::test_frame(64, 48), 33_333, false)
        .expect("inter frame をエンコードできること");
    let inter = frames.first().expect("inter frame が出力されること");
    assert_video_encryption_round_trips(&mut track, &encryption, &inter.data, "AV1 の inter frame");
}

/// 実エンコーダの大きな AV1 フレームで protected が発生すること
///
/// 64x48 の単色に近いフレームはタイルが 16 バイト未満になり、仕様どおり全体が clear
/// になる。640x360 の細かいパターンならタイルが 16 バイトを超えるため、subsample の
/// 保護区間が実際に生じることを確かめられる。
#[test]
fn av1_live_locmaf_encryption_protects_a_large_frame() {
    let mut encoder = crate::encoder::av1::Av1Encoder::new(640, 360, 30, 2_000, 30)
        .expect("AV1 エンコーダを作成できること");
    let frames = encoder
        .encode(&crate::encoder::test_frame(640, 360), 0, true)
        .expect("キーフレームをエンコードできること");
    let keyframe = frames.first().expect("キーフレームが出力されること");
    let config = keyframe
        .video_config
        .as_ref()
        .expect("キーフレームが Sequence Header を持つこと");
    let entry = test_av1_sample_entry(config);

    let encryption = test_live_encryption();
    let mut track = test_video_track(entry, &encryption);
    let (payload, cenc) = test_encrypt_video_sample(&mut track, &encryption, &keyframe.data)
        .expect("映像サンプルを暗号化できること");
    let map = cenc
        .subsample_map
        .as_ref()
        .expect("AV1 の subsample map を持つこと");
    let protected_total: usize = map
        .bytes_of_protected_data
        .iter()
        .map(|value| usize::try_from(*value).expect("u32 が usize に収まること"))
        .sum();
    assert!(
        protected_total >= 16,
        "640x360 のキーフレームは 16 バイト以上の保護区間を持つこと: {protected_total}"
    );
    assert_ne!(
        payload, keyframe.data,
        "保護区間があれば暗号文が平文と異なること"
    );
}

/// 実エンコーダの VP9 出力で暗号化と復号が往復すること
///
/// libvpx の VP9 でキーフレームと inter frame をエンコードし、それぞれについて
/// subsample の合計がサンプル長と一致し、復号で元に戻ることを確かめる。
#[test]
fn vp9_live_locmaf_encryption_round_trips() {
    use shiguredo_mp4::bitstream::vp9::parse_frame_header;

    let mut encoder = crate::encoder::vpx::VpxEncoder::new(
        crate::encoder::vpx::VpxCodec::Vp9,
        64,
        48,
        30,
        500,
        30,
    )
    .expect("VP9 エンコーダを作成できること");
    let frames = encoder
        .encode(&crate::encoder::test_frame(64, 48), 0, true)
        .expect("キーフレームをエンコードできること");
    let keyframe = frames.first().expect("キーフレームが出力されること");
    let header = parse_frame_header(&keyframe.data).expect("VP9 の frame header を解析できること");
    let entry = test_vp9_sample_entry(&header);

    let encryption = test_live_encryption();
    let mut track = test_video_track(entry, &encryption);
    assert_video_encryption_round_trips(
        &mut track,
        &encryption,
        &keyframe.data,
        "VP9 のキーフレーム",
    );

    let frames = encoder
        .encode(&crate::encoder::test_frame(64, 48), 33_333, false)
        .expect("inter frame をエンコードできること");
    let inter = frames.first().expect("inter frame が出力されること");
    assert_video_encryption_round_trips(&mut track, &encryption, &inter.data, "VP9 の inter frame");
}

/// 復号した AV1 サンプルがデコーダで再生できること
///
/// 暗号化したキーフレームを復号し、そのまま AV1 デコーダへ渡して 1 フレーム以上
/// デコードできることを確かめる。subsample の clear 範囲が仕様どおりであれば、復号した
/// バイト列は元のビットストリームと一致するため、デコーダも初期化できる。
#[test]
fn av1_decrypted_sample_decodes() {
    let mut encoder = crate::encoder::av1::Av1Encoder::new(320, 180, 30, 500, 30)
        .expect("AV1 エンコーダを作成できること");
    let frames = encoder
        .encode(&crate::encoder::test_frame(320, 180), 0, true)
        .expect("キーフレームをエンコードできること");
    let keyframe = frames.first().expect("キーフレームが出力されること");
    let config = keyframe
        .video_config
        .as_ref()
        .expect("キーフレームが Sequence Header を持つこと");
    let entry = test_av1_sample_entry(config);

    let encryption = test_live_encryption();
    let mut track = test_video_track(entry, &encryption);
    let (payload, cenc) = test_encrypt_video_sample(&mut track, &encryption, &keyframe.data)
        .expect("映像サンプルを暗号化できること");
    let map = cenc
        .subsample_map
        .as_ref()
        .expect("subsample map を持つこと");
    let mut subsamples = Vec::new();
    for index in 0..usize::from(map.counts[0]) {
        subsamples.push(Subsample {
            bytes_of_clear_data: map.bytes_of_clear_data[index],
            bytes_of_protected_data: map.bytes_of_protected_data[index],
        });
    }
    let decrypted = cenc::decrypt_sample(
        &encryption.key,
        &encryption.track,
        &SampleEncryption {
            iv: cenc.initialization_vectors.clone(),
            subsamples,
        },
        &payload,
    )
    .expect("復号できること");
    assert_eq!(
        decrypted, keyframe.data,
        "復号すると元の AV1 サンプルに戻ること"
    );

    let mut decoder = moq_codec::av1::Av1Decoder::new().expect("AV1 デコーダを作成できること");
    let decoded = decoder
        .decode(&decrypted, None)
        .expect("復号したサンプルをデコードできること");
    let frame = decoded
        .first()
        .expect("デコード結果が 1 フレーム以上あること");
    assert_eq!(frame.width, 320, "デコードした幅が一致すること");
    assert_eq!(frame.height, 180, "デコードした高さが一致すること");
}

/// 復号した VP9 サンプルがデコーダで再生できること
///
/// 暗号化した VP9 のキーフレームを復号し、libvpx のデコーダへ渡して 1 フレーム以上
/// デコードできることを確かめる。uncompressed header が clear であれば、復号した
/// バイト列は元のビットストリームと一致するため、デコーダも初期化できる。
#[test]
fn vp9_decrypted_sample_decodes() {
    use shiguredo_libvpx::{Decoder, DecoderCodec, DecoderConfig};
    use shiguredo_mp4::bitstream::vp9::parse_frame_header;

    let mut encoder = crate::encoder::vpx::VpxEncoder::new(
        crate::encoder::vpx::VpxCodec::Vp9,
        320,
        180,
        30,
        500,
        30,
    )
    .expect("VP9 エンコーダを作成できること");
    let frames = encoder
        .encode(&crate::encoder::test_frame(320, 180), 0, true)
        .expect("キーフレームをエンコードできること");
    let keyframe = frames.first().expect("キーフレームが出力されること");
    let header = parse_frame_header(&keyframe.data).expect("VP9 の frame header を解析できること");
    let entry = test_vp9_sample_entry(&header);

    let encryption = test_live_encryption();
    let mut track = test_video_track(entry, &encryption);
    let (payload, cenc) = test_encrypt_video_sample(&mut track, &encryption, &keyframe.data)
        .expect("映像サンプルを暗号化できること");
    let map = cenc
        .subsample_map
        .as_ref()
        .expect("subsample map を持つこと");
    let mut subsamples = Vec::new();
    for index in 0..usize::from(map.counts[0]) {
        subsamples.push(Subsample {
            bytes_of_clear_data: map.bytes_of_clear_data[index],
            bytes_of_protected_data: map.bytes_of_protected_data[index],
        });
    }
    let decrypted = cenc::decrypt_sample(
        &encryption.key,
        &encryption.track,
        &SampleEncryption {
            iv: cenc.initialization_vectors.clone(),
            subsamples,
        },
        &payload,
    )
    .expect("復号できること");
    assert_eq!(
        decrypted, keyframe.data,
        "復号すると元の VP9 サンプルに戻ること"
    );

    let mut decoder =
        Decoder::new(DecoderConfig::new(DecoderCodec::Vp9)).expect("VP9 デコーダを作成できること");
    decoder
        .decode(&decrypted)
        .expect("復号したサンプルをデコードできること");
    let frame = decoder
        .next_frame()
        .expect("デコード結果を取り出せること")
        .expect("デコード結果が 1 フレーム以上あること");
    assert_eq!(frame.width(), 320, "デコードした幅が一致すること");
    assert_eq!(frame.height(), 180, "デコードした高さが一致すること");
}

/// 実エンコーダの AV1 マルチタイルフレームでタイル境界を求められること
///
/// libaom にタイル列を 2、行を 2 に分けさせると、`tile_group_obu` に
/// `tile_size_minus_1` が現れる。1 タイルのフレームではこの経路を通らないため、
/// マルチタイルで subsample の合計がサンプル長と一致し、復号で元に戻ることを確かめる。
#[test]
fn av1_live_locmaf_encryption_handles_multiple_tiles() {
    use shiguredo_aom::{
        AomRational, Encoder, EncoderConfig, ImageData, ImageFormat, RateControlMode, Usage,
    };

    let mut config = EncoderConfig::new(640, 360, ImageFormat::Nv12);
    config.g_usage = Usage::Realtime;
    config.rc_end_usage = RateControlMode::Cbr;
    config.rc_target_bitrate = 2_000;
    config.g_timebase = AomRational { num: 1, den: 30 };
    config.g_threads = Some(4);
    config.cpu_used = Some(8);
    config.kf_max_dist = Some(30);
    config.kf_min_dist = Some(0);
    // 2x2 のタイルに分ける (どちらも log2 の値)
    config.tile_columns = Some(1);
    config.tile_rows = Some(1);
    let mut encoder = Encoder::new(config).expect("AV1 エンコーダを作成できること");

    let frame = crate::encoder::test_frame(640, 360);
    let image = ImageData::Nv12 {
        y: &frame.data,
        uv: frame.uv_data.as_deref().unwrap_or(&[]),
    };
    encoder
        .encode(
            &image,
            &shiguredo_aom::EncodeOptions {
                force_keyframe: true,
            },
        )
        .expect("キーフレームをエンコードできること");
    let encoded = encoder.next_frame().expect("キーフレームが出力されること");
    let data = encoded
        .data()
        .expect("エンコード結果を取り出せること")
        .to_vec();
    assert!(
        encoded.is_keyframe(),
        "先頭フレームがキーフレームであること"
    );
    let sequence_header = crate::encoder::av1::extract_av1_sequence_header(&data)
        .expect("キーフレームが Sequence Header を持つこと");
    let entry = test_av1_sample_entry(&sequence_header);

    let encryption = test_live_encryption();
    let mut track = test_video_track(entry, &encryption);
    assert_video_encryption_round_trips(&mut track, &encryption, &data, "AV1 のマルチタイル");
    let map = {
        let (_, cenc) = test_encrypt_video_sample(&mut track, &encryption, &data)
            .expect("映像サンプルを暗号化できること");
        cenc.subsample_map.expect("subsample map を持つこと")
    };
    let protected_regions = map
        .bytes_of_protected_data
        .iter()
        .filter(|value| **value > 0)
        .count();
    assert!(
        protected_regions >= 4,
        "2x2 のタイルそれぞれに保護区間ができること: {protected_regions}"
    );
    // 2 番目以降のタイルは `tile_size_minus_1` を先頭に持つ。その分が clear として
    // 各 subsample の `BytesOfClearData` に現れる
    assert!(
        map.bytes_of_clear_data
            .iter()
            .skip(1)
            .any(|value| *value > 0),
        "2 番目以降のタイルの tile_size_minus_1 が clear に含まれること: {:?}",
        map.bytes_of_clear_data
    );
}

/// 実エンコーダの大きな VP9 フレームで protected が発生すること
///
/// 小さなフレームは uncompressed header が大半を占め、仕様どおり全体が clear になる。
/// 640x360 の細かいパターンならタイルデータが 16 バイトを超えるため、保護区間が実際に
/// 生じることを確かめられる。
#[test]
fn vp9_live_locmaf_encryption_protects_a_large_frame() {
    use shiguredo_mp4::bitstream::vp9::parse_frame_header;

    let mut encoder = crate::encoder::vpx::VpxEncoder::new(
        crate::encoder::vpx::VpxCodec::Vp9,
        640,
        360,
        30,
        2_000,
        30,
    )
    .expect("VP9 エンコーダを作成できること");
    let frames = encoder
        .encode(&crate::encoder::test_frame(640, 360), 0, true)
        .expect("キーフレームをエンコードできること");
    let keyframe = frames.first().expect("キーフレームが出力されること");
    let header = parse_frame_header(&keyframe.data).expect("VP9 の frame header を解析できること");
    let entry = test_vp9_sample_entry(&header);

    let encryption = test_live_encryption();
    let mut track = test_video_track(entry, &encryption);
    let (payload, cenc) = test_encrypt_video_sample(&mut track, &encryption, &keyframe.data)
        .expect("映像サンプルを暗号化できること");
    let map = cenc
        .subsample_map
        .as_ref()
        .expect("VP9 の subsample map を持つこと");
    let protected_total: usize = map
        .bytes_of_protected_data
        .iter()
        .map(|value| usize::try_from(*value).expect("u32 が usize に収まること"))
        .sum();
    assert!(
        protected_total >= 16,
        "640x360 のキーフレームは 16 バイト以上の保護区間を持つこと: {protected_total}"
    );
    assert_ne!(
        payload, keyframe.data,
        "保護区間があれば暗号文が平文と異なること"
    );
}

/// ライブ LOCMAF の音声暗号化が復号で元に戻ること
///
/// Opus の sample entry を `enca` に置き換え、full-sample で暗号化したサンプルが
/// 復号で元に戻ることを確かめる。
#[test]
fn live_locmaf_audio_encryption_round_trips() {
    use crate::cli::AudioCodec;

    const CLEAR_KEY: &str = "01234567-89ab-cdef-0123-456789abcdef:00112233445566778899aabbccddeeff";
    let config = config_with(&[
        "--packaging",
        "locmaf",
        "--no-video",
        "--clear-key",
        CLEAR_KEY,
    ]);
    let encryption = live_encryption(&config)
        .expect("ClearKey の暗号化設定を組み立てられること")
        .expect("ClearKey が設定されること");
    let encoder =
        AudioEncoder::new(AudioCodec::Opus, 48_000, 1, 64).expect("Opus エンコーダを作れること");
    let audio_config = encoder
        .audio_config(48_000, 1)
        .expect("Opus の設定を組み立てられること");
    let audio = PreparedAudioEncoder {
        encoder: Some(encoder),
        samples_per_frame: Some(960),
        timescale: None,
        config_bytes: Some(audio_config),
    };
    let track = new_cmaf_audio_track(&config, &audio, Some(&encryption))
        .expect("LOCMAF の音声 track を組み立てられること");
    assert!(
        matches!(track.sample_entry, SampleEntry::Enca(_)),
        "音声の sample entry が enca に置き換わること"
    );

    let data = [0x01, 0x02, 0x03, 0x04, 0x05];
    let (payload, cenc) = encrypt_locmaf_sample(&encryption, &data, Vec::new())
        .expect("音声サンプルを暗号化できること");
    assert_ne!(payload, data, "暗号文が平文と異なること");
    let sample_encryption = SampleEncryption {
        iv: cenc.initialization_vectors,
        subsamples: Vec::new(),
    };
    let decrypted = cenc::decrypt_sample(
        &encryption.key,
        &encryption.track,
        &sample_encryption,
        &payload,
    )
    .expect("復号できること");
    assert_eq!(decrypted, data, "復号すると元のサンプルに戻ること");
}

/// ライブ cmaf の音声暗号化が chunk と復号で往復すること
///
/// `--packaging cmaf --clear-key` の音声 track は `enca` の sample entry と Common SystemID の
/// PSSH を持ち、chunk の moof に `senc` / `saiz` / `saio` を載せる。音声は full-sample
/// 暗号化であり、demux した SAI で復号すると元の sample に戻ることを確かめる。
#[test]
fn live_cmaf_audio_encryption_round_trips() {
    use crate::cli::AudioCodec;

    const CLEAR_KEY: &str = "01234567-89ab-cdef-0123-456789abcdef:00112233445566778899aabbccddeeff";
    const COMMON_SYSTEM_ID: [u8; 16] = [
        0x10, 0x77, 0xef, 0xec, 0xc0, 0xb2, 0x4d, 0x02, 0xac, 0xe3, 0x3c, 0x1e, 0x52, 0xe2, 0xfb,
        0x4b,
    ];
    let config = config_with(&[
        "--packaging",
        "cmaf",
        "--no-video",
        "--clear-key",
        CLEAR_KEY,
    ]);
    let encryption = live_encryption(&config)
        .expect("ClearKey の暗号化設定を組み立てられること")
        .expect("ClearKey が設定されること");
    let encoder =
        AudioEncoder::new(AudioCodec::Opus, 48_000, 1, 64).expect("Opus エンコーダを作れること");
    let audio_config = encoder
        .audio_config(48_000, 1)
        .expect("Opus の設定を組み立てられること");
    let audio = PreparedAudioEncoder {
        encoder: Some(encoder),
        samples_per_frame: Some(960),
        timescale: None,
        config_bytes: Some(audio_config),
    };
    let track = new_cmaf_audio_track(&config, &audio, Some(&encryption))
        .expect("cmaf の音声 track を組み立てられること");
    assert!(
        matches!(track.sample_entry, SampleEntry::Enca(_)),
        "音声の sample entry が enca に置き換わること"
    );
    let init = cmaf_packaging::init_segment_with_pssh(
        &track.sample_entry,
        track.timescale,
        live_encryption_pssh_boxes(Some(&encryption)),
    )
    .expect("cmaf の init segment を組み立てられること");
    let mut demuxer = shiguredo_mp4::demux::Fmp4SegmentDemuxer::new();
    demuxer
        .handle_init_segment(&init)
        .expect("cmaf の init segment を demux できること");
    assert!(
        demuxer
            .pssh_boxes()
            .iter()
            .any(|pssh| pssh.system_id == COMMON_SYSTEM_ID),
        "init segment に ClearKey の Common SystemID の PSSH が載ること"
    );

    let mut cmaf = Some(CmafPublishState {
        packaging: Packaging::Cmaf,
        gate: CmafCatalogGate::new(false, true),
        buffer: CmafMediaBuffer::default(),
        video: None,
        audio: Some(track),
        encryption: Some(encryption),
    });
    let data = [0x01, 0x02, 0x03, 0x04, 0x05];
    let chunk = build_cmaf_audio_chunk(&mut cmaf, &data, 960)
        .expect("暗号化した cmaf 音声 chunk を組み立てられること");
    let samples = demuxer
        .handle_media_segment(&chunk)
        .expect("cmaf 音声 chunk を demux できること");
    assert_eq!(samples.len(), 1, "1 sample の chunk であること");
    let encryption_info = samples[0]
        .encryption_info
        .as_ref()
        .expect("demux で音声の SAI を取り出せること");
    assert!(
        encryption_info.subsamples.is_empty(),
        "音声は full-sample 暗号化であること"
    );
    let start = usize::try_from(samples[0].data_offset).expect("data_offset が usize に収まること");
    let sample_data = &chunk[start..start + samples[0].data_size];
    assert_ne!(sample_data, &data, "暗号文が平文と異なること");
    let cmaf = cmaf.as_ref().expect("cmaf の配信状態があること");
    let encryption = cmaf
        .encryption
        .as_ref()
        .expect("ClearKey の暗号化設定があること");
    let decrypted = cenc::decrypt_sample(
        &encryption.key,
        &encryption.track,
        &SampleEncryption {
            iv: encryption_info.iv.clone(),
            subsamples: encryption_info.subsamples.clone(),
        },
        sample_data,
    )
    .expect("音声サンプルを復号できること");
    assert_eq!(decrypted, data, "復号すると元のサンプルに戻ること");
}

/// テスト用に、LOCMAF の音声 track だけを持つ配信状態を作る
fn test_locmaf_audio_publish_state(encryption: Option<LiveEncryption>) -> CmafPublishState {
    use crate::cli::AudioCodec;

    let config = config_with(&["--packaging", "locmaf", "--no-video"]);
    let encoder =
        AudioEncoder::new(AudioCodec::Opus, 48_000, 1, 64).expect("Opus エンコーダを作れること");
    let audio_config = encoder
        .audio_config(48_000, 1)
        .expect("Opus の設定を組み立てられること");
    let audio = PreparedAudioEncoder {
        encoder: Some(encoder),
        samples_per_frame: Some(960),
        timescale: None,
        config_bytes: Some(audio_config),
    };
    let track = new_cmaf_audio_track(&config, &audio, encryption.as_ref())
        .expect("LOCMAF の音声 track を組み立てられること");
    CmafPublishState {
        packaging: Packaging::Locmaf,
        gate: CmafCatalogGate::new(false, true),
        buffer: CmafMediaBuffer::default(),
        video: None,
        audio: Some(track),
        encryption,
    }
}

/// 入力が尽きたときに送る最後の音声チャンクが LOCMAF の Object として組み立てられること
///
/// ライブ LOCMAF の音声も音声エンコーダを通り、フェードのために 1 チャンクを保持している。
/// 入力が尽きたら [`flush_locmaf_audio_fade`] がそのチャンクを [`build_locmaf_audio_chunk`]
/// で Object に組み立てて送る。ここで組み立てられないと最後の 1 フレームが無言で失われる。
#[test]
fn the_final_audio_chunk_becomes_a_locmaf_object() {
    use shiguredo_moqt::locmaf::LocmafHeaderKind;

    /// 音声サンプル 1 件分のエンコード済み bytes
    const SAMPLE: [u8; 5] = [0x01, 0x02, 0x03, 0x04, 0x05];

    // 平文の配信ではサンプルをそのまま 1 sample の chunk にする
    let mut cmaf = Some(test_locmaf_audio_publish_state(None));
    let sample = Bytes::from_static(&SAMPLE);
    let first = build_locmaf_audio_chunk(&mut cmaf, sample.clone(), 960)
        .expect("最後の音声チャンクを LOCMAF の chunk に組み立てられること");
    assert_eq!(
        &first.mdat_payload[..],
        SAMPLE.as_slice(),
        "サンプルがそのまま入ること"
    );
    assert_eq!(
        first.mdat_payload.as_ptr(),
        sample.as_ptr(),
        "受け取った Bytes をコピーせずに mdat_payload へ移すこと"
    );
    assert_eq!(
        first.base_media_decode_time, 960,
        "BMDT が保持していた TIMESTAMP であること"
    );
    assert_eq!(first.sequence_number, 1, "最初の chunk であること");
    assert_eq!(
        first.sample_flags,
        vec![cmaf_packaging::sample_flags(true).get()],
        "音声の sample が同期 sample として印を付けられること"
    );
    assert!(first.cenc.is_none(), "平文の配信では cenc を持たないこと");

    // 保持していた chunk は開いている Group の続きであり、Object を組み立てて送る。
    // 参照状態が無いとき (Group の先頭、rawBoxes の直後) は full header で出すため、
    // 何も送っていないこの状態では最初の Object が full header になる
    // (draft-einarsson-moq-locmaf-02 §7.1 / §9.3)
    let mut state = LocmafGroupState::new(locmaf_track_defaults(48_000, *b"soun", None));
    let object = encode_locmaf_object(&mut state, &first)
        .expect("最後の chunk から Object を組み立てられること");
    assert_eq!(
        object.header_kind(),
        Some(LocmafHeaderKind::Full),
        "group の最初の Object は full header であること"
    );
    assert!(
        !object
            .encode()
            .expect("Object を bytes にできること")
            .is_empty(),
        "送る payload が空でないこと"
    );
    let second = build_locmaf_audio_chunk(&mut cmaf, SAMPLE.to_vec(), 1_920)
        .expect("続く音声チャンクを LOCMAF の chunk に組み立てられること");
    assert_eq!(
        second.sequence_number, 2,
        "chunk の sequence_number が進むこと"
    );

    // 暗号化する配信では full-sample 暗号化になり、mdat の payload が変わる
    let mut cmaf = Some(test_locmaf_audio_publish_state(
        Some(test_live_encryption()),
    ));
    let encrypted = build_locmaf_audio_chunk(&mut cmaf, SAMPLE.to_vec(), 960)
        .expect("暗号化する track でも最後の音声チャンクを組み立てられること");
    let cenc = encrypted
        .cenc
        .as_ref()
        .expect("暗号化する track は cenc を持つこと");
    assert_eq!(
        cenc.per_sample_iv_size, LIVE_CLEARKEY_PER_SAMPLE_IV_SIZE,
        "per-sample IV が live LOCMAF の 8 バイトであること"
    );
    assert!(
        cenc.subsample_map.is_none(),
        "音声は full-sample 暗号化であること"
    );
    assert_ne!(
        &encrypted.mdat_payload[..],
        SAMPLE.as_slice(),
        "暗号化した payload が平文と異なること"
    );
    assert_eq!(
        cenc.initialization_vectors.len(),
        usize::from(LIVE_CLEARKEY_PER_SAMPLE_IV_SIZE),
        "IV が cenc に載ること"
    );
}

/// live LOCMAF の音声の decode timeline が capture の揺れを吸収すること
///
/// live capture の TIMESTAMP は数百マイクロ秒揺れる。そのまま BMDT にすると、delta
/// header は直前の chunk の尺から BMDT を導出するため (draft-einarsson-moq-locmaf-02
/// §12.2) 毎回 full header に落ちる。半チャンク以内のずれは直前の終端に揃え、chunk を
/// 取りこぼしたときは TIMESTAMP をそのまま使って full header で再開する。
#[test]
fn live_locmaf_audio_timeline_absorbs_capture_jitter() {
    use shiguredo_moqt::locmaf::LocmafHeaderKind;

    /// 音声サンプル 1 件分のエンコード済み bytes
    const SAMPLE: [u8; 5] = [0x01, 0x02, 0x03, 0x04, 0x05];
    /// live capture の音声 track の timescale (Unix epoch マイクロ秒)
    const TIMESCALE: u32 = 1_000_000;

    let mut cmaf = Some(test_locmaf_audio_publish_state(None));
    let mut state = LocmafGroupState::new(locmaf_track_defaults(TIMESCALE, *b"soun", None));
    // 1 件目は TIMESTAMP をそのまま使う
    let first = build_locmaf_audio_chunk(&mut cmaf, SAMPLE.to_vec(), 1_000_000)
        .expect("1 件目の chunk を組み立てられること");
    assert_eq!(
        first.base_media_decode_time, 1_000_000,
        "1 件目は TIMESTAMP をそのまま BMDT にすること"
    );
    let object =
        encode_locmaf_object(&mut state, &first).expect("1 件目の Object を組み立てられること");
    assert_eq!(
        object.header_kind(),
        Some(LocmafHeaderKind::Full),
        "Group の先頭は full header であること"
    );
    // 2 件目は capture の時計で +230 us 揺れている。直前の終端へ揃える
    let second = build_locmaf_audio_chunk(&mut cmaf, SAMPLE.to_vec(), 1_020_230)
        .expect("2 件目の chunk を組み立てられること");
    assert_eq!(
        second.base_media_decode_time, 1_020_000,
        "半チャンク以内の揺れは直前の終端へ揃えること"
    );
    let object =
        encode_locmaf_object(&mut state, &second).expect("2 件目の Object を組み立てられること");
    assert_eq!(
        object.header_kind(),
        Some(LocmafHeaderKind::Delta),
        "揃えた chunk は delta header で送れること"
    );
    // 1 chunk 分を取りこぼした場合は不連続として TIMESTAMP をそのまま使う
    let skipped = build_locmaf_audio_chunk(&mut cmaf, SAMPLE.to_vec(), 1_060_180)
        .expect("取りこぼし後の chunk を組み立てられること");
    assert_eq!(
        skipped.base_media_decode_time, 1_060_180,
        "1 chunk を超えるずれは TIMESTAMP をそのまま使うこと"
    );
    let object = encode_locmaf_object(&mut state, &skipped)
        .expect("取りこぼし後の Object を組み立てられること");
    assert_eq!(
        object.header_kind(),
        Some(LocmafHeaderKind::Full),
        "不連続の chunk は full header で再開すること"
    );
    // 不連続の後も、直前の chunk の終端から揺れを吸収する
    let resumed = build_locmaf_audio_chunk(&mut cmaf, SAMPLE.to_vec(), 1_080_300)
        .expect("不連続の次の chunk を組み立てられること");
    assert_eq!(
        resumed.base_media_decode_time, 1_080_180,
        "不連続の次の chunk は直前の chunk の終端から揃えること"
    );
}

/// LOCMAF の音声 Group が映像のキーフレーム境界に揃うこと
///
/// draft-einarsson-moq-locmaf-02 §3: 「Audio MOQT groups typically have the same
/// duration as the video MOQT groups with which they will be muxed, to enable joint
/// tune-in.」ライブ LOCMAF の音声は 1 sample ごとに Group を進めず、映像の Group が
/// 進んだときだけ新しい Group を始める。
#[test]
fn locmaf_audio_groups_follow_video_keyframes() {
    let mut grouping = LocmafAudioGrouping::new();
    let boundary = |started_video_group_id, writer_open, timestamp| LocmafAudioGroupBoundary {
        video_enabled: true,
        started_video_group_id,
        writer_open,
        timestamp,
        timescale: 1_000_000,
        gop_duration_ms: 2_000,
    };

    // 最初の Object は開いている Subgroup writer が無いため Group を始める
    assert!(
        grouping.starts_group(boundary(None, false, 0)),
        "最初の Object で Group を始めること"
    );
    // 同じ映像 Group の間は、時間が窓を超えても Group を進めない (1 Object = 1 Group ではない)
    assert!(
        !grouping.starts_group(boundary(None, true, 3_000_000)),
        "映像の境界が来るまで同じ Group に載せること"
    );
    // 映像のキーフレームで Group が始まったら、次の音声 Object から新しい Group にする
    assert!(
        grouping.starts_group(boundary(Some(10), true, 3_020_000)),
        "映像のキーフレーム境界で Group を始めること"
    );
    // 同じ映像 Group に続く Object は同じ Group に載る
    assert!(
        !grouping.starts_group(boundary(Some(10), true, 3_040_000)),
        "同じ映像 Group の Object は同じ Group に載せること"
    );
    assert!(
        !grouping.starts_group(boundary(Some(10), true, 3_060_000)),
        "同じ映像 Group の Object は同じ Group に載せること"
    );
    // 次のキーフレーム境界でも Group を始める
    assert!(
        grouping.starts_group(boundary(Some(11), true, 5_020_000)),
        "次のキーフレーム境界で Group を始めること"
    );
}

/// 映像を配信しないときは時間窓 (`--gop-duration`) で音声 Group を区切ること
#[test]
fn locmaf_audio_groups_fall_back_to_the_time_window() {
    let mut grouping = LocmafAudioGrouping::new();
    let boundary = |writer_open, timestamp, timescale| LocmafAudioGroupBoundary {
        video_enabled: false,
        started_video_group_id: None,
        writer_open,
        timestamp,
        timescale,
        gop_duration_ms: 2_000,
    };

    // マイクロ秒の TIMESTAMP では 2 秒の窓が 2,000,000 になる
    assert!(
        grouping.starts_group(boundary(false, 1_000_000, 1_000_000)),
        "先頭の Object で Group を始めること"
    );
    assert!(
        !grouping.starts_group(boundary(true, 2_980_000, 1_000_000)),
        "窓の中の Object は同じ Group に載せること"
    );
    assert!(
        grouping.starts_group(boundary(true, 3_000_000, 1_000_000)),
        "窓 (2 秒) を過ぎた最初の Object で Group を始めること"
    );
    assert!(
        !grouping.starts_group(boundary(true, 4_980_000, 1_000_000)),
        "新しい Group の起点から数え直すこと"
    );
    assert!(
        grouping.starts_group(boundary(true, 5_000_000, 1_000_000)),
        "新しい Group の起点から 2 秒で区切ること"
    );

    // 窓の長さは track の timescale へ換算する。48 kHz では 2 秒が 96,000 になる
    let mut audio_timescale = LocmafAudioGrouping::new();
    assert!(
        audio_timescale.starts_group(boundary(false, 0, 48_000)),
        "先頭の Object で Group を始めること"
    );
    assert!(
        !audio_timescale.starts_group(boundary(true, 95_999, 48_000)),
        "timescale がマイクロ秒でなくても窓を換算すること"
    );
    assert!(
        audio_timescale.starts_group(boundary(true, 96_000, 48_000)),
        "換算した窓の境界で Group を始めること"
    );
    // TIMESTAMP が戻ったら (入力の周回など) 連続した時間軸として扱わず境界にする
    assert!(
        audio_timescale.starts_group(boundary(true, 10_000, 48_000)),
        "TIMESTAMP が戻ったら Group を始めること"
    );
}

/// 時間窓で区切ったときに音声 Group の数が期待どおりになること
#[test]
fn the_time_window_produces_the_expected_number_of_audio_groups() {
    let mut grouping = LocmafAudioGrouping::new();
    let mut groups = 0u64;
    // 20 ms ごとの Object を 6 秒ぶん送る。2 秒の窓なので 3 Group になる
    for index in 0..300u64 {
        let starts = grouping.starts_group(LocmafAudioGroupBoundary {
            video_enabled: false,
            started_video_group_id: None,
            writer_open: index > 0,
            timestamp: index * 20_000,
            timescale: 1_000_000,
            gop_duration_ms: 2_000,
        });
        if starts {
            groups += 1;
        }
    }
    assert_eq!(groups, 3, "2 秒の窓で 6 秒ぶん送ると 3 Group になること");
}

/// Subgroup writer が無いときは必ず新しい音声 Group を始めること
///
/// peer が Subgroup を reset した後や session を移行した後は writer を捨てるため、
/// 次の Object で Group を開き直さないと Object を送れない。
#[test]
fn locmaf_audio_group_starts_when_no_subgroup_stream_is_open() {
    let mut grouping = LocmafAudioGrouping::new();
    let boundary = |writer_open, timestamp| LocmafAudioGroupBoundary {
        video_enabled: false,
        started_video_group_id: None,
        writer_open,
        timestamp,
        timescale: 1_000_000,
        gop_duration_ms: 2_000,
    };
    assert!(
        grouping.starts_group(boundary(false, 0)),
        "writer が無い最初の Object で Group を始めること"
    );
    assert!(
        !grouping.starts_group(boundary(true, 20_000)),
        "writer がある間は同じ Group に載せること"
    );
    assert!(
        grouping.starts_group(boundary(false, 40_000)),
        "writer を捨てた後は Group を開き直すこと"
    );
    assert!(
        !grouping.starts_group(boundary(true, 60_000)),
        "開き直した Group に次の Object を載せること"
    );
}

/// 送った音声 Object がフレーム数と送信の遅れの統計に記録されること
///
/// LOCMAF の音声は datagram / Subgroup の送信経路を通らないため、統計の更新を経路ごとに
/// 書くと加算漏れが起きる。共通の [`record_audio_object_sent`] がフレーム数を加算し、
/// フィルタを通過した Object だけ送信の遅れを記録することを固定する。
#[test]
fn record_audio_object_sent_counts_passed_objects() {
    let mut catch_up = AudioPublishCatchUp::new();
    let mut audio_frame_count = 0;
    record_audio_object_sent(
        &mut catch_up,
        &mut audio_frame_count,
        AudioSendTiming::WallClock {
            timestamp_us: 1_700_000_000_000_000,
            duration_us: 20_000,
        },
        AudioObjectSent {
            outcome: ObjectFilterOutcome::Pass,
            queued_wall_clock_ms: 1_700_000_000_000,
            completed_wall_clock_ms: 1_700_000_000_010,
        },
    );
    assert_eq!(audio_frame_count, 1, "送った Object を数えること");
    let stats = catch_up.snapshot();
    assert_eq!(stats.send_queue_frames, 0, "送信の記録が完了していること");
    assert_eq!(
        stats.send_lag_ms,
        Some(10),
        "読んでから送り終えるまでの遅れを観測すること"
    );

    // フィルタで Skip された Object もフレーム数には数える
    record_audio_object_sent(
        &mut catch_up,
        &mut audio_frame_count,
        AudioSendTiming::WallClock {
            timestamp_us: 1_700_000_000_020_000,
            duration_us: 20_000,
        },
        AudioObjectSent {
            outcome: ObjectFilterOutcome::Skip,
            queued_wall_clock_ms: 1_700_000_000_000,
            completed_wall_clock_ms: 1_700_000_000_020,
        },
    );
    assert_eq!(audio_frame_count, 2, "Skip した Object も数えること");
    assert_eq!(
        catch_up.snapshot().send_queue_frames,
        0,
        "Skip した Object は送信のキューへ入れないこと"
    );
}

/// TIMESTAMP がメディア時刻の音声 Object はフレーム数だけを数えること
///
/// 再エンコードと CMAF 入力の TIMESTAMP は入力のメディア時刻であり、読んだ壁時計との差が
/// 遅れにならないため、送信の遅れは記録しない。
#[test]
fn record_audio_object_sent_skips_media_timestamps() {
    let mut catch_up = AudioPublishCatchUp::new();
    let mut audio_frame_count = 0;
    record_audio_object_sent(
        &mut catch_up,
        &mut audio_frame_count,
        AudioSendTiming::Media,
        AudioObjectSent {
            outcome: ObjectFilterOutcome::Pass,
            queued_wall_clock_ms: 1_000,
            completed_wall_clock_ms: 1_010,
        },
    );
    assert_eq!(audio_frame_count, 1, "Object を数えること");
    let stats = catch_up.snapshot();
    assert!(
        stats.send_lag_ms.is_none(),
        "メディア時刻では送信の遅れを記録しないこと"
    );
    assert_eq!(stats.send_queue_frames, 0, "送信のキューへ入れないこと");
}

/// `Config` を直接組み立てても `--clear-key` と packaging の整合を検査すること
///
/// CLI は `--clear-key` に `--packaging locmaf` または `--packaging cmaf` を要求するが、
/// [`Config`] は公開 API でもあるため、pipeline でも同じ条件を検査する。
#[test]
fn validate_clear_key_config_accepts_locmaf_and_cmaf() {
    const CLEAR_KEY: &str = "01234567-89ab-cdef-0123-456789abcdef:00112233445566778899aabbccddeeff";
    let mut config = config_with(&[
        "--packaging",
        "locmaf",
        "--no-video",
        "--clear-key",
        CLEAR_KEY,
    ]);
    for packaging in [Packaging::Locmaf, Packaging::Cmaf] {
        config.packaging = packaging;
        assert!(
            validate_clear_key_config(&config).is_ok(),
            "{packaging:?} のときは通ること"
        );
    }
    config.packaging = Packaging::Loc;
    let error = validate_clear_key_config(&config)
        .expect_err("locmaf / cmaf 以外の packaging では拒否されること");
    assert!(
        format!("{error}").contains("locmaf or cmaf"),
        "packaging の誤りが分かるエラーであること: {error}"
    );

    // エンコーダ経路の VP8 も、暗号化を有効にした時点で拒否する
    for packaging in [Packaging::Locmaf, Packaging::Cmaf] {
        let mut config = config_with(&["--packaging", "locmaf", "--clear-key", CLEAR_KEY]);
        config.packaging = packaging;
        config.video_codec = VideoCodec::Vp8;
        let error = validate_clear_key_config(&config)
            .expect_err("VP8 の映像を暗号化しようとしたら拒否されること");
        assert!(
            format!("{error}").contains("VP8"),
            "コーデックの誤りが分かるエラーであること: {error}"
        );
    }
}

/// `Config` を直接組み立てても `--sap-timeline` の整合を検査すること
///
/// CLI は cmaf 映像のときだけ `--sap-timeline` を受け付けるが、[`Config`] は公開 API でも
/// あるため、pipeline でも同じ条件を検査する。
#[test]
fn validate_sap_timeline_config_checks_cmaf_video() {
    let config = config_with(&["--packaging", "cmaf", "--sap-timeline"]);
    assert!(
        validate_sap_timeline_config(&config).is_ok(),
        "cmaf 映像の --sap-timeline は通ること"
    );

    let mut invalid = config.clone();
    invalid.packaging = Packaging::Loc;
    let error = validate_sap_timeline_config(&invalid)
        .expect_err("cmaf 以外の packaging では拒否されること");
    assert!(
        format!("{error}").contains("requires --packaging cmaf"),
        "packaging の誤りが分かるエラーであること: {error}"
    );

    let mut invalid = config.clone();
    invalid.video_enabled = false;
    let error =
        validate_sap_timeline_config(&invalid).expect_err("映像を配信しない設定では拒否されること");
    assert!(
        format!("{error}").contains("cannot be used with --no-video"),
        "映像が無いことが分かるエラーであること: {error}"
    );

    let mut invalid = config.clone();
    invalid.track_name = SAP_TIMELINE_TRACK_NAME.to_string();
    let error =
        validate_sap_timeline_config(&invalid).expect_err("映像 track 名との衝突は拒否されること");
    assert!(
        format!("{error}").contains("must not be sap-timeline"),
        "トラック名の衝突が分かるエラーであること: {error}"
    );

    let mut invalid = config.clone();
    invalid.input_cmaf = Some("input.mp4".to_string());
    let error = validate_sap_timeline_config(&invalid)
        .expect_err("既にパッケージされた入力では拒否されること");
    assert!(
        format!("{error}").contains("--input-cmaf"),
        "入力が既にパッケージ済みであることが分かるエラーであること: {error}"
    );

    let mut disabled = config;
    disabled.sap_timeline = false;
    disabled.packaging = Packaging::Loc;
    assert!(
        validate_sap_timeline_config(&disabled).is_ok(),
        "--sap-timeline が無効なら他の設定を検査しないこと"
    );
}

/// LOCMAF / cmaf 以外の packaging では ClearKey の暗号化設定を組み立てないこと
///
/// 暗号化の設定を組み立ててしまうと、カタログだけが Content Protection を宣言し、
/// サンプルは平文のまま配信される。カタログの組み立てはこの結果を使うため、ここで
/// `None` になることを確かめる。
#[test]
fn live_encryption_is_enabled_for_locmaf_and_cmaf() {
    const CLEAR_KEY: &str = "01234567-89ab-cdef-0123-456789abcdef:00112233445566778899aabbccddeeff";
    let mut config = config_with(&[
        "--packaging",
        "locmaf",
        "--no-video",
        "--clear-key",
        CLEAR_KEY,
    ]);
    for packaging in [Packaging::Locmaf, Packaging::Cmaf] {
        config.packaging = packaging;
        assert!(
            live_encryption(&config)
                .expect("暗号化の設定を組み立てられること")
                .is_some(),
            "{packaging:?} では暗号化の設定を組み立てること"
        );
    }
    config.packaging = Packaging::Loc;
    assert!(
        live_encryption(&config)
            .expect("暗号化の設定を組み立てられること")
            .is_none(),
        "loc では暗号化の設定を組み立てないこと"
    );
}

/// 暗号化するエンコーダ経路で、subsample 暗号化に対応しない sample entry を拒否すること
///
/// 起動時の gate ([`validate_clear_key_config`]) がエンコーダ経路の VP8 を弾くため、
/// 公開された入口からは到達しない。対応外の sample entry のまま暗号化すると、カタログと
/// init segment だけが保護を宣言してサンプルは平文で送ることになるため、最初のキーフレームを
/// 受け取った時点で失敗することを固定する。
#[test]
fn record_cmaf_video_sample_entry_rejects_an_unsupported_entry() {
    let config = config_with(&[
        "--packaging",
        "locmaf",
        "--no-audio",
        "--video-codec",
        "vp8",
    ]);
    let inputs = PreparedInputs {
        mp4_reader: None,
        reencode_reader: None,
        cmaf_reader: None,
        cmaf_audio_reader: None,
    };
    // 対応外の sample entry (vp08) は VP8 のキーフレームからしか組み立てられないため、
    // 実際に 1 フレームをエンコードして入力にする
    let keyframe = encoder::test_frame(64, 64);
    let frame = encoder::vpx::VpxEncoder::new(encoder::vpx::VpxCodec::Vp8, 64, 64, 30, 200, 60)
        .expect("VP8 エンコーダを生成できること")
        .encode(&keyframe, 0, true)
        .expect("VP8 のキーフレームをエンコードできること")
        .into_iter()
        .find(|frame| frame.is_keyframe)
        .expect("キーフレームが得られること");
    let track = new_cmaf_video_track(
        &config,
        &inputs,
        &PreparedVideoEncoder {
            encoder: Some(encoder::VideoEncoder::Vp8(
                encoder::vpx::VpxEncoder::new(encoder::vpx::VpxCodec::Vp8, 64, 64, 30, 200, 60)
                    .expect("VP8 エンコーダを生成できること"),
            )),
            timescale: None,
            reencode_timescale: None,
            encode_width: 64,
            encode_height: 64,
            encode_fps: 30,
        },
        None,
    )
    .expect("VP8 の映像 track を組み立てられること");
    let mut cmaf = CmafPublishState {
        packaging: Packaging::Locmaf,
        gate: CmafCatalogGate::new(true, false),
        buffer: CmafMediaBuffer::default(),
        video: Some(track),
        audio: None,
        encryption: Some(test_live_encryption()),
    };
    let error = record_cmaf_video_sample_entry(&mut cmaf, &frame)
        .expect_err("対応しない sample entry の暗号化は拒否されること");
    assert!(
        format!("{error}").contains("avc1"),
        "対応している sample entry が分かるエラーであること: {error}"
    );
    assert!(
        cmaf.video
            .as_ref()
            .is_some_and(|track| track.sample_entry.is_none()),
        "拒否した sample entry を track に残さないこと"
    );
}

/// 対応するコーデックのエンコーダ出力では、cmaf の映像 sample entry を暗号化して
/// subsample 状態を持つこと
///
/// `--packaging cmaf --clear-key` のライブ capture / 再エンコード経路では、最初の
/// キーフレームで sample entry を組み立てて `encv` に置き換える。同時に subsample の
/// 組み立て状態を用意し、後続の sample を CENC で暗号化できるようにする。
#[test]
fn record_cmaf_video_sample_entry_protects_a_supported_encoder_frame() {
    use crate::encoder::vpx::{VpxCodec, VpxEncoder};

    const CLEAR_KEY: &str = "01234567-89ab-cdef-0123-456789abcdef:00112233445566778899aabbccddeeff";
    let config = config_with(&[
        "--packaging",
        "cmaf",
        "--video-codec",
        "vp9",
        "--no-audio",
        "--clear-key",
        CLEAR_KEY,
    ]);
    let encryption = live_encryption(&config)
        .expect("ClearKey の暗号化設定を組み立てられること")
        .expect("ClearKey が設定されること");
    let mut encoder = VpxEncoder::new(VpxCodec::Vp9, 64, 48, 30, 500, 30)
        .expect("VP9 エンコーダを作成できること");
    let frame = encoder
        .encode(&crate::encoder::test_frame(64, 48), 0, true)
        .expect("VP9 のキーフレームをエンコードできること")
        .into_iter()
        .next()
        .expect("キーフレームが出力されること");
    let inputs = PreparedInputs {
        mp4_reader: None,
        reencode_reader: None,
        cmaf_reader: None,
        cmaf_audio_reader: None,
    };
    let video = PreparedVideoEncoder {
        encoder: Some(encoder::VideoEncoder::Vp9(encoder)),
        timescale: None,
        reencode_timescale: None,
        encode_width: 64,
        encode_height: 48,
        encode_fps: 30,
    };
    let track = new_cmaf_video_track(&config, &inputs, &video, Some(&encryption))
        .expect("cmaf の映像 track を組み立てられること");
    let mut cmaf = CmafPublishState {
        packaging: Packaging::Cmaf,
        gate: CmafCatalogGate::new(true, false),
        buffer: CmafMediaBuffer::default(),
        video: Some(track),
        audio: None,
        encryption: Some(encryption),
    };
    record_cmaf_video_sample_entry(&mut cmaf, &frame)
        .expect("対応する sample entry を暗号化できること");
    let track = cmaf.video.as_ref().expect("映像 track があること");
    assert!(
        matches!(track.sample_entry.as_ref(), Some(SampleEntry::Encv(_))),
        "sample entry が encv に置き換わること"
    );
    assert!(
        matches!(track.subsample.as_ref(), Some(VideoSubsampleState::Vp9(_))),
        "VP9 の subsample 組み立て状態を持つこと"
    );
}

/// ライブ LOCMAF / cmaf の ClearKey がカタログの Content Protection に載ること
#[test]
fn prepare_catalog_tracks_adds_clearkey_content_protection() {
    use shiguredo_moqt::msf::CmsfScheme;

    use crate::cli::AudioCodec;

    const CLEAR_KEY: &str = "01234567-89ab-cdef-0123-456789abcdef:00112233445566778899aabbccddeeff";
    for (packaging, msf_packaging) in [
        ("locmaf", MsfPackaging::Locmaf),
        ("cmaf", MsfPackaging::Cmaf),
    ] {
        let config = config_with(&[
            "--packaging",
            packaging,
            "--no-video",
            "--clear-key",
            CLEAR_KEY,
        ]);
        let inputs = PreparedInputs {
            mp4_reader: None,
            reencode_reader: None,
            cmaf_reader: None,
            cmaf_audio_reader: None,
        };
        let video = PreparedVideoEncoder {
            encoder: None,
            timescale: None,
            reencode_timescale: None,
            encode_width: 0,
            encode_height: 0,
            encode_fps: 0,
        };
        let encoder = AudioEncoder::new(AudioCodec::Opus, 48_000, 1, 64)
            .expect("Opus エンコーダを作れること");
        let audio = PreparedAudioEncoder {
            encoder: Some(encoder),
            samples_per_frame: Some(960),
            timescale: None,
            config_bytes: Some(Vec::new()),
        };

        let tracks = prepare_catalog_tracks(&config, &inputs, &video, &audio)
            .expect("カタログのトラックを組み立てられること");
        assert_eq!(
            tracks.content_protections.len(),
            1,
            "音声 track の ClearKey entry を 1 つ持つこと: {packaging}"
        );
        let entry = &tracks.content_protections[0];
        assert_eq!(
            entry.ref_id, "cp-audio-0",
            "音声 track の refID であること: {packaging}"
        );
        assert_eq!(
            entry.default_kids,
            vec!["01234567-89ab-cdef-0123-456789abcdef".to_string()],
            "KID が defaultKID に載ること: {packaging}"
        );
        assert_eq!(
            entry.scheme,
            CmsfScheme::Cenc,
            "scheme が cenc であること: {packaging}"
        );
        assert_eq!(
            entry.drm_system.system_id, "e2719d58-a985-b3c9-781a-b030af78d30e",
            "systemID が DASH-IF Clear Key の値であること: {packaging}"
        );
        assert!(
            entry.drm_system.pssh.is_some(),
            "ClearKey の pssh が載ること: {packaging}"
        );
        let catalog_audio = tracks.audio.as_ref().expect("音声トラックを載せること");
        assert_eq!(
            catalog_audio.packaging, msf_packaging,
            "{packaging} の packaging であること"
        );
        assert_eq!(
            catalog_audio.content_protection_ref_ids,
            Some(vec!["cp-audio-0".to_string()]),
            "音声 track が ClearKey entry を参照すること: {packaging}"
        );
        assert!(
            catalog_audio.init_segment.is_none(),
            "init segment はカタログ確定時に設定すること: {packaging}"
        );
    }
}

/// 受信した SUBSCRIBE / FETCH の Full Track Name の照合を固定する
///
/// draft-ietf-moq-transport-23 §2.4.1 (Track Naming): Track は Track Namespace と Track Name
/// の組で識別される。track 名だけで判定すると、別 namespace の要求に自分の namespace の
/// コンテンツを返してしまう。
mod published_track_tests {
    use super::*;

    /// 自分の namespace の配信中の track は種別を返すこと
    #[test]
    fn own_namespace_returns_the_published_track() {
        let config = config_with(&[]);
        let own = namespace(&["moq", "example"]);
        assert_eq!(
            published_track(&config, &own, b"video"),
            Some(PublishedTrack::Video),
            "既定の映像 track 名は Video であること"
        );
        assert_eq!(
            published_track(&config, &own, AUDIO_TRACK_NAME.as_bytes()),
            Some(PublishedTrack::Audio),
            "音声 track は Audio であること"
        );
        assert_eq!(
            published_track(&config, &own, MSF_CATALOG_TRACK_NAME),
            Some(PublishedTrack::Catalog),
            "カタログ track は Catalog であること"
        );
        assert_eq!(
            published_track(&config, &own, b"unknown"),
            None,
            "配信していない track 名は None であること"
        );
        assert_eq!(
            published_track(&config, &own, SAP_TIMELINE_TRACK_NAME.as_bytes()),
            None,
            "--sap-timeline を指定しないときは timeline track を配信しないこと"
        );
        let timeline_config = config_with(&["--packaging", "cmaf", "--sap-timeline"]);
        assert_eq!(
            published_track(&timeline_config, &own, SAP_TIMELINE_TRACK_NAME.as_bytes()),
            Some(PublishedTrack::SapTimeline),
            "SAP Type timeline track は SapTimeline であること"
        );
    }

    /// 別 namespace の要求は track 名が同じでも None を返すこと
    #[test]
    fn other_namespace_returns_none() {
        let config = config_with(&[]);
        // 別の namespace、区切りの異なる namespace、自分の namespace の前方一致や延長はどれも別物である
        let others = [
            namespace(&["other", "example"]),
            namespace(&["moq-example"]),
            namespace(&["moq", "example", "sub"]),
            namespace(&["moq"]),
        ];
        for other in &others {
            for name in [
                b"video".as_slice(),
                AUDIO_TRACK_NAME.as_bytes(),
                MSF_CATALOG_TRACK_NAME,
            ] {
                assert_eq!(
                    published_track(&config, other, name),
                    None,
                    "別 namespace の {} は None であること: {other:?}",
                    String::from_utf8_lossy(name)
                );
            }
        }
    }

    /// 配信していない映像 / 音声は None を返し、カタログは常に返すこと
    #[test]
    fn disabled_media_returns_none_but_catalog_remains() {
        let own = namespace(&["moq", "example"]);

        let config = config_with(&["--no-video"]);
        assert_eq!(
            published_track(&config, &own, b"video"),
            None,
            "映像を配信しない場合は映像 track が None であること"
        );
        assert_eq!(
            published_track(&config, &own, AUDIO_TRACK_NAME.as_bytes()),
            Some(PublishedTrack::Audio),
            "音声は配信を続けること"
        );
        assert_eq!(
            published_track(&config, &own, MSF_CATALOG_TRACK_NAME),
            Some(PublishedTrack::Catalog),
            "映像が無くてもカタログは返すこと"
        );

        let config = config_with(&["--no-audio"]);
        assert_eq!(
            published_track(&config, &own, AUDIO_TRACK_NAME.as_bytes()),
            None,
            "音声を配信しない場合は音声 track が None であること"
        );
        assert_eq!(
            published_track(&config, &own, b"video"),
            Some(PublishedTrack::Video),
            "映像は配信を続けること"
        );

        // 音声を配信しない場合は映像 track 名に audio を使える。判定の順序によらず Video になる
        let config = config_with(&["--no-audio", "--track-name", "audio"]);
        assert_eq!(
            published_track(&config, &own, AUDIO_TRACK_NAME.as_bytes()),
            Some(PublishedTrack::Video),
            "--track-name audio の映像 track は Video であること"
        );
        assert_eq!(
            published_track(&config, &own, MSF_CATALOG_TRACK_NAME),
            Some(PublishedTrack::Catalog),
            "音声が無くてもカタログは返すこと"
        );
    }

    /// 映像 track 名は `--track-name` に従うこと
    #[test]
    fn custom_video_track_name_is_matched() {
        let config = config_with(&["--track-name", "camera"]);
        let own = namespace(&["moq", "example"]);
        assert_eq!(
            published_track(&config, &own, b"camera"),
            Some(PublishedTrack::Video),
            "--track-name の名前が Video であること"
        );
        assert_eq!(
            published_track(&config, &own, b"video"),
            None,
            "既定名はもう配信していないため None であること"
        );
    }
}

/// GOAWAY の適用範囲と New Session URI から publisher の動作を決める判断を固定する
///
/// draft-ietf-moq-transport-23 §6.6.1 (Graceful Session Migration) / §9.2 (GOAWAY)。
mod goaway_action_tests {
    use super::*;

    /// control stream の GOAWAY は session 全体の移行になること
    ///
    /// New Session URI の有無にかかわらず、control stream の GOAWAY は session 全体を
    /// 移行する (§6.6.1)。
    #[test]
    fn control_stream_goaway_migrates_the_session() {
        assert_eq!(
            goaway_action(MigrationScope::Session, true),
            GoawayAction::MigrateSession,
            "空の New Session URI でも session 全体を移行すること"
        );
        assert_eq!(
            goaway_action(MigrationScope::Session, false),
            GoawayAction::MigrateSession,
            "New Session URI 付きでも session 全体を移行すること"
        );
    }

    /// request stream の GOAWAY が現在の session を指すなら再発行すること
    ///
    /// draft-ietf-moq-transport-23 §9.2 (GOAWAY) は、URI が無い場合は「現在の session」で
    /// 当該 request を再発行することを求める。URI が現在の URL と同じ場合も session は
    /// 変わらないため、同じく再発行する。
    #[test]
    fn request_stream_goaway_for_the_current_session_republishes_the_request() {
        assert_eq!(
            goaway_action(MigrationScope::Request(7), true),
            GoawayAction::RepublishRequest(7),
            "空 URI は現在の session での再発行になること"
        );
    }

    /// request stream の GOAWAY が別の session を指すなら当該 request を移行すること
    ///
    /// draft-ietf-moq-transport-23 §9.2 (GOAWAY) は、New Session URI が指定された場合は
    /// その session で当該 request を再発行することを SHOULD とする。main ループは
    /// 専用タスクが確立した side session で当該 PUBLISH だけを再発行する。同じ移行先
    /// URL を指す複数の PUBLISH は 1 本の side session を共有する。
    #[test]
    fn request_stream_goaway_for_another_session_migrates_the_request() {
        assert_eq!(
            goaway_action(MigrationScope::Request(7), false),
            GoawayAction::MigrateRequest(7),
            "移行先 URI 付きの request 単位移行は side session へ移行すること"
        );
    }
}

/// request id から再発行する track を引く判断を固定する
mod publish_track_tests {
    use super::*;

    /// main session の GOAWAY を移行前の request id で解決すること
    ///
    /// 移行済みの track は main ループの request id が side session のものに
    /// 差し替わっているため、旧 session の GOAWAY は移行前の id で照合する。
    /// 未移行の track は現在の main session の id で照合する。
    #[test]
    fn main_goaway_resolves_tracks_from_the_old_request_ids() {
        // 映像だけ移行済み (旧 id 2、side session の id は 0)
        assert_eq!(
            publish_track_for_main_goaway(2, Some(0), Some(1), None, 3, Some(2), None, None, None,),
            PublishTrack::Video,
            "移行済みの映像は移行前の request id で解決すること"
        );
        // 未移行の音声は main session の現在の id で解決する
        assert_eq!(
            publish_track_for_main_goaway(1, Some(0), Some(1), None, 3, Some(2), None, None, None,),
            PublishTrack::Audio,
            "未移行の音声は現在の request id で解決すること"
        );
        // 全 track 移行済みでも旧 id で解決する
        assert_eq!(
            publish_track_for_main_goaway(
                3,
                Some(0),
                Some(1),
                None,
                2,
                Some(4),
                Some(5),
                None,
                Some(3),
            ),
            PublishTrack::Catalog,
            "移行済みのカタログは移行前の request id で解決すること"
        );
        // 旧 id と現在の id が数値で衝突しても、移行済みの track を優先する
        assert_eq!(
            publish_track_for_main_goaway(2, Some(2), Some(1), None, 3, Some(2), None, None, None,),
            PublishTrack::Video,
            "旧 id と現在の id が衝突しても移行前の id を優先すること"
        );
    }

    /// 映像 / 音声 / カタログの request id をそれぞれの track として引くこと
    #[test]
    fn publish_track_for_request_maps_each_request_id() {
        assert_eq!(
            publish_track_for_request(10, Some(10), Some(11), None, 12),
            PublishTrack::Video,
            "映像の request id は映像として引くこと"
        );
        assert_eq!(
            publish_track_for_request(11, Some(10), Some(11), None, 12),
            PublishTrack::Audio,
            "音声の request id は音声として引くこと"
        );
        assert_eq!(
            publish_track_for_request(12, Some(10), Some(11), Some(13), 12),
            PublishTrack::Catalog,
            "カタログの request id はカタログとして引くこと"
        );
        assert_eq!(
            publish_track_for_request(13, Some(10), Some(11), Some(13), 12),
            PublishTrack::SapTimeline,
            "SAP Type timeline の request id は SAP Type timeline として引くこと"
        );
    }

    /// 配信していない track の request id は Unknown になること
    ///
    /// 音声を配信しない場合 (`audio_request_id` が `None`) や、publisher が送っていない
    /// request の id は再発行の対象にしない。
    #[test]
    fn publish_track_for_request_reports_unknown_for_other_requests() {
        assert_eq!(
            publish_track_for_request(9, Some(10), None, None, 12),
            PublishTrack::Unknown,
            "どの PUBLISH の id でもない request は Unknown にすること"
        );
        assert_eq!(
            publish_track_for_request(11, Some(10), None, None, 12),
            PublishTrack::Unknown,
            "音声を配信しないときは音声の id と一致しないこと"
        );
    }

    /// track ごとに固定の Track Alias を返すこと
    ///
    /// 同じ track は session を移しても同じ Track Alias を使い続ける
    /// (§3.1.3 (Track Alias))。Unknown は PUBLISH を持たないため alias も無い。
    #[test]
    fn track_alias_is_fixed_per_track() {
        assert_eq!(
            track_alias(PublishTrack::Video),
            Some(VIDEO_TRACK_ALIAS),
            "映像は映像用の alias であること"
        );
        assert_eq!(
            track_alias(PublishTrack::Audio),
            Some(AUDIO_TRACK_ALIAS),
            "音声は音声用の alias であること"
        );
        assert_eq!(
            track_alias(PublishTrack::SapTimeline),
            Some(SAP_TIMELINE_TRACK_ALIAS),
            "SAP Type timeline は SAP Type timeline 用の alias であること"
        );
        assert_eq!(
            track_alias(PublishTrack::Catalog),
            Some(CATALOG_TRACK_ALIAS),
            "カタログはカタログ用の alias であること"
        );
        assert_eq!(
            track_alias(PublishTrack::Unknown),
            None,
            "PUBLISH を持たない track は alias を返さないこと"
        );
    }

    /// 移行済みの track だけを移行済みと判定すること
    ///
    /// 移行済みの track は main ループが持つ request id が side session のものになって
    /// いるため、旧 session の GOAWAY の照合から外す。
    #[test]
    fn track_migrated_only_reports_the_migrated_track() {
        assert!(
            track_migrated(PublishTrack::Video, true, false, false, false),
            "映像が移行済みなら映像を移行済みと判定すること"
        );
        assert!(
            track_migrated(PublishTrack::Audio, false, true, false, false),
            "音声が移行済みなら音声を移行済みと判定すること"
        );
        assert!(
            track_migrated(PublishTrack::SapTimeline, false, false, true, false),
            "SAP Type timeline が移行済みなら SAP Type timeline を移行済みと判定すること"
        );
        assert!(
            track_migrated(PublishTrack::Catalog, false, false, false, true),
            "カタログが移行済みならカタログを移行済みと判定すること"
        );
        assert!(
            !track_migrated(PublishTrack::Video, false, true, true, true),
            "映像が移行していなければ他の track の移行に影響されないこと"
        );
        assert!(
            !track_migrated(PublishTrack::Unknown, true, true, true, true),
            "Unknown は移行済みと判定しないこと"
        );
    }
}

/// 同じ side session を共有する移行先 URL のキーを固定する
///
/// 同じ URL を指す PUBLISH は 1 本の side session を共有し、URL が違えば別の session を
/// 使う。キーは接続先を決める authority / path と、認可トークン (cat) を含みうる
/// fragment から作る。
mod side_session_key_tests {
    use super::*;

    /// テスト用の URL をパースする
    fn url(text: &str) -> ServerUrl {
        parse_url(text).expect("テスト用の URL をパースできること")
    }

    /// authority、path、fragment が同じ URL は同じキーになること
    #[test]
    fn same_target_url_shares_the_key() {
        assert_eq!(
            side_session_key(&url("moqt://relay.example:443/live#msf:moq-example--video")),
            side_session_key(&url("moqt://relay.example:443/live#msf:moq-example--video")),
            "同じ移行先 URL は同じ side session を共有すること"
        );
    }

    /// fragment が違う URL は別のキーになること
    ///
    /// MSF fragment は track の namespace と認可トークン (cat) を変えうるため、
    /// authority と path が同じでも fragment が違えば別の side session にする。
    #[test]
    fn different_fragment_uses_another_key() {
        assert_ne!(
            side_session_key(&url("moqt://relay.example:443/live#msf:moq-example--video")),
            side_session_key(&url("moqt://relay.example:443/live#msf:moq-example--audio")),
            "fragment が違う URL は別の side session にすること"
        );
        assert_ne!(
            side_session_key(&url("moqt://relay.example:443/live#msf:moq-example--video")),
            side_session_key(&url("moqt://relay.example:443/live")),
            "fragment の有無でも別の side session にすること"
        );
    }

    /// authority または path が違う URL は別のキーになること
    #[test]
    fn different_authority_or_path_uses_another_key() {
        assert_ne!(
            side_session_key(&url("moqt://relay.example:443/live")),
            side_session_key(&url("moqt://other.example:443/live")),
            "authority が違う URL は別の side session にすること"
        );
        assert_ne!(
            side_session_key(&url("moqt://relay.example:443/live")),
            side_session_key(&url("moqt://relay.example:443/other")),
            "path が違う URL は別の side session にすること"
        );
    }

    /// query だけが違う URL は別のキーになり、実値はキーと表示に残らないこと
    #[test]
    fn query_differences_use_another_key_without_leaking_tokens() {
        let first = url("moqt://relay.example:443/live?token=FIRSTSECRET");
        let second = url("moqt://relay.example:443/live?token=SECONDSECRET");
        assert_ne!(side_session_key(&first), side_session_key(&second));
        let key = side_session_key(&first);
        let display = side_session_url_display(&first);
        for secret in ["FIRSTSECRET", "token"] {
            assert!(!key.contains(secret), "キーに実値を含めないこと: {secret}");
            assert!(
                !display.contains(secret),
                "表示に実値を含めないこと: {secret}"
            );
        }
        // draft-ietf-moq-msf-02 §11.1 (URL construction and interpretation): "If the query is
        // absent, the ? separator MUST be omitted." 空の query (`?` の直後が空) は URL として
        // 不正であり、parse_url が InvalidPath で拒否する。
        assert!(
            parse_url("moqt://relay.example:443/live?").is_err(),
            "空の query の URL を拒否すること"
        );
    }

    /// fragment と userinfo の実値がキーと表示に残らないこと
    #[test]
    fn fragment_and_userinfo_are_redacted() {
        let target =
            url("moqt://alice:s3cr3t@relay.example:443/live#msf:moq-example--video&cat=QUJD");
        let key = side_session_key(&target);
        let display = side_session_url_display(&target);
        for secret in ["alice", "s3cr3t", "QUJD", "cat"] {
            assert!(!key.contains(secret), "キーに実値を含めないこと: {secret}");
            assert!(
                !display.contains(secret),
                "表示に実値を含めないこと: {secret}"
            );
        }
        assert!(
            display.contains("relay.example:443"),
            "host と port は表示すること: {display}"
        );
    }
}

/// 移行先の C4M トークンに合わせてカタログ JSON を組み立て直す判断を固定する
///
/// draft-ietf-moq-msf-02 §5.2.42 (Authorization Info): 移行先 URL の `cat` が変わると
/// catalog の track に載せる authInfo も変わる。
mod catalog_rebuild_tests {
    use shiguredo_moqt::msf::{
        CmsfDrmSystem, CmsfEmsg, CmsfScheme, MsfCatalogDocument, MsfCompression,
    };

    use super::*;

    /// テスト用の CatalogContext (音声トラック 1 本だけを持つ)
    fn audio_only_context() -> CatalogContext {
        CatalogContext {
            namespace_text: "moq-example".to_string(),
            track_name: "video".to_string(),
            sync: CatalogSyncParams {
                render_group: CATALOG_RENDER_GROUP,
                target_latency_ms: 200,
            },
            video: None,
            audio: Some(CatalogAudioTrack {
                packaging: MsfPackaging::Loc,
                init_segment: None,
                codec: "opus".to_string(),
                samplerate: AUDIO_SAMPLE_RATE,
                channel_config: AUDIO_CHANNEL_CONFIG.to_string(),
                audio_config_in_objects: true,
                content_protection_ref_ids: None,
                bitrate: 64,
            }),
            content_protections: Vec::new(),
        }
    }

    /// C4M トークンの有無で authInfo が変わること
    ///
    /// 移行先の cat が変わったとき、同じ入力から authInfo を載せ替えた JSON を
    /// 組み立てられることを固定する。
    #[test]
    fn catalog_context_json_reflects_cat_tokens() {
        let context = audio_only_context();

        let without_tokens = context.json(&[]).expect("cat 無しでも組み立てられること");
        let text = String::from_utf8(without_tokens).expect("UTF-8 の JSON であること");
        assert!(
            !text.contains("authInfo"),
            "cat が無いときは authInfo を載せないこと: {text}"
        );

        let with_tokens = context
            .json(&[b"publisher-token".to_vec()])
            .expect("cat 有りでも組み立てられること");
        let text = String::from_utf8(with_tokens).expect("UTF-8 の JSON であること");
        assert!(
            text.contains(r#""authInfo":{"cat":"%cat%"}"#),
            "cat があるときは authInfo を載せること: {text}"
        );
        assert!(
            !text.contains("publisher-token"),
            "配信者のトークンそのものはカタログに載せないこと: {text}"
        );
    }

    /// `--emsg-scheme-uri` の設定がカタログの映像 track にだけ emsg を載せること
    ///
    /// draft-ietf-moq-cmsf-02 §3.7.5 (Event messages): catalog の `emsg` は cmaf の track に
    /// 載せる。moq-pub は映像 track にだけ宣言し、音声 track には載せない。
    #[test]
    fn catalog_context_json_with_emsg_declares_video_emsg_only() {
        let config = config_with(&[
            "--packaging",
            "cmaf",
            "--emsg-scheme-uri",
            "urn:example:emsg",
            "--emsg-value",
            "event-1",
        ]);
        let context = CatalogContext {
            namespace_text: "moq-example".to_string(),
            track_name: "video".to_string(),
            sync: CatalogSyncParams {
                render_group: CATALOG_RENDER_GROUP,
                target_latency_ms: 200,
            },
            video: Some(CatalogVideoTrack {
                packaging: MsfPackaging::Cmaf,
                init_segment: Some(vec![0x00]),
                codec: "av01.0.08M.08".to_string(),
                width: 64,
                height: 48,
                fps: Some(30),
                bitrate: 200,
                max_group_duration_ms: None,
                stream_mapping: StreamMapping::Group,
                video_config_in_objects: false,
                content_protection_ref_ids: None,
            }),
            audio: Some(CatalogAudioTrack {
                packaging: MsfPackaging::Loc,
                init_segment: None,
                codec: "opus".to_string(),
                samplerate: AUDIO_SAMPLE_RATE,
                channel_config: AUDIO_CHANNEL_CONFIG.to_string(),
                audio_config_in_objects: true,
                content_protection_ref_ids: None,
                bitrate: 64,
            }),
            content_protections: Vec::new(),
        };
        let json = context
            .json_with_emsg(&[], catalog_emsg_params(&config))
            .expect("emsg 付きのカタログを組み立てられること");
        let decoded = MsfCatalogDocument::decode(&json, MsfCompression::None)
            .expect("encode したカタログを decode できること");
        let MsfCatalogDocument::Full(catalog) = decoded else {
            panic!("publisher は Full カタログを送ること");
        };
        let video = catalog
            .tracks
            .iter()
            .find(|track| track.role.as_deref() == Some("video"))
            .expect("映像 track を持つこと");
        assert_eq!(
            video.emsg,
            Some(vec![CmsfEmsg {
                scheme_id_uri: "urn:example:emsg".to_string(),
                value: Some("event-1".to_string()),
            }]),
            "映像 track に emsg の宣言が載ること"
        );
        let audio = catalog
            .tracks
            .iter()
            .find(|track| track.role.as_deref() == Some("audio"))
            .expect("音声 track を持つこと");
        assert_eq!(audio.emsg, None, "音声 track に emsg の宣言を載せないこと");
    }

    /// SAP Type timeline track と映像の `emsg` を同時にカタログへ載せること
    ///
    /// draft-ietf-moq-msf-02 §8.3 / draft-ietf-moq-cmsf-02 §3.8.2: SAP Type timeline track は
    /// `packaging` を `eventtimeline`、`eventType` を `CMSF_SAP_TYPE_EVENT_TYPE`、`depends` を
    /// 映像 track 名にして、映像 track の `emsg` 宣言と並べて載せる。
    #[test]
    fn catalog_context_json_with_emsg_and_sap_timeline_declares_both_tracks() {
        let config = config_with(&[
            "--packaging",
            "cmaf",
            "--sap-timeline",
            "--emsg-scheme-uri",
            "urn:example:emsg",
        ]);
        let context = CatalogContext {
            namespace_text: "moq-example".to_string(),
            track_name: "video".to_string(),
            sync: CatalogSyncParams {
                render_group: CATALOG_RENDER_GROUP,
                target_latency_ms: 200,
            },
            video: Some(CatalogVideoTrack {
                packaging: MsfPackaging::Cmaf,
                init_segment: Some(vec![0x00]),
                codec: "av01.0.08M.08".to_string(),
                width: 64,
                height: 48,
                fps: Some(30),
                bitrate: 200,
                max_group_duration_ms: None,
                stream_mapping: StreamMapping::Group,
                video_config_in_objects: false,
                content_protection_ref_ids: None,
            }),
            audio: None,
            content_protections: Vec::new(),
        };
        let json = context
            .json_with_emsg_and_sap_timeline(&[], catalog_emsg_params(&config), config.sap_timeline)
            .expect("SAP Type timeline と emsg を同時に載せたカタログを組み立てられること");
        let decoded = MsfCatalogDocument::decode(&json, MsfCompression::None)
            .expect("encode したカタログを decode できること");
        let MsfCatalogDocument::Full(catalog) = decoded else {
            panic!("publisher は Full カタログを送ること");
        };
        assert_eq!(
            catalog.tracks.len(),
            2,
            "映像と SAP Type timeline の 2 track を持つこと"
        );

        let video = &catalog.tracks[0];
        assert_eq!(
            video.emsg,
            Some(vec![CmsfEmsg {
                scheme_id_uri: "urn:example:emsg".to_string(),
                value: None,
            }]),
            "映像 track の emsg 宣言を維持すること"
        );

        let timeline = &catalog.tracks[1];
        assert_eq!(timeline.name, SAP_TIMELINE_TRACK_NAME);
        assert_eq!(timeline.packaging, MsfPackaging::EventTimeline);
        assert_eq!(
            timeline.event_type.as_deref(),
            Some(shiguredo_moqt::msf::CMSF_SAP_TYPE_EVENT_TYPE),
            "eventType が SAP Type timeline であること"
        );
        assert_eq!(
            timeline.depends,
            vec![shiguredo_moqt::msf::MsfDependency::TrackName(
                "video".to_string()
            )],
            "depends が映像 track 名であること"
        );
        assert!(timeline.is_live, "live 配信の track であること");
        assert_eq!(timeline.namespace.as_deref(), Some("moq-example"));
        assert_eq!(
            timeline.role, None,
            "event timeline track に role を載せないこと"
        );
        assert_eq!(
            timeline.codec, None,
            "event timeline track に codec を載せないこと"
        );
        assert_eq!(
            timeline.init_ref, None,
            "event timeline track に initRef を載せないこと"
        );
    }

    /// context の映像 / 音声の値がカタログのパラメータへそのまま渡ること
    ///
    /// 起動時のカタログ送信を context 経由に整理しても、初回の送信内容 (track 名 /
    /// namespace / codec / 解像度 / bitrate など) が変わらないことを固定する。
    #[test]
    fn catalog_context_track_params_carry_the_values() {
        let context = CatalogContext {
            namespace_text: "moq-example".to_string(),
            track_name: "video".to_string(),
            sync: CatalogSyncParams {
                render_group: CATALOG_RENDER_GROUP,
                target_latency_ms: 200,
            },
            video: Some(CatalogVideoTrack {
                packaging: MsfPackaging::Loc,
                init_segment: None,
                codec: "av01.0.08M.08".to_string(),
                width: 1920,
                height: 1080,
                fps: Some(30),
                bitrate: 5_000,
                max_group_duration_ms: Some(2_000),
                stream_mapping: StreamMapping::Group,
                video_config_in_objects: true,
                content_protection_ref_ids: None,
            }),
            audio: Some(CatalogAudioTrack {
                packaging: MsfPackaging::Loc,
                init_segment: None,
                codec: "opus".to_string(),
                samplerate: AUDIO_SAMPLE_RATE,
                channel_config: AUDIO_CHANNEL_CONFIG.to_string(),
                audio_config_in_objects: true,
                content_protection_ref_ids: None,
                bitrate: 64,
            }),
            content_protections: Vec::new(),
        };

        let (video, audio) = context.track_params();
        let video = video.expect("映像トラックのパラメータがあること");
        assert_eq!(video.track_name, "video", "映像の track 名が渡ること");
        assert_eq!(
            video.namespace, "moq-example",
            "映像の namespace が渡ること"
        );
        assert_eq!(
            video.codec, "av01.0.08M.08",
            "映像の codec 文字列が渡ること"
        );
        assert_eq!(video.width, 1920, "映像の幅が渡ること");
        assert_eq!(video.height, 1080, "映像の高さが渡ること");
        assert_eq!(video.fps, Some(30), "映像のフレームレートが渡ること");
        assert_eq!(video.bitrate, 5_000, "映像の bitrate が渡ること");
        assert_eq!(
            video.max_group_duration_ms,
            Some(2_000),
            "映像の最大 Group 長が渡ること"
        );

        let audio = audio.expect("音声トラックのパラメータがあること");
        assert_eq!(
            audio.track_name, AUDIO_TRACK_NAME,
            "音声の track 名が渡ること"
        );
        assert_eq!(
            audio.namespace, "moq-example",
            "音声の namespace が渡ること"
        );
        assert_eq!(audio.codec, "opus", "音声の codec 文字列が渡ること");
        assert_eq!(
            audio.samplerate, AUDIO_SAMPLE_RATE,
            "音声のサンプリングレートが渡ること"
        );
        assert_eq!(
            audio.channel_config, AUDIO_CHANNEL_CONFIG,
            "音声の channelConfig が渡ること"
        );
        assert_eq!(audio.bitrate, 64, "音声の bitrate が渡ること");
    }

    /// CatalogContext が保持した packaging と CMAF Header をカタログへ渡すこと
    ///
    /// LOCMAF packaging の track は packagingMetadata に version を持ち、
    /// CMAF Header (ftyp + moov) を inline の initDataList entry として initRef から指す
    /// (draft-einarsson-moq-locmaf-02 §5 / §6)。GOAWAY 移行後の再構築でも同じ値を使えるよう、
    /// CatalogContext から build_catalog_json へ渡ることを固定する。
    #[test]
    fn catalog_context_passes_locmaf_packaging_and_init_segment() {
        let init_segment = b"ftypcmfcmoov".to_vec();
        let context = CatalogContext {
            namespace_text: "moq-example".to_string(),
            track_name: "video".to_string(),
            sync: CatalogSyncParams {
                render_group: CATALOG_RENDER_GROUP,
                target_latency_ms: 200,
            },
            video: Some(CatalogVideoTrack {
                packaging: MsfPackaging::Locmaf,
                init_segment: Some(init_segment),
                codec: "av01.0.08M.08".to_string(),
                width: 1920,
                height: 1080,
                fps: None,
                bitrate: 5_000,
                max_group_duration_ms: None,
                stream_mapping: StreamMapping::Group,
                video_config_in_objects: false,
                content_protection_ref_ids: None,
            }),
            audio: None,
            content_protections: Vec::new(),
        };
        let json = context
            .json(&[])
            .expect("locmaf のカタログを組み立てられること");
        let text = String::from_utf8(json).expect("カタログは UTF-8 の JSON であること");
        assert!(
            text.contains(r#""packaging":"locmaf""#),
            "packaging が locmaf であること: {text}"
        );
        assert!(
            text.contains(r#""packagingMetadata":"version=0.4""#),
            "packagingMetadata が version=0.4 であること: {text}"
        );
        assert!(
            text.contains(r#""type":"inline""#),
            "CMAF Header を inline の entry で運ぶこと: {text}"
        );
        assert!(
            !text.contains("streamMapping"),
            "LOCMAF は streamMapping を定義しないこと: {text}"
        );
    }

    /// LOCMAF の音声トラックのカタログが inline の initRef と音声の値を持つこと
    ///
    /// draft-einarsson-moq-locmaf-02 §5 / §6: locmaf の track は packagingMetadata に
    /// version キーを MUST で持ち、initRef が CMAF Header を指す。音声の codec 設定は
    /// CMAF Header の sample entry に含まれるため、Audio Config を Object property で
    /// 送らず、object-property の initDataList entry を持たない。
    /// draft-ietf-moq-msf-02 §5: 音声 track は codec / samplerate / channelConfig /
    /// bitrate を持ち、framerate / maxGopDuration / maxGroupDuration は音声では使わない。
    #[test]
    fn locmaf_audio_catalog_uses_an_inline_init_ref_and_audio_fields() {
        use base64ct::{Base64, Encoding};
        use shiguredo_moqt::msf::MsfInitDataKind;

        let init_segment = b"ftypcmfsmoovaudio".to_vec();
        let context = CatalogContext {
            namespace_text: "moq-example".to_string(),
            track_name: "video".to_string(),
            sync: CatalogSyncParams {
                render_group: CATALOG_RENDER_GROUP,
                target_latency_ms: 200,
            },
            video: None,
            audio: Some(CatalogAudioTrack {
                packaging: MsfPackaging::Locmaf,
                init_segment: Some(init_segment.clone()),
                codec: "opus".to_string(),
                samplerate: 48_000,
                channel_config: "1".to_string(),
                bitrate: 64,
                audio_config_in_objects: false,
                content_protection_ref_ids: None,
            }),
            content_protections: Vec::new(),
        };
        let json = context
            .json(&[])
            .expect("locmaf の音声カタログを組み立てられること");

        // MsfCatalog の decode / encode で往復できること
        let document = MsfCatalogDocument::decode(&json, MsfCompression::None)
            .expect("生成した音声カタログを decode できること");
        let MsfCatalogDocument::Full(catalog) = &document else {
            panic!("完全カタログであること");
        };
        assert_eq!(catalog.tracks.len(), 1, "音声 track を 1 本だけ持つこと");
        let track = &catalog.tracks[0];
        assert_eq!(
            track.packaging,
            MsfPackaging::Locmaf,
            "packaging が locmaf であること"
        );
        assert_eq!(
            track.packaging_metadata.as_deref(),
            Some("version=0.4"),
            "packagingMetadata が version=0.4 であること"
        );
        assert_eq!(
            track.init_ref.as_deref(),
            Some("audio-init"),
            "CMAF Header を指す initRef を持つこと"
        );
        assert_eq!(track.codec.as_deref(), Some("opus"), "codec が載ること");
        assert_eq!(
            track.samplerate,
            Some(48_000),
            "音声のサンプリングレートが載ること"
        );
        assert_eq!(
            track.channel_config.as_deref(),
            Some("1"),
            "音声の channelConfig が載ること"
        );
        assert_eq!(
            track.bitrate,
            Some(64_000),
            "kbps の bitrate が bps で載ること"
        );
        assert_eq!(
            track.role.as_deref(),
            Some("audio"),
            "role が audio であること"
        );
        assert!(
            track.framerate.is_none(),
            "音声では framerate を載せないこと"
        );
        assert!(
            track.max_gop_duration.is_none() && track.max_group_duration.is_none(),
            "音声では maxGopDuration / maxGroupDuration を載せないこと"
        );

        assert_eq!(catalog.init_data_list.len(), 1, "initDataList は 1 entry");
        let entry = &catalog.init_data_list[0];
        assert_eq!(entry.id, "audio-init", "entry の id が映像と重複しないこと");
        assert_eq!(
            entry.kind,
            MsfInitDataKind::Inline,
            "CMAF Header を inline で運ぶこと"
        );
        assert_eq!(
            Base64::decode_vec(&entry.data).expect("inline の data を Base64 で戻せること"),
            init_segment,
            "inline の data が init segment そのものであること"
        );

        let encoded = document
            .encode(MsfCompression::None)
            .expect("生成した音声カタログを encode できること");
        assert_eq!(
            MsfCatalogDocument::decode(&encoded, MsfCompression::None)
                .expect("encode 結果を decode できること"),
            document,
            "生成した音声カタログが往復すること"
        );

        // streamMapping と object-property entry を持たないこと
        let text = String::from_utf8(json).expect("カタログは UTF-8 の JSON であること");
        assert!(
            !text.contains("streamMapping"),
            "LOCMAF は streamMapping を定義しないこと: {text}"
        );
        assert!(
            !text.contains("object-property"),
            "Audio Config の object-property entry を持たないこと: {text}"
        );
    }

    /// LOC packaging の音声トラックのカタログが変わらないこと
    ///
    /// draft-ietf-moq-msf-02 §12.2 (Initialization properties): Audio Config を Object
    /// property で送る track は object-property の initDataList entry を指す initRef を
    /// 持つ。LOCMAF の音声を追加しても、LOC の音声の組み立ては変えない。
    #[test]
    fn loc_audio_catalog_still_uses_the_object_property_init_ref() {
        use shiguredo_moqt::msf::MsfInitDataKind;

        let context = CatalogContext {
            namespace_text: "moq-example".to_string(),
            track_name: "video".to_string(),
            sync: CatalogSyncParams {
                render_group: CATALOG_RENDER_GROUP,
                target_latency_ms: 200,
            },
            video: None,
            audio: Some(CatalogAudioTrack {
                packaging: MsfPackaging::Loc,
                init_segment: None,
                codec: "opus".to_string(),
                samplerate: 48_000,
                channel_config: "1".to_string(),
                bitrate: 64,
                audio_config_in_objects: true,
                content_protection_ref_ids: None,
            }),
            content_protections: Vec::new(),
        };
        let json = context
            .json(&[])
            .expect("loc の音声カタログを組み立てられること");
        let document = MsfCatalogDocument::decode(&json, MsfCompression::None)
            .expect("生成した音声カタログを decode できること");
        let MsfCatalogDocument::Full(catalog) = &document else {
            panic!("完全カタログであること");
        };
        let track = &catalog.tracks[0];
        assert_eq!(
            track.packaging,
            MsfPackaging::Loc,
            "LOC の packaging が変わらないこと"
        );
        assert!(
            track.packaging_metadata.is_none(),
            "LOC では packagingMetadata を載せないこと"
        );
        assert_eq!(
            track.init_ref.as_deref(),
            Some("audio-config"),
            "Audio Config の initRef が変わらないこと"
        );
        assert_eq!(catalog.init_data_list.len(), 1, "initDataList は 1 entry");
        assert_eq!(
            catalog.init_data_list[0].kind,
            MsfInitDataKind::ObjectProperty,
            "LOC の音声は object-property entry を指すこと"
        );
        assert!(
            !catalog.init_data_list[0].data.contains("moov"),
            "LOC の音声は init segment を運ばないこと: {}",
            catalog.init_data_list[0].data
        );
    }

    /// CatalogContext が保持した Content Protection をカタログへ渡すこと
    ///
    /// draft-ietf-moq-cmsf-02 §5.2.1 (Content Protections) / §5.2.2 (Content Protection
    /// Reference IDs): 保護の情報は root にだけ置き、track は refID で参照する。
    /// GOAWAY 移行後の再構築でも同じ値を渡せるよう、CatalogContext から
    /// `build_catalog_json` へ渡ることを固定する。
    #[test]
    fn catalog_context_passes_content_protections() {
        let content_protections = vec![CmsfContentProtection {
            ref_id: "cp-0".to_string(),
            default_kids: vec!["11111111-1111-1111-1111-111111111111".to_string()],
            scheme: CmsfScheme::Cenc,
            drm_system: CmsfDrmSystem {
                system_id: "edef8ba9-79d6-4ace-a3c8-27dcd51d21ed".to_string(),
                la_url: None,
                cert_url: None,
                authz_url: None,
                pssh: Some("AAAAEHBzc2g=".to_string()),
                robustness: None,
            },
        }];
        let context = CatalogContext {
            namespace_text: "moq-example".to_string(),
            track_name: "video".to_string(),
            sync: CatalogSyncParams {
                render_group: CATALOG_RENDER_GROUP,
                target_latency_ms: 200,
            },
            video: Some(CatalogVideoTrack {
                packaging: MsfPackaging::Locmaf,
                init_segment: Some(b"ftypcmfcmoov".to_vec()),
                codec: "av01.0.08M.08".to_string(),
                width: 1920,
                height: 1080,
                fps: None,
                bitrate: 5_000,
                max_group_duration_ms: None,
                stream_mapping: StreamMapping::Group,
                video_config_in_objects: false,
                content_protection_ref_ids: Some(vec!["cp-0".to_string()]),
            }),
            audio: None,
            content_protections,
        };
        let json = context
            .json(&[])
            .expect("保護された track のカタログを組み立てられること");
        let decoded = MsfCatalogDocument::decode(&json, MsfCompression::None)
            .expect("組み立てたカタログを decode できること");
        let MsfCatalogDocument::Full(full) = decoded else {
            panic!("publisher は Full カタログを組み立てること");
        };
        assert_eq!(
            full.content_protections.len(),
            1,
            "root に Content Protection が載ること"
        );
        assert_eq!(
            full.content_protections[0].drm_system.system_id,
            "edef8ba9-79d6-4ace-a3c8-27dcd51d21ed",
            "systemID が載ること"
        );
        assert_eq!(
            full.tracks[0].content_protection_ref_ids.as_deref(),
            Some(&["cp-0".to_string()][..]),
            "track が refID を参照すること"
        );
    }

    /// C4M トークンの並びが同じときだけ再構築しないこと
    #[test]
    fn cat_tokens_changed_compares_the_token_list() {
        assert!(
            !cat_tokens_changed(&[b"abc".to_vec()], &[b"abc".to_vec()]),
            "同じ並びなら再構築しないこと"
        );
        assert!(!cat_tokens_changed(&[], &[]), "両方空なら再構築しないこと");
        assert!(
            cat_tokens_changed(&[], &[b"abc".to_vec()]),
            "トークンが増えたら再構築すること"
        );
        assert!(
            cat_tokens_changed(&[b"abc".to_vec()], &[]),
            "トークンが消えたら再構築すること"
        );
        assert!(
            cat_tokens_changed(&[b"abc".to_vec()], &[b"abd".to_vec()]),
            "トークンの値が変わったら再構築すること"
        );
    }

    /// cmaf のカタログが track ごとの inline の initDataList entry と 1 対 1 の initRef を
    /// 持ち、映像に streamMapping を載せ、object-property の entry を載せないこと
    ///
    /// draft-ietf-moq-cmsf-02 §3.1 (Initialization headers): cmaf の track は initRef を
    /// 必須とし、参照先の entry は inline または track-property である。この publisher は
    /// inline を使う。§3.5 (Stream mapping) / §3.7.3 (Packaging metadata): 映像 track は
    /// streamMapping を packagingMetadata に載せ、音声 track は既定の group のまま
    /// packagingMetadata を載せない。cmaf の Object は LOC property を載せず、Video Config /
    /// Audio Config を Object property で送らないため、draft-ietf-moq-msf-02 §12.2 の
    /// object-property の entry も持たない。
    ///
    /// `cat_tokens` が変わったときのカタログ再構築でも init segment を載せ直せるよう、
    /// `CatalogContext` から `build_catalog_json` へ値が渡ることを固定する。
    #[test]
    fn cmaf_catalog_carries_one_inline_init_data_per_track() {
        use base64ct::{Base64, Encoding};
        use shiguredo_moqt::msf::MsfInitDataKind;

        let video_init_segment = b"ftypcmfcmoov-video".to_vec();
        let audio_init_segment = b"ftypcmfsmoov-audio".to_vec();
        let context = CatalogContext {
            namespace_text: "moq-example".to_string(),
            track_name: "video".to_string(),
            sync: CatalogSyncParams {
                render_group: CATALOG_RENDER_GROUP,
                target_latency_ms: 200,
            },
            video: Some(CatalogVideoTrack {
                packaging: MsfPackaging::Cmaf,
                init_segment: Some(video_init_segment.clone()),
                codec: "av01.0.08M.08".to_string(),
                width: 64,
                height: 64,
                fps: Some(30),
                bitrate: 200,
                max_group_duration_ms: Some(2_000),
                stream_mapping: StreamMapping::Object,
                // cmaf は Object に Video Config を載せないため、真でも entry を作らない
                video_config_in_objects: true,
                content_protection_ref_ids: None,
            }),
            audio: Some(CatalogAudioTrack {
                packaging: MsfPackaging::Cmaf,
                init_segment: Some(audio_init_segment.clone()),
                codec: "opus".to_string(),
                samplerate: AUDIO_SAMPLE_RATE,
                channel_config: AUDIO_CHANNEL_CONFIG.to_string(),
                bitrate: 64,
                // cmaf は Object に Audio Config を載せないため、真でも entry を作らない
                audio_config_in_objects: true,
                content_protection_ref_ids: None,
            }),
            content_protections: Vec::new(),
        };

        // cat トークンの有無で再構築しても、init segment の inline entry が消えないこと
        for cat_tokens in [Vec::new(), vec![b"publisher-token".to_vec()]] {
            let json = context
                .json(&cat_tokens)
                .expect("cmaf のカタログを組み立てられること");
            let document = MsfCatalogDocument::decode(&json, MsfCompression::None)
                .expect("生成した cmaf のカタログを decode できること");
            let MsfCatalogDocument::Full(catalog) = &document else {
                panic!("完全カタログであること");
            };
            assert_eq!(catalog.tracks.len(), 2, "映像と音声の 2 track を持つこと");
            for track in &catalog.tracks {
                assert_eq!(
                    track.packaging,
                    MsfPackaging::Cmaf,
                    "track '{}' の packaging が cmaf であること",
                    track.name
                );
                assert!(
                    track.content_protection_ref_ids.is_none(),
                    "保護されていない cmaf の track は contentProtectionRefIDs を持たないこと: {}",
                    track.name
                );
            }
            let video = catalog
                .tracks
                .iter()
                .find(|track| track.name == "video")
                .expect("映像 track があること");
            assert_eq!(
                video.packaging_metadata.as_deref(),
                Some("streamMapping=object"),
                "cmaf の映像 track は選択した streamMapping を載せること"
            );
            let audio = catalog
                .tracks
                .iter()
                .find(|track| track.name == "audio")
                .expect("音声 track があること");
            assert!(
                audio.packaging_metadata.is_none(),
                "cmaf の音声 track は既定の group として packagingMetadata を載せないこと"
            );
            // track の initRef と entry が 1 対 1 に対応すること
            let track_init_refs: Vec<&str> = catalog
                .tracks
                .iter()
                .map(|track| {
                    track
                        .init_ref
                        .as_deref()
                        .expect("cmaf の track は initRef を必須とすること")
                })
                .collect();
            assert_eq!(
                track_init_refs,
                vec!["video-init", "audio-init"],
                "映像と音声がそれぞれ自分の entry を指すこと"
            );
            assert_eq!(
                catalog.init_data_list.len(),
                2,
                "track ごとに 1 つの inline entry を持つこと"
            );
            for entry in &catalog.init_data_list {
                assert_eq!(
                    entry.kind,
                    MsfInitDataKind::Inline,
                    "cmaf の initDataList entry は inline であること"
                );
            }
            for (entry_id, expected) in [
                ("video-init", &video_init_segment),
                ("audio-init", &audio_init_segment),
            ] {
                let entry = catalog
                    .init_data_list
                    .iter()
                    .find(|entry| entry.id == entry_id)
                    .expect("track の initRef が指す entry があること");
                assert_eq!(
                    &Base64::decode_vec(&entry.data)
                        .expect("inline の data を Base64 で戻せること"),
                    expected,
                    "inline の data が track の init segment そのものであること"
                );
            }
            // cmaf は object-property の entry を持たないこと
            let text = String::from_utf8(json).expect("カタログは UTF-8 の JSON であること");
            assert!(
                !text.contains("object-property"),
                "cmaf は object-property の entry を載せないこと: {text}"
            );
            assert!(
                text.contains(r#""packagingMetadata":"streamMapping=object""#),
                "cmaf の映像 track に streamMapping=object が出力されること: {text}"
            );
        }
    }
}

/// cmaf のカタログ公開状態の遷移を固定する
///
/// `location` の更新規則、完全カタログの初回送出の完了、メディアを公開できるかの判断は
/// `run_publisher_loop` の中でだけ動く。入力と制御イベントの到着順は `select!` で決まらず、
/// モックも使えないため、I/O を持たない型の単体テストで状態遷移を固定する。
mod cmaf_publication_tests {
    use super::*;

    /// カタログ Object の送出結果を組み立てる
    fn publish_result(
        publish_filter: Option<ObjectFilterOutcome>,
        publish_error: Option<Error>,
        peer_filter_passed: bool,
        peer_delivered: bool,
    ) -> CatalogPublishResult {
        CatalogPublishResult {
            publish_filter,
            publish_error,
            peer_filter_passed,
            peer_delivered,
        }
    }

    /// カタログ Object の Location を組み立てる
    fn catalog_location(group_id: u64) -> Location {
        Location {
            group_id,
            object_id: 0,
        }
    }

    /// 確定前はカタログを送れず、確定だけではメディアを公開できないこと
    ///
    /// cmaf は最初の sample が揃うまでカタログを確定できず、確定しただけでは購読者へ
    /// 届いていない。`json` と `location` と初回送出の完了を別々に扱うことを固定する。
    #[test]
    fn a_confirmed_catalog_cannot_publish_media_until_it_is_delivered() {
        let mut publication = CatalogPublication::deferred();
        assert!(!publication.can_republish(), "確定前は再送できないこと");
        assert!(
            !publication.can_publish_media(),
            "確定前はメディアを公開できないこと"
        );
        assert!(publication.json().is_none(), "確定前は JSON が無いこと");
        assert!(
            publication.group_id().is_none(),
            "確定前は Group ID が無いこと"
        );
        assert!(
            publication.location.is_none(),
            "確定前は Location が無いこと"
        );

        publication.confirm(10, b"catalog".to_vec());
        assert!(publication.can_republish(), "確定後は再送できること");
        assert_eq!(publication.json(), Some(b"catalog".as_slice()));
        assert_eq!(publication.group_id(), Some(10));
        assert!(
            !publication.can_publish_media(),
            "確定だけではメディアを公開できないこと"
        );
        assert!(
            publication.location.is_none(),
            "送出するまでは Location を持たないこと"
        );
    }

    /// cmaf は購読フィルタが 1 つでも Pass すれば、書き込みに失敗しても Location を
    /// 更新すること
    ///
    /// session 層は Object が購読の filter を通った時点で Largest Object を記録するため、
    /// moq-pub 側の Location も filter の Pass だけで進める。書き込みの失敗は Location の
    /// 更新条件にしない。
    #[test]
    fn cmaf_updates_the_location_when_any_filter_passes() {
        let mut publication = CatalogPublication::deferred();
        publication.confirm(10, b"catalog".to_vec());

        // 全購読で Skip した場合は Location を更新しない
        publication.record_publish_result(
            Packaging::Cmaf,
            10,
            &publish_result(Some(ObjectFilterOutcome::Skip), None, false, false),
        );
        assert!(
            publication.location.is_none(),
            "全購読で Skip したら Location を更新しないこと"
        );

        // PUBLISH の filter が Pass で、書き込みに失敗しても Location は更新する
        publication.record_publish_result(
            Packaging::Cmaf,
            11,
            &publish_result(
                Some(ObjectFilterOutcome::Pass),
                Some(Error::from(TransportError::ConnectionClosed)),
                false,
                false,
            ),
        );
        assert_eq!(
            publication.location,
            Some(catalog_location(11)),
            "filter の Pass だけで Location を進めること"
        );
        assert!(
            !publication.can_publish_media(),
            "filter の Pass だけではメディアを公開しないこと"
        );
    }

    /// cmaf は完全カタログを正常に送出するまでメディアを公開せず、一度公開したら
    /// 再送の失敗で未公開に戻らないこと
    ///
    /// 受信 SUBSCRIBE の購読で filter を通っても書き込みに失敗した場合は、購読者は
    /// カタログを受け取っていないためメディアを公開しない。初回の送出または再送で
    /// 一度でも正常に送出したら公開を維持する。
    #[test]
    fn cmaf_publishes_media_after_the_first_successful_delivery() {
        let mut publication = CatalogPublication::deferred();
        publication.confirm(10, b"catalog".to_vec());

        // 受信 SUBSCRIBE の購読で filter は通ったが、送出に失敗した
        publication.record_publish_result(
            Packaging::Cmaf,
            11,
            &publish_result(None, None, true, false),
        );
        assert_eq!(
            publication.location,
            Some(catalog_location(11)),
            "購読の filter が Pass したら Location を進めること"
        );
        assert!(
            !publication.can_publish_media(),
            "正常な送出が無ければメディアを公開しないこと"
        );

        // 再送で受信 SUBSCRIBE の購読に正常に送出した
        publication.record_publish_result(
            Packaging::Cmaf,
            12,
            &publish_result(None, None, true, true),
        );
        assert!(
            publication.can_publish_media(),
            "再送で初めて正常に送出してもメディアを公開できること"
        );

        // 公開後の再送が全購読で Skip しても公開を維持し、Location も戻さない
        publication.record_publish_result(
            Packaging::Cmaf,
            13,
            &publish_result(Some(ObjectFilterOutcome::Skip), None, false, false),
        );
        assert!(
            publication.can_publish_media(),
            "再送の失敗で未公開に戻らないこと"
        );
        assert_eq!(
            publication.location,
            Some(catalog_location(12)),
            "Skip した再送の Group ID で Location を進めないこと"
        );
    }

    /// loc は PUBLISH の filter が Pass で送出エラーが無いときだけ Location を
    /// 更新すること (従来どおり)
    #[test]
    fn loc_updates_the_location_only_after_a_successful_publish() {
        let mut publication =
            CatalogPublication::initial(5, b"catalog".to_vec(), catalog_location(5));
        assert!(
            publication.can_publish_media(),
            "起動時に送出済みの loc はメディアを公開できること"
        );

        publication.record_publish_result(
            Packaging::Loc,
            6,
            &publish_result(
                Some(ObjectFilterOutcome::Pass),
                Some(Error::from(TransportError::ConnectionClosed)),
                false,
                false,
            ),
        );
        assert_eq!(
            publication.location,
            Some(catalog_location(5)),
            "filter が Pass でも送出エラーがあれば Location を更新しないこと"
        );

        publication.record_publish_result(
            Packaging::Loc,
            7,
            &publish_result(Some(ObjectFilterOutcome::Skip), None, false, false),
        );
        assert_eq!(
            publication.location,
            Some(catalog_location(5)),
            "Skip では Location を更新しないこと"
        );

        publication.record_publish_result(
            Packaging::Loc,
            8,
            &publish_result(Some(ObjectFilterOutcome::Pass), None, false, false),
        );
        assert_eq!(
            publication.location,
            Some(catalog_location(8)),
            "正常に送出したら Location を更新すること"
        );
    }

    /// カタログの track から packaging を決めること
    ///
    /// 1 つの配信では映像 / 音声に同じ packaging を使う。`location` の更新規則を選ぶのに
    /// 使うため、track の値から cmaf / loc を決められることを固定する。
    #[test]
    fn catalog_packaging_follows_the_track_packaging() {
        let sync = CatalogSyncParams {
            render_group: CATALOG_RENDER_GROUP,
            target_latency_ms: 200,
        };
        let video = |packaging| CatalogVideoTrack {
            packaging,
            init_segment: None,
            codec: "av01.0.08M.08".to_string(),
            width: 64,
            height: 64,
            fps: Some(30),
            bitrate: 200,
            max_group_duration_ms: None,
            stream_mapping: StreamMapping::Group,
            video_config_in_objects: false,
            content_protection_ref_ids: None,
        };
        for (packaging, expected) in [
            (MsfPackaging::Loc, Packaging::Loc),
            (MsfPackaging::Cmaf, Packaging::Cmaf),
            (MsfPackaging::Locmaf, Packaging::Locmaf),
        ] {
            let context = CatalogContext {
                namespace_text: "moq-example".to_string(),
                track_name: "video".to_string(),
                sync,
                video: Some(video(packaging)),
                audio: None,
                content_protections: Vec::new(),
            };
            assert_eq!(
                catalog_packaging(&context),
                expected,
                "packaging {packaging:?} の扱いが一致すること"
            );
        }
    }
}

/// cmaf のカタログ確定の契機と保持量の上限を固定する
///
/// 擬似キャプチャの入力と制御イベントの到着順は `run_publisher_loop` の `select!` で
/// 決まらず、モックも使えないため、判断だけを持つ型の単体テストで固定する。
mod cmaf_catalog_gate_tests {
    use super::*;

    /// 最初のキーフレームより前の映像 sample は捨て、契機にも保持量にも数えないこと
    ///
    /// 映像の先頭がキーフレームでない場合、その sample で確定してしまうと init segment を
    /// 作れない。キーフレームが届くまで待つことを固定する。
    #[test]
    fn a_non_keyframe_before_the_first_keyframe_is_discarded() {
        let mut gate = CmafCatalogGate::new(true, false);
        assert!(
            !gate
                .record_video_sample(false, 10)
                .expect("破棄する sample の判定は失敗しないこと"),
            "先頭の非キーフレームは保持しないこと"
        );
        assert!(!gate.is_ready(), "破棄した sample では確定しないこと");
        assert_eq!(
            gate.buffered_samples, 0,
            "破棄した sample を保持量に数えないこと"
        );
        assert_eq!(
            gate.buffered_bytes, 0,
            "破棄した sample をバイト数に数えないこと"
        );

        assert!(
            gate.record_video_sample(true, 4)
                .expect("最初のキーフレームの判定は失敗しないこと"),
            "最初のキーフレームは保持すること"
        );
        assert!(gate.is_ready(), "キーフレームが届いたら確定できること");
        assert_eq!(gate.buffered_samples, 1);
        assert_eq!(gate.buffered_bytes, 4);
    }

    /// 配信する全 track の最初の保持 sample が揃うまで確定しないこと
    #[test]
    fn every_required_track_must_arrive_before_the_catalog_is_ready() {
        let mut gate = CmafCatalogGate::new(true, true);
        gate.record_video_sample(true, 4)
            .expect("映像のキーフレームを保持できること");
        assert!(
            !gate.is_ready(),
            "音声の最初の sample が届くまで確定しないこと"
        );
        gate.record_audio_sample(3)
            .expect("音声の sample を保持できること");
        assert!(gate.is_ready(), "映像と音声が揃ったら確定できること");
        assert_eq!(gate.buffered_samples, 2);
        assert_eq!(gate.buffered_bytes, 7);
    }

    /// 配信しない track は確定の契機に数えないこと
    ///
    /// `--no-audio` や `--input-mp4` のように音声を配信しない配信では、音声の sample を
    /// 待たずに映像だけで確定する。
    #[test]
    fn tracks_that_are_not_published_are_not_awaited() {
        let mut video_only = CmafCatalogGate::new(true, false);
        video_only
            .record_video_sample(true, 4)
            .expect("映像だけの配信で確定できること");
        assert!(video_only.is_ready(), "映像だけで確定できること");

        let mut audio_only = CmafCatalogGate::new(false, true);
        audio_only
            .record_audio_sample(3)
            .expect("音声だけの配信で確定できること");
        assert!(audio_only.is_ready(), "音声だけで確定できること");
    }

    /// 保持する sample 数とバイト数がそれぞれの上限を超えたらエラーになること
    ///
    /// 上限は必要な sample (映像はキーフレーム) が揃わないまま入力を読み続けないための
    /// 期限である。上限ちょうどまでは保持でき、1 件でも超えたらメディアを公開せずに
    /// エラーにすることを固定する。
    #[test]
    fn buffered_samples_and_bytes_are_limited_independently() {
        // sample 数の上限ちょうどまでは保持できる
        let mut sample_limit = CmafCatalogGate::new(true, false);
        for index in 0..CMAF_MAX_BUFFERED_SAMPLES {
            sample_limit
                .record_video_sample(index == 0, 0)
                .expect("上限内の sample を保持できること");
        }
        assert_eq!(sample_limit.buffered_samples, CMAF_MAX_BUFFERED_SAMPLES);
        let error = sample_limit
            .record_video_sample(false, 0)
            .expect_err("上限を超えた sample 数はエラーになること");
        assert!(
            format!("{error}").contains("samples were buffered"),
            "sample 数の上限超過であることが分かること: {error}"
        );

        // バイト数の上限ちょうどまでは保持できる
        let mut byte_limit = CmafCatalogGate::new(true, false);
        byte_limit
            .record_video_sample(true, CMAF_MAX_BUFFERED_BYTES)
            .expect("上限内のバイト数を保持できること");
        assert_eq!(byte_limit.buffered_bytes, CMAF_MAX_BUFFERED_BYTES);
        let error = byte_limit
            .record_video_sample(false, 1)
            .expect_err("上限を超えたバイト数はエラーになること");
        assert!(
            format!("{error}").contains("bytes of samples were buffered"),
            "バイト数の上限超過であることが分かること: {error}"
        );

        // 保持量を 0 に戻したら、再び上限まで保持できる
        sample_limit.clear_buffered();
        assert_eq!(sample_limit.buffered_samples, 0);
        assert_eq!(sample_limit.buffered_bytes, 0);
        for _ in 0..CMAF_MAX_BUFFERED_SAMPLES {
            sample_limit
                .record_video_sample(false, 0)
                .expect("保持量を戻したら再び上限まで保持できること");
        }
    }
}

/// 配信中の sample entry の変化の検出を固定する
///
/// cmaf は init segment を配信の途中で差し替えない。エンコーダ経路ではキーフレームごとに
/// sample entry を組み直し、最初の entry と比べる。I/O を持たない比較関数の単体テストで、
/// 同じ設定では変化なし、解像度が変わった keyframe では変化ありになることを固定する。
mod cmaf_sample_entry_tests {
    use super::*;

    use shiguredo_mp4::bitstream::vp8::{Vp8SampleEntryConfig, build_vp08_box};

    /// 幅と高さだけを変えた VP8 の sample entry を組み立てる
    fn vp8_sample_entry(width: u16, height: u16) -> SampleEntry {
        SampleEntry::Vp08(build_vp08_box(&Vp8SampleEntryConfig {
            video_full_range_flag: false,
            colour_primaries: Vp8SampleEntryConfig::COLOUR_PRIMARIES_UNSPECIFIED,
            transfer_characteristics: Vp8SampleEntryConfig::TRANSFER_CHARACTERISTICS_UNSPECIFIED,
            matrix_coefficients: Vp8SampleEntryConfig::MATRIX_COEFFICIENTS_UNSPECIFIED,
            width,
            height,
        }))
    }

    /// 同じ設定の sample entry は変化として扱わないこと
    #[test]
    fn an_unchanged_sample_entry_is_accepted() {
        let initial = vp8_sample_entry(320, 240);
        let current = vp8_sample_entry(320, 240);
        assert!(
            ensure_cmaf_sample_entry_unchanged(&initial, &current).is_ok(),
            "同じ設定の sample entry はエラーにしないこと"
        );
    }

    /// 解像度が変わった keyframe の sample entry を検出すること
    #[test]
    fn a_changed_resolution_is_detected() {
        let initial = vp8_sample_entry(320, 240);
        let changed = vp8_sample_entry(640, 480);
        let error = ensure_cmaf_sample_entry_unchanged(&initial, &changed)
            .expect_err("解像度が変わった sample entry はエラーになること");
        assert!(
            format!("{error}").contains("sample entry changed"),
            "変化を検出したことが分かること: {error}"
        );
    }
}

/// 映像 Group の結線 (キーフレーム要求、Group 開始の観測、カタログ宣言) を固定する
///
/// `pipeline::run` の映像入力分岐は実 relay や capture が無いと駆動できないため、
/// `run` から抽出した関数を直接呼ぶ。出力フレームは `build_video_loc_properties` の
/// テストと同じく [`EncodedFrame`] を直接組み立て、エンコーダは実物 (AV1) を使う。
///
/// `run` から抽出した関数を呼ぶだけの配線は、呼び出し自体を削除してもこのテストでは
/// 検出できない。変異試験の対象は関数内の判定・換算・観測・宣言に置き、`run` からの
/// 呼び出しはレビューで確認する。
mod gop_wiring_tests {
    use super::*;

    /// テスト用の映像出力フレームを構築する
    ///
    /// Timestamp とキーフレームかどうかだけを変えたフレーム列を作る。実際の
    /// [`EncodedFrame`] を直接組み立て、モックやスタブは使わない。
    fn encoded_frame(timestamp: u64, is_keyframe: bool) -> EncodedFrame {
        EncodedFrame {
            data: vec![0x00].into(),
            is_keyframe,
            timestamp,
            video_config: None,
        }
    }

    /// キーフレーム要求が出た入力が、実エンコーダでキーフレームとして出力されること
    ///
    /// `encode_video_input` が encoder へ渡す強制引数を常に `false` にすると、
    /// 時間ベースの要求がエンコーダへ届かず、このテストが落ちる。先頭フレームの
    /// キーフレームで Group を開始させ、`--gop-duration` が経過した 2 フレーム目で
    /// 要求を出す。安全弁のキーフレーム間隔 (600 フレーム) は 2 フレーム目では発火
    /// しないため、2 フレーム目がキーフレームになるのは強制が届いた場合だけである。
    #[test]
    fn encode_video_input_sends_the_forced_keyframe_to_the_encoder() {
        let mut encoder = encoder::VideoEncoder::Av1(Box::new(
            encoder::av1::Av1Encoder::new(64, 48, 30, 500, 600)
                .expect("AV1 エンコーダを作成できること"),
        ));
        let mut tracker = GopTracker::new(2_000);

        // 先頭フレームで Group を開始する (エンコーダは先頭フレームを必ずキーフレームにする)
        let first = encode_video_input(&mut encoder, &mut tracker, &encoder::test_frame(64, 48), 0)
            .expect("先頭フレームの AV1 エンコードに成功すること");
        assert!(
            first.iter().any(|frame| frame.is_keyframe),
            "先頭フレームはキーフレームとして出力されること"
        );
        // run と同じ順序で、出力されたキーフレームを観測して次の要求の基準にする
        observe_encoded_frames(&mut tracker, &first, None);

        // 直前のキーフレームから 2 秒 (gop_duration) 経過した入力で要求が出る
        let forced = encode_video_input(
            &mut encoder,
            &mut tracker,
            &encoder::test_frame(64, 48),
            2_000_000,
        )
        .expect("2 フレーム目の AV1 エンコードに成功すること");
        assert!(
            forced.iter().any(|frame| frame.is_keyframe),
            "要求したフレームがキーフレームとして出力されること: {:?}",
            forced
                .iter()
                .map(|frame| frame.is_keyframe)
                .collect::<Vec<_>>()
        );
        assert_eq!(
            forced.first().map(|frame| frame.timestamp),
            Some(2_000_000),
            "出力フレームには入力の Timestamp が載ること"
        );
    }

    /// 出力フレームの Timestamp を timescale からマイクロ秒へ換算して観測すること
    ///
    /// `observe_encoded_frames` が `frame_timestamp_us` を通さず
    /// [`EncodedFrame::timestamp`] をそのまま使うと、90000 タイムスケールの
    /// PTS 180000 が 180000 マイクロ秒の Group 長として返り、このテストが落ちる。
    /// 戻り値だけでなく、換算した時刻が次のキーフレーム要求の基準になっていることも
    /// 確かめる。
    #[test]
    fn observe_encoded_frames_converts_timestamps_to_microseconds() {
        // 90000 タイムスケールの PTS。180000 は 2 秒であり、gop_duration と等しい
        let frames = [
            encoded_frame(0, true),
            encoded_frame(90_000, false),
            encoded_frame(180_000, true),
        ];
        let mut tracker = GopTracker::new(2_000);
        let durations = observe_encoded_frames(&mut tracker, &frames, Some(90_000));
        assert_eq!(
            durations,
            vec![None, Some(2_000_000)],
            "キーフレームごとの直前 Group 長がマイクロ秒で返ること"
        );
        // 換算した 2 秒を基準にすると、3 秒ではまだ gop_duration に達しない
        assert!(
            !tracker.request_keyframe_if_due(3_000_000),
            "換算した 2 秒を基準に、gop_duration が経過するまでは要求しないこと"
        );
        assert!(
            tracker.request_keyframe_if_due(4_000_000),
            "換算した 2 秒から gop_duration が経過したら要求すること"
        );
    }

    /// 観測したキーフレームが次のキーフレーム要求の基準になること
    ///
    /// `observe_encoded_frames` から `observe_keyframe` の呼び出しを削除すると、
    /// トラッカーは Group を開始した時刻を知らないままになり、時間ベースの
    /// キーフレーム要求が一度も出なくなる。そのため、観測後の要求の有無で
    /// 呼び出しの欠落を検出する。
    #[test]
    fn observe_encoded_frames_moves_the_keyframe_request_reference() {
        // live capture と同じく timescale を載せないフレーム列
        let frames = [
            encoded_frame(1_000_000, true),
            encoded_frame(2_000_000, false),
            encoded_frame(3_000_000, true),
        ];
        let mut tracker = GopTracker::new(2_000);
        let durations = observe_encoded_frames(&mut tracker, &frames, None);
        assert_eq!(
            durations,
            vec![None, Some(2_000_000)],
            "最後に観測したキーフレームの直前 Group 長が返ること"
        );
        assert!(
            !tracker.request_keyframe_if_due(4_999_999),
            "観測したキーフレームから gop_duration の 1 マイクロ秒手前では要求しないこと"
        );
        assert!(
            tracker.request_keyframe_if_due(5_000_000),
            "観測したキーフレームから gop_duration が経過したら要求すること"
        );
    }

    /// エンコーダ経路のカタログが最大 Group 長を宣言すること
    ///
    /// `catalog_video_track` の `max_group_duration_ms` を `None` に固定すると、
    /// カタログに `maxGopDuration` / `maxGroupDuration` が載らず、このテストが落ちる。
    /// 宣言値が `gop_duration` に境界の 1 フレーム分を足した値であることと、
    /// 組み立ての引数がそのまま載ることを確かめる。
    #[test]
    fn catalog_video_track_declares_the_max_group_duration() {
        let track = catalog_video_track(
            "av01.0.08M.08".to_string(),
            640,
            360,
            30,
            1_500,
            2_000,
            StreamMapping::Group,
            true,
        );
        assert_eq!(
            track.max_group_duration_ms,
            Some(catalog_max_duration_ms(30, 2_000)),
            "最大 Group 長を宣言すること"
        );
        assert_eq!(
            track.max_group_duration_ms,
            Some(2_034),
            "30 fps の 2 秒は 1 フレーム (34 ms の切り上げ) を足した 2034 ms になること"
        );
        assert_eq!(track.codec, "av01.0.08M.08", "codec 文字列が載ること");
        assert_eq!(track.width, 640, "幅が載ること");
        assert_eq!(track.height, 360, "高さが載ること");
        assert_eq!(track.fps, Some(30), "fps が載ること");
        assert_eq!(track.bitrate, 1_500, "bitrate が載ること");
        assert_eq!(
            track.stream_mapping,
            StreamMapping::Group,
            "streamMapping が載ること"
        );
    }
}

/// 移行の PUBLISH 失敗時に接続からやり直す判断と待ち時間を固定する
///
/// draft-ietf-moq-transport-23 §9.2 (GOAWAY) の移行は期限 (Timeout) までに完了させる
/// 必要がある。待ち時間は期限で cap し、期限が無ければ再試行しない。
mod migration_retry_tests {
    use super::*;

    /// 指数バックオフで待ち時間が伸び、上限で頭打ちになること
    #[test]
    fn migration_retry_delay_grows_and_is_capped() {
        let remaining = std::time::Duration::from_secs(10);
        assert_eq!(
            migration_retry_delay(0, remaining),
            Some(MIGRATION_RETRY_INITIAL_DELAY),
            "初回は初期待ち時間であること"
        );
        assert_eq!(
            migration_retry_delay(1, remaining),
            Some(MIGRATION_RETRY_INITIAL_DELAY * 2),
            "2 回目は初期待ち時間の 2 倍になること"
        );
        assert_eq!(
            migration_retry_delay(10, remaining),
            Some(MIGRATION_RETRY_MAX_DELAY),
            "上限を超えないこと"
        );
        assert_eq!(
            migration_retry_delay(0, std::time::Duration::from_millis(50)),
            Some(std::time::Duration::from_millis(50)),
            "残り時間が短ければ残り時間で cap すること"
        );
        assert_eq!(
            migration_retry_delay(0, std::time::Duration::ZERO),
            None,
            "残り時間が無ければ再試行しないこと"
        );
    }

    /// プロトコル違反だけは新しい接続でも再試行しないこと
    ///
    /// プロトコル違反とメッセージの encode / decode 失敗は、新しい session でも同じコードで
    /// 再発するため再試行しない。セッション終了や REQUEST_ERROR による拒否は新しい接続で
    /// 解消しうるため再試行する。
    #[test]
    fn migration_publish_failure_retryability() {
        assert!(
            migration_publish_failure_is_retryable(&Error::from(TransportError::ConnectionClosed)),
            "セッション終了は新しい接続で再試行すること"
        );
        assert!(
            migration_publish_failure_is_retryable(&Error::Other(
                "request rejected: code=0x4".to_string()
            )),
            "REQUEST_ERROR による拒否は新しい接続で再試行すること"
        );
        assert!(
            !migration_publish_failure_is_retryable(&Error::from(
                shiguredo_moqt::error::MessageError::ProtocolViolation("invalid catalog")
            )),
            "プロトコル違反は同じコードで再発するため再試行しないこと"
        );
    }
}
// `NEW_GROUP_REQUEST` の判定はテストでのみ直接組み立てる
use shiguredo_moqt::message_parameter::{
    MessageParameter, MessageParameterValue, PARAM_NEW_GROUP_REQUEST,
};
// セッション終了の判定は `Error::Transport` が包む `TransportErrorKind` で行うため、
// `TransportError` はテストでのみ使う
use tokio_moq::error::TransportError;

/// 音声の配信の遅れの内訳が、段ごとの値をすべて出すこと
///
/// 遅れがどの段 (読み出し / 符号化のキュー / 送信のキュー) で溜まっているかを CI の
/// ログから読めるようにするため、どの値も欠かさず出す。
#[test]
fn audio_publish_stats_reports_every_stage() {
    let stats = AudioPublishCatchUpStats {
        policy: shiguredo_moqt::playout::publish_catch_up::AudioPublishCatchUpPolicy::Drop,
        dropped_frames: 3,
        dropped_ms: 60,
        lag_ms: Some(120),
        floor_ms: Some(20),
        max_lag_ms: Some(200),
        pending_ms: 100,
        read_lag_ms: 20,
        limit_ms: 60,
        pending_frames: 5,
        catching_up: true,
        catch_up_starts: 2,
        send_queue_ms: 40,
        send_queue_frames: 2,
        send_lag_ms: Some(30),
        max_send_lag_ms: Some(50),
    };
    let line = format_audio_publish_stats(&stats);
    for expected in [
        "read_lag=20ms",
        "pending=100ms/5",
        "lag=Some(120)ms",
        "limit=60ms",
        "floor=Some(20)ms",
        "dropped=3(60ms)",
        "catching_up=true",
        "starts=2",
        "send_queue=40ms/2",
        "send_lag=Some(30)",
        "max_send_lag=Some(50)",
    ] {
        assert!(
            line.contains(expected),
            "内訳に {expected} が含まれること: {line}"
        );
    }
}

/// 音声 Object の送信の遅れが、読んでから送り終えるまでとして記録されること
///
/// 受信側の到着の遅れを「配信側が足した分」と「経路」に分けるために要る値である。
/// 捕捉の時刻は TIMESTAMP (LOC TIMESTAMP、Unix epoch マイクロ秒) から取り、完了は送出の
/// 直後の壁時計から取る。
#[test]
fn audio_send_records_the_delay_from_capture_to_completion() {
    let mut catch_up = AudioPublishCatchUp::new();
    // 捕捉は 1_700_000_000_000 ms、送出の完了はその 10 ms 後である
    record_audio_send(
        &mut catch_up,
        1_700_000_000_000_000,
        20_000,
        1_700_000_000_000,
        1_700_000_000_010,
    );
    let stats = catch_up.snapshot();
    assert_eq!(
        stats.send_lag_ms,
        Some(10),
        "読んでから送り終えるまでを測ること"
    );
    assert_eq!(stats.max_send_lag_ms, Some(10), "最大も同じ値になること");
    assert_eq!(stats.send_queue_frames, 0, "完了した分は待ちに残らないこと");
    assert_eq!(stats.send_queue_ms, 0, "待ちの長さも残らないこと");
}

/// 送信の遅れが、観測した最大を保つこと
///
/// 到着の裾を分解するときは、直近の値ではなく最大を見る。ばらつきの原因を追うためである。
#[test]
fn audio_send_keeps_the_max_delay() {
    let mut catch_up = AudioPublishCatchUp::new();
    record_audio_send(
        &mut catch_up,
        1_700_000_000_000_000,
        20_000,
        1_700_000_000_000,
        1_700_000_000_010,
    );
    record_audio_send(
        &mut catch_up,
        1_700_000_000_020_000,
        20_000,
        1_700_000_000_020,
        1_700_000_000_060,
    );
    let stats = catch_up.snapshot();
    assert_eq!(stats.send_lag_ms, Some(40), "直近の値を返すこと");
    assert_eq!(stats.max_send_lag_ms, Some(40), "観測した最大を保つこと");
    assert_eq!(stats.send_queue_frames, 0, "完了した分は待ちに残らないこと");
}

/// 送出が終わっていない音は、送信の待ちとして見えること
///
/// datagram では書き込みの戻りを完了とみなすため待ちは残らないが、ストリームでは
/// 書き込みの待ち (backpressure) の間だけ待ちに数える。
#[test]
fn audio_send_shows_the_queue_until_completion() {
    let mut catch_up = AudioPublishCatchUp::new();
    catch_up.record_send_start(AudioPublishCatchUpSendStart {
        now_ms: 1_700_000_000_000,
        timestamp_us: 1_700_000_000_000_000,
        captured_wall_clock_ms: 1_700_000_000_000,
        duration_ms: 20,
    });
    let stats = catch_up.snapshot();
    assert_eq!(stats.send_queue_frames, 1, "完了前は待ちに数えること");
    assert_eq!(stats.send_queue_ms, 20, "完了前は長さも待ちに数えること");
    assert_eq!(stats.send_lag_ms, None, "完了前は遅れを出さないこと");
}

/// Session の reset 指示が open 中の subgroup stream に一致するかを判定できること
///
/// `SubgroupWriter` は I/O ハンドルを必要とするためテストから構築できないが、
/// 判定は `Option<&SubgroupWriter>` の `None` 側で固定できる。
/// 一致する場合の判定は実機確認 (delivery timeout の発火) で確認する。
#[test]
fn reset_targets_open_subgroup_without_open_stream() {
    let stream_id = DataStreamId(7);
    assert!(
        !reset_targets_open_subgroup(None, None, None, stream_id),
        "open 中の stream が無ければ通知しないこと"
    );
}

/// MP4 パススルーでは DYNAMIC_GROUPS を告知しないこと
///
/// パススルーはエンコーダを使わずキーフレームを要求できないため、購読者に
/// `NEW_GROUP_REQUEST` を送れると告知しない (draft-ietf-moq-transport-23 §10.6)。
/// `MAX_CACHE_DURATION` は保持するため、パススルーでも告知する。
#[test]
fn video_publish_properties_skip_dynamic_groups_for_mp4_passthrough() {
    assert!(
        video_publish_properties(true, DEFAULT_CACHE_DURATION_MS)
            .dynamic_groups()
            .is_none(),
        "パススルーでは告知しないこと"
    );
    assert_eq!(
        video_publish_properties(false, DEFAULT_CACHE_DURATION_MS).dynamic_groups(),
        Some(1),
        "エンコードする場合は告知すること"
    );
    for mp4_passthrough in [true, false] {
        assert_eq!(
            video_publish_properties(mp4_passthrough, DEFAULT_CACHE_DURATION_MS)
                .find_varint(PROP_MAX_CACHE_DURATION),
            Some(DEFAULT_CACHE_DURATION_MS),
            "パススルーでも MAX_CACHE_DURATION は告知すること: {mp4_passthrough}"
        );
    }
}

/// 告知する `MAX_CACHE_DURATION` が `--cache-duration` と同じ値であること
///
/// draft-ietf-moq-transport-23 §10.3 (MAX CACHE DURATION): 保持した Object を配れる時間を
/// ミリ秒で示す。告知値と実際の保持が食い違うと、購読者と relay が配れる期間を誤解する。
/// 映像 / 音声の PUBLISH と SUBSCRIBE_OK のどの経路でも同じ値を載せる。
#[test]
fn max_cache_duration_follows_the_cache_duration() {
    for cache_duration_ms in [0, 1, 5_000, 60_000] {
        assert_eq!(
            video_publish_properties(false, cache_duration_ms).find_varint(PROP_MAX_CACHE_DURATION),
            Some(cache_duration_ms),
            "映像の PUBLISH に同じ値を載せること: {cache_duration_ms}"
        );
        assert_eq!(
            cache_duration_properties(cache_duration_ms).find_varint(PROP_MAX_CACHE_DURATION),
            Some(cache_duration_ms),
            "音声の PUBLISH に同じ値を載せること: {cache_duration_ms}"
        );
        assert_eq!(
            subscribe_ok_properties(PublishedTrack::Video, false, cache_duration_ms)
                .find_varint(PROP_MAX_CACHE_DURATION),
            Some(cache_duration_ms),
            "映像の SUBSCRIBE_OK に同じ値を載せること: {cache_duration_ms}"
        );
        assert_eq!(
            subscribe_ok_properties(PublishedTrack::Audio, false, cache_duration_ms)
                .find_varint(PROP_MAX_CACHE_DURATION),
            Some(cache_duration_ms),
            "音声の SUBSCRIBE_OK に同じ値を載せること: {cache_duration_ms}"
        );
        assert_eq!(
            subscribe_ok_properties(PublishedTrack::Catalog, false, cache_duration_ms)
                .find_varint(PROP_MAX_CACHE_DURATION),
            None,
            "カタログの SUBSCRIBE_OK には載せないこと: {cache_duration_ms}"
        );
    }
}

/// FETCH の要求 range が Location Filter と Largest Object から決まること
///
/// draft-ietf-moq-transport-23 §3.2 (Fetch) / §3.3.1 (Location Filters) / §9.19.9
/// (LOCATION FILTER Parameter): 省略時は Start = `{0, 0}` / End = Largest Object である。
/// 要求が Largest Object より先を指しても配れるのは Largest Object までなので、End は
/// Largest Object でクランプする。
#[test]
fn fetch_request_range_follows_the_location_filter_and_the_largest_object() {
    let largest = Location {
        group_id: 10,
        object_id: 5,
    };

    // フィルタ省略 (unfiltered)
    assert_eq!(
        fetch_request_range(None, Some(largest)),
        (
            Location {
                group_id: 0,
                object_id: 0,
            },
            largest
        ),
        "省略時は track の先頭から Largest Object までであること"
    );

    // Absolute Start: End 省略時は Largest Object (Fetch の既定)
    let filter = LocationFilter::AbsoluteStart {
        start: Location {
            group_id: 3,
            object_id: 2,
        },
    };
    assert_eq!(
        fetch_request_range(Some(&filter), Some(largest)),
        (
            Location {
                group_id: 3,
                object_id: 2
            },
            largest
        ),
        "Start だけの指定は Largest Object までであること"
    );

    // Absolute Range: End Object まで
    let filter = LocationFilter::AbsoluteRangeWithEnd {
        start: Location {
            group_id: 3,
            object_id: 2,
        },
        end_group_delta: 1,
        end_object: 4,
    };
    assert_eq!(
        fetch_request_range(Some(&filter), Some(largest)),
        (
            Location {
                group_id: 3,
                object_id: 2
            },
            Location {
                group_id: 4,
                object_id: 4
            }
        ),
        "指定された End までであること"
    );

    // Largest Object より先を指す End はクランプする
    let filter = LocationFilter::AbsoluteRangeWithEnd {
        start: Location {
            group_id: 3,
            object_id: 2,
        },
        end_group_delta: 99,
        end_object: 4,
    };
    assert_eq!(
        fetch_request_range(Some(&filter), Some(largest)),
        (
            Location {
                group_id: 3,
                object_id: 2
            },
            largest
        ),
        "End は Largest Object でクランプすること"
    );

    // Relative Start: Largest Group から遡る
    let filter = LocationFilter::RelativeGroup { start_group: 1 };
    assert_eq!(
        fetch_request_range(Some(&filter), Some(largest)),
        (
            Location {
                group_id: 10,
                object_id: 0
            },
            largest
        ),
        "相対 Start は Largest Object の Group から解決すること"
    );

    // Largest Object が無い track は先頭側に解決する (配れる Object は無い)
    assert_eq!(
        fetch_request_range(None, None),
        (
            Location {
                group_id: 0,
                object_id: 0
            },
            Location {
                group_id: 0,
                object_id: 0
            }
        ),
        "Largest Object が無ければ先頭に解決すること"
    );
    let filter = LocationFilter::AbsoluteStart {
        start: Location {
            group_id: 3,
            object_id: 2,
        },
    };
    assert_eq!(
        fetch_request_range(Some(&filter), None),
        (
            Location {
                group_id: 3,
                object_id: 2
            },
            Location {
                group_id: 3,
                object_id: 2
            }
        ),
        "Largest Object が無ければ End も Start に解決すること"
    );
}

/// SUBSCRIBE_OK の Track Properties が映像トラックだけ DYNAMIC_GROUPS を告知すること
///
/// 購読者は SUBSCRIBE_OK の値で publisher の対応を知る
/// (draft-ietf-moq-transport-23 §3.5.1)。音声とカタログには載せない。
#[test]
fn subscribe_ok_properties_announce_dynamic_groups_for_the_video_track() {
    assert_eq!(
        subscribe_ok_properties(PublishedTrack::Video, false, DEFAULT_CACHE_DURATION_MS)
            .dynamic_groups(),
        Some(1),
        "映像トラックには告知すること"
    );
    assert!(
        subscribe_ok_properties(PublishedTrack::Video, true, DEFAULT_CACHE_DURATION_MS)
            .dynamic_groups()
            .is_none(),
        "MP4 パススルーでは告知しないこと"
    );
    for track in [
        PublishedTrack::Audio,
        PublishedTrack::SapTimeline,
        PublishedTrack::Catalog,
    ] {
        assert!(
            subscribe_ok_properties(track, false, DEFAULT_CACHE_DURATION_MS)
                .dynamic_groups()
                .is_none(),
            "音声 / SAP Type timeline / カタログには DYNAMIC_GROUPS を載せないこと: {track:?}"
        );
    }
    assert_eq!(
        subscribe_ok_properties(PublishedTrack::Catalog, false, DEFAULT_CACHE_DURATION_MS).len(),
        0,
        "カタログには何も載せないこと"
    );
}

/// キーフレームを強制できる要求だけを受け付けること
///
/// 値が 0 か現在の Group より大きいときだけ受け付ける
/// (draft-ietf-moq-transport-23 §9.19.19)。音声やカタログのトラック宛ての要求、および
/// キーフレームを強制できない経路 (MP4 パススルー) の要求では映像のキーフレームを
/// 強制しない。
#[test]
fn accepted_new_group_request_checks_the_track_and_the_value() {
    let parameters = |next_group_id: u64| {
        let mut parameters = MessageParameters::new();
        parameters.push(MessageParameter {
            param_type: PARAM_NEW_GROUP_REQUEST,
            value: MessageParameterValue::VarInt(next_group_id),
        });
        parameters
    };
    let current = Some(100);

    assert_eq!(
        accepted_new_group_request(true, &parameters(0), current),
        Some(0),
        "値 0 は受け付けること"
    );
    assert_eq!(
        accepted_new_group_request(true, &parameters(101), current),
        Some(101),
        "現在の Group より大きい値は受け付けること"
    );
    assert_eq!(
        accepted_new_group_request(true, &parameters(100), current),
        None,
        "現在の Group と同じ値は受け付けないこと"
    );
    assert_eq!(
        accepted_new_group_request(true, &parameters(99), current),
        None,
        "過去の Group への要求は受け付けないこと"
    );
    assert_eq!(
        accepted_new_group_request(false, &parameters(0), current),
        None,
        "キーフレームを強制できない要求は受け付けないこと"
    );
    assert_eq!(
        accepted_new_group_request(true, &MessageParameters::new(), current),
        None,
        "要求が無い場合は受け付けないこと"
    );
}

/// 映像トラックの PUBLISH に DYNAMIC_GROUPS=1 を載せること
///
/// 購読者は DYNAMIC_GROUPS=1 を知らないと REQUEST_UPDATE で NEW_GROUP_REQUEST を
/// 送れない (draft-ietf-moq-transport-23 §9.19.19)。音声とカタログのトラックには
/// 載せないため、空の Track Properties では告知されないことも確かめる。
#[test]
fn video_track_properties_announce_dynamic_groups() {
    let properties = video_track_properties(DEFAULT_CACHE_DURATION_MS);
    assert_eq!(
        properties.dynamic_groups(),
        Some(1),
        "映像トラックの PUBLISH に DYNAMIC_GROUPS=1 を載せること"
    );
    assert_eq!(
        properties.len(),
        2,
        "映像トラックは DYNAMIC_GROUPS と MAX_CACHE_DURATION を載せること"
    );
    assert!(
        TrackProperties::new().dynamic_groups().is_none(),
        "空の Track Properties では告知しないこと"
    );
}

/// 出力フレームの Timestamp がタイムスケール単位からマイクロ秒へ換算されること
///
/// live capture はマイクロ秒をそのまま載せるため換算しない。MP4 の経路では
/// 入力トラックのタイムスケール単位であり、時間ベースの判定にはマイクロ秒が要る。
#[test]
fn frame_timestamp_is_converted_to_microseconds() {
    assert_eq!(
        frame_timestamp_us(1_700_000_000_000_000, None),
        1_700_000_000_000_000,
        "live capture はマイクロ秒をそのまま使うこと"
    );
    assert_eq!(
        frame_timestamp_us(9_000, Some(90_000)),
        100_000,
        "90000 タイムスケールの 9000 が 100000 マイクロ秒になること"
    );
}

/// keyframe の映像 LOC プロパティ: Video Frame Marking / Timestamp / Timescale / Video Config が付与され encode できること
///
/// MP4 の経路では入力ファイルのメディア時刻を入力トラックの timescale で送るため、
/// Timescale を載せる。
#[test]
fn build_video_loc_properties_keyframe() {
    let frame = EncodedFrame {
        data: vec![0xAA, 0xBB].into(),
        is_keyframe: true,
        timestamp: 3000,
        video_config: Some(vec![0x01, 0x02]),
    };
    let props = build_video_loc_properties(&frame, Some(90_000));
    // RFC 9626 §3.2: キーフレーム → S=1, E=1, I=1 → 0xE0
    assert_eq!(
        props.video_frame_marking(),
        Some([0xE0u8].as_slice()),
        "keyframe の Video Frame Marking は [0xE0] であること"
    );
    assert_eq!(props.timestamp(), Some(3000), "Timestamp が付与されること");
    assert_eq!(
        props.timescale(),
        Some(90_000),
        "MP4 の経路では keyframe に Timescale が付与されること"
    );
    assert_eq!(
        props.video_config(),
        Some([0x01u8, 0x02].as_slice()),
        "keyframe では Video Config が付与されること"
    );
    props.encode().expect("LOC プロパティは encode できること");
}

/// live capture の映像 LOC プロパティ: keyframe でも Timescale が付与されないこと
///
/// LOC は Timescale が無ければ Timestamp を Unix epoch マイクロ秒として扱う
/// (draft-ietf-moq-loc-05 §2.3.1.1)。delta frame を単体で見ても同じ解釈になる。
#[test]
fn build_video_loc_properties_live_capture_has_no_timescale() {
    let frame = EncodedFrame {
        data: vec![0xAA, 0xBB].into(),
        is_keyframe: true,
        timestamp: 1_700_000_000_000_000,
        video_config: Some(vec![0x01, 0x02]),
    };
    let props = build_video_loc_properties(&frame, None);
    assert_eq!(
        props.timestamp(),
        Some(1_700_000_000_000_000),
        "Timestamp が付与されること"
    );
    assert_eq!(
        props.timescale(),
        None,
        "live capture では keyframe でも Timescale を付与しないこと"
    );
    props.encode().expect("LOC プロパティは encode できること");
}

/// 非 keyframe の映像 LOC プロパティ: Video Frame Marking / Timestamp / Timescale が付与され、
/// Video Config は付与されずに encode できること
///
/// MP4 の経路では非 keyframe にも Timescale を付ける。付けないと購読側が Timestamp を
/// Unix epoch マイクロ秒として解釈する (draft-ietf-moq-loc-05 §2.3.1.1)。
#[test]
fn build_video_loc_properties_non_keyframe() {
    let frame = EncodedFrame {
        data: vec![0xCC].into(),
        is_keyframe: false,
        timestamp: 3033,
        video_config: None,
    };
    let props = build_video_loc_properties(&frame, Some(90_000));
    // RFC 9626 §3.2: 非 keyframe → S=1, E=1, I=0 → 0xC0
    assert_eq!(
        props.video_frame_marking(),
        Some([0xC0u8].as_slice()),
        "非 keyframe の Video Frame Marking は [0xC0] であること"
    );
    assert_eq!(props.timestamp(), Some(3033), "Timestamp が付与されること");
    assert_eq!(
        props.timescale(),
        Some(90_000),
        "MP4 の経路では非 keyframe にも Timescale が付与されること"
    );
    assert_eq!(
        props.video_config(),
        None,
        "非 keyframe では Video Config は付与されないこと"
    );
    props.encode().expect("LOC プロパティは encode できること");
}

/// Audio Config 付きの音声 LOC プロパティ: Timestamp / Timescale / Audio Config が付与され encode できること
///
/// MP4 の経路では入力ファイルのメディア時刻を入力トラックの timescale で送る。
#[test]
fn build_audio_loc_properties_with_audio_config() {
    let opus_head = shiguredo_moqt::loc::audio_config::OpusHead::new(48_000, 1).encode();
    let props = build_audio_loc_properties(960, Some(48_000), Some(&opus_head));
    assert_eq!(props.timestamp(), Some(960), "Timestamp が付与されること");
    assert_eq!(
        props.timescale(),
        Some(48_000),
        "MP4 の経路では Timescale が付与されること"
    );
    // Audio Config が OpusHead バイト列であること
    assert_eq!(
        props.audio_config(),
        Some(opus_head.as_slice()),
        "Audio Config に OpusHead が付与されること"
    );
    props.encode().expect("LOC プロパティは encode できること");
}

/// Audio Config なしの音声 LOC プロパティ: Timestamp / Timescale のみが付与され encode できること
#[test]
fn build_audio_loc_properties_without_audio_config() {
    let props = build_audio_loc_properties(1920, Some(48_000), None);
    assert_eq!(props.timestamp(), Some(1920), "Timestamp が付与されること");
    assert_eq!(
        props.timescale(),
        Some(48_000),
        "Timescale が付与されること"
    );
    assert_eq!(
        props.audio_config(),
        None,
        "Audio Config は付与されないこと"
    );
    props.encode().expect("LOC プロパティは encode できること");
}

/// live capture の音声 LOC プロパティ: Timestamp のみで Timescale が付与されないこと
///
/// LOC は Timescale が無ければ Timestamp を Unix epoch マイクロ秒として扱う
/// (draft-ietf-moq-loc-05 §2.3.1.1)。
#[test]
fn build_audio_loc_properties_live_capture_has_no_timescale() {
    let props = build_audio_loc_properties(1_700_000_000_000_000, None, None);
    assert_eq!(
        props.timestamp(),
        Some(1_700_000_000_000_000),
        "Timestamp が付与されること"
    );
    assert_eq!(
        props.timescale(),
        None,
        "live capture では Timescale を付与しないこと"
    );
    props.encode().expect("LOC プロパティは encode できること");
}

/// 残差の要約が、トラックごとの最小値と中央値を返すこと
#[test]
fn capture_clock_residuals_summarize_both_tracks() {
    let mut residuals = CaptureClockResiduals::new();
    // 要約を出す間隔の中では返さない
    assert!(
        residuals
            .record(CaptureTrack::Video, 30_000, 1_000_000)
            .is_none()
    );
    assert!(
        residuals
            .record(CaptureTrack::Audio, 10_000, 2_000_000)
            .is_none()
    );
    assert!(
        residuals
            .record(CaptureTrack::Video, 20_000, 3_000_000)
            .is_none()
    );
    assert!(
        residuals
            .record(CaptureTrack::Video, 40_000, 4_000_000)
            .is_none()
    );
    // 5 秒ぶん経過すると、映像は 4 件の中央値、音声は 1 件の値になる
    let [video, audio] = residuals
        .record(CaptureTrack::Video, 50_000, 6_000_000)
        .expect("間隔が空けば要約を返すこと");
    assert_eq!(video.min_us, 20_000, "映像の最小値");
    assert_eq!(video.median_us, 40_000, "映像の中央値");
    assert_eq!(video.samples, 4, "映像の件数");
    assert_eq!(audio.min_us, 10_000, "音声の最小値");
    assert_eq!(audio.median_us, 10_000, "音声の中央値");
    assert_eq!(audio.samples, 1, "音声の件数");
}

/// 片方のトラックしか観測していなければ要約を出さないこと
#[test]
fn capture_clock_residuals_need_both_tracks() {
    let mut residuals = CaptureClockResiduals::new();
    assert!(
        residuals
            .record(CaptureTrack::Video, 30_000, 10_000_000)
            .is_none(),
        "音声が無ければ要約を出さないこと"
    );
    assert!(
        residuals
            .record(CaptureTrack::Audio, 10_000, 16_000_000)
            .is_some(),
        "両方そろえば要約を出すこと"
    );
}

/// 音声の補正の統計をミリ秒へ換算してログに出せること
#[test]
fn format_audio_offset_stats_converts_to_millis() {
    let stats = AudioTimestampOffsetStats {
        current_us: 310_000,
        min_us: 305_000,
        max_us: 810_000,
        slope_10s_us_per_second: Some(50_000),
        slope_60s_us_per_second: None,
        applied_us: Some(805_000),
        samples: 42,
    };
    let text = format_audio_offset_stats(Some(stats));
    assert!(
        text.contains("current=310.0ms"),
        "現在値がミリ秒で出ること: {text}"
    );
    assert!(
        text.contains("min=305.0ms"),
        "最小値がミリ秒で出ること: {text}"
    );
    assert!(
        text.contains("max=810.0ms"),
        "最大値がミリ秒で出ること: {text}"
    );
    assert!(
        text.contains("applied=805.0ms"),
        "適用中の補正がミリ秒で出ること: {text}"
    );
    assert!(
        text.contains("slope_10s=50.0"),
        "傾きがミリ秒 / 秒で出ること: {text}"
    );
    assert!(
        text.contains("slope_60s=none"),
        "傾きが求まらなければ none と出ること: {text}"
    );
    assert!(text.contains("samples=42"), "サンプル数が出ること: {text}");
}

/// 音声の補正の統計が無いときは none と出すこと
#[test]
fn format_audio_offset_stats_without_observation() {
    assert_eq!(
        format_audio_offset_stats(None),
        "none",
        "観測が無ければ none と出すこと"
    );
}

/// capture のメディア時刻を epoch マイクロ秒へ換算できること
///
/// fake capture のメディア時刻は 0 起点であり、読んだ壁時計を基準にした対応で写る。
#[test]
fn map_capture_timestamp_converts_zero_based_media_time() {
    let mut mapper = WallClockMapper::new();
    let wall_clock_us = 1_700_000_000_000_000;
    let mut residuals = CaptureClockResiduals::new();
    let timestamp_us = map_capture_timestamp_us(&mut mapper, &mut residuals, 0, wall_clock_us)
        .expect("換算できること");
    assert_eq!(
        timestamp_us, wall_clock_us as u64,
        "0 起点のメディア時刻が読んだ壁時計へ写ること"
    );

    // 同じ間隔で進む次のフレームも壁時計に追随すること
    let timestamp_us =
        map_capture_timestamp_us(&mut mapper, &mut residuals, 33_333, wall_clock_us + 33_333)
            .expect("換算できること");
    assert_eq!(
        timestamp_us,
        (wall_clock_us + 33_333) as u64,
        "次のフレームも読んだ壁時計へ写ること"
    );
}

/// 起源の違う音声と映像の Timestamp が同じ epoch マイクロ秒軸に載ること
///
/// capture のメディア時刻の起源は経路ごとに違う (mach 絶対時刻 / monotonic / 0 起点)。
/// トラックごとに別の時計を持ち、それぞれフレームを読んだ壁時計へ写すため、
/// 起源が違っても同じ epoch マイクロ秒軸に載る。
#[test]
fn video_and_audio_timestamps_share_the_epoch_axis() {
    let base_us: i64 = 1_700_000_000_000_000;
    let mut video_clock = WallClockMapper::new();
    let mut audio_clock = AudioTimestampClock::new();
    let mut residuals = CaptureClockResiduals::new();

    // 映像は 0 起点のメディア時刻、音声は起動から 5 秒進んだ monotonic なメディア時刻
    let mut video_timestamps = Vec::new();
    let mut audio_timestamps = Vec::new();
    for index in 0..30i64 {
        let video_media_us = index * 33_333;
        video_timestamps.push(
            map_capture_timestamp_us(
                &mut video_clock,
                &mut residuals,
                video_media_us,
                base_us + video_media_us,
            )
            .expect("換算できること"),
        );
        let audio_media_us = 5_000_000 + index * 20_000;
        audio_timestamps.push(
            map_audio_capture_timestamp_us(
                &mut audio_clock,
                &mut residuals,
                audio_media_us,
                base_us + index * 20_000,
            )
            .expect("換算できること"),
        );
    }

    assert!(
        video_timestamps.windows(2).all(|pair| pair[0] < pair[1]),
        "映像の Timestamp が単調に増加すること"
    );
    assert!(
        audio_timestamps.windows(2).all(|pair| pair[0] < pair[1]),
        "音声の Timestamp が単調に増加すること"
    );
    // 同じ時点のフレームが同じ epoch マイクロ秒になること
    assert_eq!(
        (video_timestamps[0], audio_timestamps[0]),
        (base_us as u64, base_us as u64),
        "起源の違う 2 トラックが同じ時点から始まること"
    );
    for (index, timestamp_us) in video_timestamps.iter().enumerate() {
        assert_eq!(
            *timestamp_us,
            (base_us + index as i64 * 33_333) as u64,
            "映像の Timestamp が読んだ壁時計に一致すること: index={index}"
        );
    }
    for (index, timestamp_us) in audio_timestamps.iter().enumerate() {
        assert_eq!(
            *timestamp_us,
            (base_us + index as i64 * 20_000) as u64,
            "音声の Timestamp が読んだ壁時計に一致すること: index={index}"
        );
    }
}

/// 読み取りの遅れが小さいフレームに合わせて対応が収束すること
///
/// 1 フレーム目を大きく遅れて読んでも、遅れの小さいフレームが届くにつれて換算した
/// Timestamp が読んだ壁時計へ一致していく。収束の途中でも前のフレームより戻らない。
#[test]
fn map_capture_timestamp_converges_to_wall_clock() {
    let mut mapper = WallClockMapper::new();
    let base = 1_700_000_000_000_000;
    let frame_interval_us: u64 = 33_333;
    // 1 フレーム目は 100 ms 遅れて読んだものとする
    let mut residuals = CaptureClockResiduals::new();
    let mut previous = map_capture_timestamp_us(&mut mapper, &mut residuals, 0, base + 100_000)
        .expect("換算できること");
    assert_eq!(
        previous,
        (base + 100_000) as u64,
        "最初は記録した対応をそのまま使うこと"
    );

    // 以降は 10 ms 遅れで読み続ける (対応の目標が 10 ms 遅れへ小さくなる)
    for index in 1..=10u64 {
        let media_us = i64::try_from(index * frame_interval_us).expect("範囲内であること");
        let wall_clock_us = base + 10_000 + media_us;
        let timestamp_us =
            map_capture_timestamp_us(&mut mapper, &mut residuals, media_us, wall_clock_us)
                .expect("換算できること");
        assert!(
            timestamp_us > previous,
            "収束の途中でも換算した時刻が戻らないこと: index={index}"
        );
        previous = timestamp_us;
        if index == 10 {
            assert_eq!(
                timestamp_us, wall_clock_us as u64,
                "対応が収束して読んだ壁時計と一致すること"
            );
        }
    }
    assert_eq!(
        mapper.offset_us(),
        Some(base + 10_000),
        "対応が遅れの最も小さいフレームへ収束すること"
    );
}

/// 桁あふれせず、Unix epoch より前を返さないこと
#[test]
fn map_audio_capture_timestamp_is_never_negative() {
    let mut clock = AudioTimestampClock::new();
    let mut residuals = CaptureClockResiduals::new();
    let timestamp_us = map_audio_capture_timestamp_us(&mut clock, &mut residuals, -10_000, -5_000)
        .expect("換算できること");
    assert_eq!(timestamp_us, 0, "Unix epoch より前は 0 にすること");
}

/// サンプル数をマイクロ秒へ換算できること
#[test]
fn samples_to_micros_converts_sample_counts() {
    assert_eq!(samples_to_micros(960, 48_000), 20_000, "20 ms になること");
    assert_eq!(samples_to_micros(0, 48_000), 0, "0 サンプルは 0 であること");
    assert_eq!(
        samples_to_micros(1, 48_000),
        20,
        "端数は切り捨てること (48 kHz の 1 サンプルは 20.8 us)"
    );
}

/// timescale 単位のメディア時刻をマイクロ秒へ換算できること
#[test]
fn media_time_to_micros_converts_media_time() {
    assert_eq!(
        media_time_to_micros(90_000, 90_000),
        1_000_000,
        "1 秒になること"
    );
    assert_eq!(media_time_to_micros(0, 48_000), 0, "0 は 0 であること");
    assert_eq!(
        media_time_to_micros(u64::MAX, 1),
        u64::MAX,
        "桁あふれは飽和させること"
    );
}

/// SAP Type timeline の時刻換算がミリ秒 floor になり、範囲外を拒否すること
#[test]
fn sap_timeline_time_ms_converts_and_checks_range() {
    assert_eq!(
        sap_timeline_time_ms(90_000, 90_000).expect("1 秒を換算できること"),
        1_000,
        "1 秒が 1000 ms になること"
    );
    assert_eq!(
        sap_timeline_time_ms(3_000, 90_000).expect("端数を切り捨てできること"),
        33,
        "3000 / 90000 秒が 33 ms に floor されること"
    );
    assert_eq!(
        sap_timeline_time_ms(6_000, 90_000).expect("端数を切り捨てできること"),
        66,
        "6000 / 90000 秒が 66 ms に floor されること"
    );
    assert!(
        sap_timeline_time_ms(0, 0).is_err(),
        "timescale 0 を拒否すること"
    );
    assert!(
        sap_timeline_time_ms(u64::MAX, 1).is_err(),
        "i64::MAX を超える時刻を拒否すること"
    );
}

/// Group をまたいだ independent timeline にアクセス可能な全 record が含まれること
///
/// draft-ietf-moq-cmsf-02 §3.8.3: "The independent timeline SHOULD contain the records for
/// all Objects of the media track that are accessible at that point." Group 先頭 Object では
/// 過去 Group の record も含め、Object ID 1 以降の incremental update は 1 件だけを返す。
#[test]
fn sap_timeline_records_independent_contains_accessible_records_across_groups() {
    let record = |group_id: u64, object_id: u64, time_ms: i64| CmsfSapTypeRecord {
        group_id,
        object_id,
        sap_type: if object_id == 0 { 1 } else { 0 },
        time_ms,
    };
    let mut records = SapTimelineRecords::new();

    // Group 0: Object ID 0 の independent はまだ 1 件、以降の incremental は 1 件
    assert_eq!(
        records.push(record(0, 0, 0), None, 5_000),
        vec![record(0, 0, 0)],
        "最初の Group の independent timeline は現在の record 1 件であること"
    );
    assert_eq!(
        records.push(record(0, 1, 33), None, 5_000),
        vec![record(0, 1, 33)],
        "incremental update はその Object の record 1 件であること"
    );
    assert_eq!(
        records.push(record(0, 2, 66), None, 5_000),
        vec![record(0, 2, 66)],
        "2 番目以降の incremental update も 1 件であること"
    );

    // Group 1: Object ID 0 の independent に Group 0 の record も含まれる
    assert_eq!(
        records.push(record(1, 0, 100), None, 5_000),
        vec![
            record(0, 0, 0),
            record(0, 1, 33),
            record(0, 2, 66),
            record(1, 0, 100),
        ],
        "Group をまたいだ independent timeline は過去 Group の record を含むこと"
    );
    assert_eq!(
        records.push(record(1, 1, 133), None, 5_000),
        vec![record(1, 1, 133)],
        "Group 1 の incremental update も 1 件であること"
    );
}

/// アクセス可能な窓の外の record を含めないこと
///
/// draft-ietf-moq-cmsf-02 §3.8.3: "If the media track carries an accessibleWindowTime field
/// (MSF Section 5.2.45), the publisher SHOULD NOT include records for Objects outside that
/// window"。accessibleWindowTime が無い場合は media_cache の保持窓を上限にする。
#[test]
fn sap_timeline_records_prune_records_outside_the_accessible_window() {
    let record = |group_id: u64, time_ms: i64| CmsfSapTypeRecord {
        group_id,
        object_id: 0,
        sap_type: 1,
        time_ms,
    };
    let mut records = SapTimelineRecords::new();
    for group_id in 0..4 {
        let _ = records.push(
            record(
                group_id,
                i64::try_from(group_id).expect("Group ID が i64 に収まること") * 100,
            ),
            None,
            10_000,
        );
    }
    // accessibleWindowTime 150 ms: 最新 (group 4, 400 ms) から 150 ms より古い record を捨てる
    assert_eq!(
        records.push(record(4, 400), Some(150), 10_000),
        vec![record(3, 300), record(4, 400)],
        "accessibleWindowTime の窓の外の record を含めないこと"
    );

    // accessibleWindowTime が無い場合は media_cache の保持窓 (cache_duration_ms) で刈る
    let mut cache_only = SapTimelineRecords::new();
    for group_id in 0..4 {
        let _ = cache_only.push(
            record(
                group_id,
                i64::try_from(group_id).expect("Group ID が i64 に収まること") * 100,
            ),
            None,
            10_000,
        );
    }
    assert_eq!(
        cache_only.push(record(4, 400), None, 150),
        vec![record(3, 300), record(4, 400)],
        "accessibleWindowTime が無いときは media_cache の保持窓で刈ること"
    );

    // 両方あるときは小さい方の窓を使う
    let mut both = SapTimelineRecords::new();
    for group_id in 0..4 {
        let _ = both.push(
            record(
                group_id,
                i64::try_from(group_id).expect("Group ID が i64 に収まること") * 100,
            ),
            Some(50),
            1_000,
        );
    }
    assert_eq!(
        both.push(record(4, 400), Some(50), 1_000),
        vec![record(4, 400)],
        "accessibleWindowTime と media_cache の保持窓の小さい方で刈ること"
    );
}

/// 1 つの capture フレームから複数の Object を切り出すと Timestamp が進むこと
///
/// バッファ先頭の時刻から切り出し済みサンプル数ぶん進めるため、同じ capture
/// フレーム由来の複数 Object が同じ Timestamp にならない。
#[test]
fn audio_timeline_advances_timestamps_within_a_capture_frame() {
    let mut timeline = AudioCaptureTimeline::new();
    let head_epoch_us = 1_700_000_000_000_000;
    timeline.observe_frame(head_epoch_us, 0, 48_000);

    let timestamps: Vec<u64> = (0..3)
        .map(|_| timeline.next_chunk_timestamp_us(960, 48_000))
        .collect();
    assert_eq!(
        timestamps,
        vec![
            head_epoch_us,
            head_epoch_us + 20_000,
            head_epoch_us + 40_000
        ],
        "20 ms ずつ進むこと"
    );
    assert!(
        timestamps.windows(2).all(|pair| pair[0] < pair[1]),
        "Timestamp が単調に増加すること"
    );
}

/// 再エンコードで 1 つの入力から複数の Object を切り出すと Timestamp が進むこと
///
/// 0339 の分割で、次のチャンクの時刻を呼び出し側が捨てていたため、同じ入力から
/// 切り出した Object がすべて入力の時刻になっていた。時刻は入力の timescale で
/// 1 チャンク分ずつ進む。
#[test]
fn reencode_timeline_advances_timestamps_within_an_input() {
    // 入力音声トラックの timescale が 48 kHz の場合、20 ms は 960 進む
    let mut timeline = ReencodeChunkTimeline::new(96_000, 48_000);
    let timestamps: Vec<u64> = (0..3)
        .map(|_| timeline.next_chunk_timestamp(960, 48_000))
        .collect();
    assert_eq!(
        timestamps,
        vec![96_000, 96_960, 97_920],
        "入力の timescale で 20 ms (960) ずつ進むこと"
    );
}

/// 入力の timescale がエンコーダのサンプルレートと異なっても、入力の単位で進むこと
///
/// Timestamp は入力の timescale のまま送るため、進む量も入力の単位で求める。
#[test]
fn reencode_timeline_advances_in_the_input_timescale() {
    // 入力の timescale が 44.1 kHz の場合、20 ms は 882 進む
    let mut timeline = ReencodeChunkTimeline::new(0, 44_100);
    assert_eq!(
        timeline.next_chunk_timestamp(960, 48_000),
        0,
        "最初のチャンクは入力の時刻であること"
    );
    assert_eq!(
        timeline.next_chunk_timestamp(960, 48_000),
        882,
        "2 つ目のチャンクは入力の timescale で 20 ms (882) 進むこと"
    );
}

/// バッファに残ったサンプルの先頭時刻を capture フレームの時刻から逆算すること
#[test]
fn audio_timeline_derives_head_from_buffered_samples() {
    let mut timeline = AudioCaptureTimeline::new();
    // 前のフレームのサンプルが 480 (10 ms) 残っている状態で次のフレームが届く
    let frame_epoch_us = 1_700_000_000_020_000;
    timeline.observe_frame(frame_epoch_us, 480, 48_000);
    assert_eq!(
        timeline.next_chunk_timestamp_us(960, 48_000),
        frame_epoch_us - 10_000,
        "バッファ先頭はフレームの時刻から残りサンプル数ぶん前になること"
    );
    assert_eq!(
        timeline.next_chunk_timestamp_us(960, 48_000),
        frame_epoch_us + 10_000,
        "切り出したぶんだけ次のチャンクが進むこと"
    );
}

/// capture フレームを取りこぼしてもバッファ先頭の時刻が壁時計に追随すること
///
/// 蓄積サンプル数だけで進めると取りこぼしたぶんがずれ続けるため、フレームを
/// 受け取るたびに基準を取り直す。
#[test]
fn audio_timeline_follows_wall_clock_across_dropped_frames() {
    let mut timeline = AudioCaptureTimeline::new();
    let first_epoch_us = 1_700_000_000_000_000;
    timeline.observe_frame(first_epoch_us, 0, 48_000);
    assert_eq!(
        timeline.next_chunk_timestamp_us(960, 48_000),
        first_epoch_us,
        "最初のフレームはその時刻で切り出すこと"
    );

    // 200 ms ぶんのフレームを取りこぼして次のフレームが届く
    let second_epoch_us = first_epoch_us + 200_000;
    timeline.observe_frame(second_epoch_us, 0, 48_000);
    assert_eq!(
        timeline.next_chunk_timestamp_us(960, 48_000),
        second_epoch_us,
        "取りこぼしたぶんを蓄積せず、届いたフレームの時刻で切り出すこと"
    );
}

/// カタログ送出のエラーを 3 分類へ写すこと
///
/// draft-ietf-moq-transport-23 §6.4.2.3 (Request Cancellation and Rejection): peer の
/// STOP_SENDING は該当ストリームだけの終端であり、セッションは継続する。
#[test]
fn classify_catalog_send_error_maps_each_kind() {
    assert_eq!(
        classify_catalog_send_error(None),
        CatalogSendErrorKind::None,
        "エラーが無ければ None を返すこと"
    );
    assert_eq!(
        classify_catalog_send_error(Some(&Error::from(TransportError::ConnectionClosed))),
        CatalogSendErrorKind::SessionEnded,
        "接続クローズはセッション終了として扱うこと"
    );
    assert_eq!(
        classify_catalog_send_error(Some(&Error::from(TransportError::StreamReset {
            error_code: 0,
        }))),
        CatalogSendErrorKind::PeerStreamReset,
        "STOP_SENDING は peer のストリーム終端として扱うこと"
    );
    assert_eq!(
        classify_catalog_send_error(Some(&Error::Other("encode failed".to_string()))),
        CatalogSendErrorKind::MessageError,
        "それ以外は MOQT メッセージのエラーとして扱うこと"
    );
}

/// 後始末の `finish` の失敗を info にする条件 (真理値表)
///
/// 期待される失敗はセッション終了・ transport によるセッション終了・ peer の cancel であり、
/// それ以外は warn にする。FIN / RESET 送信済みのストリームが返す
/// `TransportError::StreamClosed` は `Error::Transport(TransportErrorKind::WebTransport(..))`
/// に写るが、セッション終了にも peer の cancel にも該当しないため warn のままになる。
///
/// 呼び出し側 (`run` の後始末) は実 relay が必要なため本テストでは観測できず、レビューで
/// 確認する (`session_ended` を渡していること、真 = `info!` の写像)。
#[test]
fn cleanup_finish_is_expected_matches_the_truth_table() {
    let stream_reset = Error::from(TransportError::StreamReset { error_code: 0x1 });
    let connection_closed = Error::from(TransportError::ConnectionClosed);
    let stream_closed = Error::from(TransportError::StreamClosed);
    let other = Error::Other("encode failed".to_string());

    // セッション終了を観測していれば、どの失敗も期待される
    for error in [&stream_reset, &connection_closed, &stream_closed, &other] {
        assert!(
            cleanup_finish_is_expected(true, error),
            "セッション終了後の失敗は期待されること: {error}"
        );
    }

    // セッション終了を観測していなくても、接続クローズと peer の cancel は期待される
    assert!(
        cleanup_finish_is_expected(false, &connection_closed),
        "接続クローズは期待されること"
    );
    assert!(
        cleanup_finish_is_expected(false, &stream_reset),
        "peer の cancel は期待されること"
    );

    // それ以外は warn のままにする
    assert!(
        !cleanup_finish_is_expected(false, &stream_closed),
        "FIN / RESET 送信済みのストリームへの送信は期待される失敗に数えないこと: {stream_closed}"
    );
    assert!(
        !cleanup_finish_is_expected(false, &other),
        "その他の失敗は期待される失敗に数えないこと: {other}"
    );
}

/// テスト用のエンコード済みフレームを構築する
fn test_encoded_frame(timestamp: u64) -> EncodedFrame {
    EncodedFrame {
        data: vec![0x01].into(),
        is_keyframe: false,
        timestamp,
        video_config: None,
    }
}

/// 再エンコードの入力 PTS が出力フレームへ引き継がれること
///
/// 0 フレームを返した入力の PTS は次に出力されたフレームへ割り当てる。
#[test]
fn assign_input_timestamps_follows_input_pts() {
    let mut pending = VecDeque::new();
    assign_input_timestamps(&mut pending, Some(1_000), Some(48_000), &mut []);
    assert_eq!(pending.len(), 1, "0 フレームでも PTS が残ること");

    let mut frames = vec![test_encoded_frame(10), test_encoded_frame(20)];
    assign_input_timestamps(&mut pending, Some(2_000), Some(48_000), &mut frames);
    assert_eq!(frames[0].timestamp, 1_000, "引き継いだ PTS が使われること");
    assert_eq!(frames[1].timestamp, 2_000, "入力の PTS が使われること");
    assert!(pending.is_empty(), "割り当て後は空になること");

    // 入力タイムスタンプが無く、送る単位も encoder のものであれば、採番を保持する
    let mut frames = vec![test_encoded_frame(30)];
    assign_input_timestamps(&mut pending, None, None, &mut frames);
    assert_eq!(frames[0].timestamp, 30, "エンコーダの採番が残ること");
}

// 入力より出力が多いときは、余ったフレームを encoder のマイクロ秒から入力の単位へ戻す
#[test]
fn assign_input_timestamps_converts_extra_frames_to_the_input_timescale() {
    let mut pending = VecDeque::new();
    // 入力 1 つに対して 2 フレームが出た。encoder は先頭にマイクロ秒 (2_000)、
    // 次に 1 フレーム間隔ぶん (35_000 = 29_000 + 6_000) を付ける
    let mut frames = vec![test_encoded_frame(2_000), test_encoded_frame(35_000)];
    assign_input_timestamps(&mut pending, Some(200), Some(1_000_000), &mut frames);
    assert_eq!(frames[0].timestamp, 200, "入力の PTS が使われること");
    assert_eq!(
        frames[1].timestamp, 35_000,
        "timescale が 1_000_000 ならマイクロ秒と同じ値になること"
    );

    // 48 kHz なら 35_000 マイクロ秒は 1_680 サンプル
    let mut pending = VecDeque::new();
    let mut frames = vec![test_encoded_frame(2_000), test_encoded_frame(35_000)];
    assign_input_timestamps(&mut pending, Some(200), Some(48_000), &mut frames);
    assert_eq!(frames[0].timestamp, 200, "入力の PTS が使われること");
    assert_eq!(
        frames[1].timestamp, 1_680,
        "余ったフレームを入力の単位へ戻すこと"
    );
}

// live capture とエンコード済みサンプルの経路では単位を変えない
#[test]
fn assign_input_timestamps_keeps_the_unit_without_a_timescale() {
    let mut pending = VecDeque::new();
    let mut frames = vec![test_encoded_frame(1_700_000_000_000_000)];
    assign_input_timestamps(&mut pending, None, None, &mut frames);
    assert_eq!(
        frames[0].timestamp, 1_700_000_000_000_000,
        "epoch マイクロ秒のまま送ること"
    );
}

mod peer_integration_tests;

// マイクロ秒から入力の単位へ戻す換算
#[test]
fn media_time_from_micros_converts_and_saturates() {
    assert_eq!(
        media_time_from_micros(1_000_000, 48_000),
        48_000,
        "1 秒は timescale ぶんの値になること"
    );
    assert_eq!(
        media_time_from_micros(20_000, 48_000),
        960,
        "20 ms は 960 サンプルになること"
    );
    assert_eq!(
        media_time_from_micros(u64::MAX, u64::MAX),
        u64::MAX,
        "u64 に収まらない値は飽和すること"
    );
}
