//! cmaf_packaging の単体テスト

use super::*;

use moq_codec::emsg::{EventMessage, EventMessagePresentationTime};
use moq_codec::prft::{is_live_capture_flags, ntp_timestamp_to_unix_us};
use shiguredo_mp4::demux::Fmp4SegmentDemuxer;

/// shiguredo_mp4 のテストデータの AV1 config OBUs (Sequence Header OBU)
const AV1_CONFIG_OBUS: &[u8] = &[
    0x0A, 0x0B, 0x00, 0x00, 0x00, 0x24, 0xC4, 0xFF, 0xDF, 0x3F, 0xFE, 0x60, 0x10,
];

/// shiguredo_mp4 のテストデータの H.264 SPS
const H264_SPS: &[u8] = &[
    0x67, 0x64, 0x00, 0x1E, 0xAC, 0xD9, 0x40, 0xA0, 0x3D, 0xB0, 0x11, 0x00, 0x00, 0x03, 0x00, 0x01,
    0x00, 0x00, 0x03, 0x00, 0x32, 0x0F, 0x16, 0x2D, 0x96,
];

/// shiguredo_mp4 のテストデータの H.264 PPS
const H264_PPS: &[u8] = &[0x68, 0xEB, 0xE3, 0xCB, 0x22, 0xC0];

/// shiguredo_mp4 のテストデータの H.265 VPS
const H265_VPS: &[u8] = &[
    0x40, 0x01, 0x0C, 0x01, 0xFF, 0xFF, 0x01, 0x60, 0x00, 0x00, 0x03, 0x00, 0x90, 0x00, 0x00, 0x03,
    0x00, 0x00, 0x03, 0x00, 0x5A, 0x95, 0x98, 0x09,
];

/// shiguredo_mp4 のテストデータの H.265 SPS
const H265_SPS: &[u8] = &[
    0x42, 0x01, 0x01, 0x01, 0x60, 0x00, 0x00, 0x03, 0x00, 0x90, 0x00, 0x00, 0x03, 0x00, 0x00, 0x03,
    0x00, 0x5A, 0xA0, 0x05, 0x02, 0x01, 0xE1, 0x65, 0x95, 0x9A, 0x49, 0x32, 0xBC, 0x05, 0xA0, 0x20,
    0x00, 0x00, 0x03, 0x00, 0x20, 0x00, 0x00, 0x03, 0x03, 0x21,
];

/// shiguredo_mp4 のテストデータの H.265 PPS
const H265_PPS: &[u8] = &[0x44, 0x01, 0xC1, 0x72, 0xB4, 0x62, 0x40];

/// 320x240 の VP8 キーフレーム
const VP8_KEYFRAME: &[u8] = &[
    0x30, 0x12, 0x00, 0x9D, 0x01, 0x2A, 0x40, 0x01, 0xF0, 0x00, 0x00, 0x47, 0x08, 0x85, 0x85, 0x88,
    0x85, 0x84, 0x88, 0x02, 0x02, 0x00, 0x06, 0x16, 0x04, 0xF7, 0x06, 0x81, 0x64, 0x9F, 0x6B, 0xDB,
    0x9B, 0x27, 0x38, 0x7B, 0x27, 0x38, 0x7B, 0x27, 0x38, 0x7B, 0x27, 0x38, 0x7B, 0x27, 0x38, 0x7B,
    0x27, 0x38, 0x7B, 0x27, 0x38, 0x7B, 0x27, 0x38, 0x7B, 0x27, 0x38, 0x7B, 0x27, 0x38, 0x7B, 0x27,
    0x38, 0x7B, 0x27, 0x38, 0x7B, 0x27, 0x38, 0x7B, 0x27, 0x38, 0x7B, 0x27, 0x38, 0x7B, 0x27, 0x38,
    0x7B, 0x27, 0x38, 0x7B, 0x27, 0x38, 0x7B, 0x27, 0x38, 0x7B, 0x27, 0x38, 0x7B, 0x27, 0x38, 0x7B,
    0x27, 0x38, 0x7B, 0x27, 0x38, 0x7B, 0x27, 0x38, 0x7B, 0x27, 0x38, 0x7B, 0x27, 0x38, 0x7B, 0x27,
    0x38, 0x7B, 0x27, 0x38, 0x7B, 0x27, 0x38, 0x7B, 0x27, 0x38, 0x7B, 0x27, 0x38, 0x7B, 0x27, 0x38,
    0x7B, 0x27, 0x38, 0x7B, 0x27, 0x38, 0x7B, 0x27, 0x38, 0x7B, 0x27, 0x38, 0x7B, 0x27, 0x38, 0x7B,
    0x27, 0x38, 0x7B, 0x27, 0x38, 0x7B, 0x27, 0x38, 0x7A, 0xF4, 0x00, 0xFE, 0xFF, 0xAB, 0x50, 0x80,
];

/// 320x240 の VP9 キーフレーム
const VP9_KEYFRAME: &[u8] = &[
    0x82, 0x49, 0x83, 0x42, 0x00, 0x13, 0xF0, 0x0E, 0xF6, 0x00, 0x38, 0x24, 0x1C, 0x18, 0x8A, 0x00,
    0x00, 0x50, 0x61, 0xF6, 0x30, 0x00, 0x00, 0x67, 0x08, 0xBA, 0x12, 0x77, 0x71, 0x6A, 0x6E, 0xBB,
    0x7D, 0x35, 0xCA, 0x73, 0x80,
];

/// 48 kHz モノラルの AAC-LC の AudioSpecificConfig
const AAC_LC_48K_MONO_ASC: &[u8] = &[0x11, 0x88];

/// H.264 の avcC レコード本体を sample entry から作る
fn avcc_record() -> Vec<u8> {
    let entry = build_avc1_box(
        &[H264_SPS.to_vec()],
        &[H264_PPS.to_vec()],
        &H264SampleEntryConfig {
            length_size: LengthSize::from_length_size_minus_one(3)
                .expect("length size は有効であること"),
        },
    )
    .expect("avc1 sample entry を構築できること");
    let bytes = entry
        .avcc_box
        .encode_to_vec()
        .expect("avcC を encode できること");
    bytes[8..].to_vec()
}

/// H.265 の hvcC レコード本体を sample entry から作る
fn hvcc_record() -> Vec<u8> {
    let entry = build_hvc1_box(
        &[H265_VPS.to_vec()],
        &[H265_SPS.to_vec()],
        &[H265_PPS.to_vec()],
        &H265SampleEntryConfig {
            length_size: LengthSize::from_length_size_minus_one(3)
                .expect("length size は有効であること"),
            avg_frame_rate: H265SampleEntryConfig::AVG_FRAME_RATE_UNSPECIFIED,
            constant_frame_rate: H265ConstantFrameRate::Unknown,
        },
    )
    .expect("hvc1 sample entry を構築できること");
    let bytes = entry
        .hvcc_box
        .encode_to_vec()
        .expect("hvcC を encode できること");
    bytes[8..].to_vec()
}

/// 映像の sample entry を codec ごとに構築する
fn video_entry(codec: VideoCodec) -> SampleEntry {
    match codec {
        VideoCodec::Av1 => {
            video_sample_entry(codec, Some(AV1_CONFIG_OBUS), &[]).expect("AV1 entry")
        }
        VideoCodec::H264 => {
            let record = avcc_record();
            video_sample_entry(codec, Some(&record), &[]).expect("H.264 entry")
        }
        VideoCodec::H265 => {
            let record = hvcc_record();
            video_sample_entry(codec, Some(&record), &[]).expect("H.265 entry")
        }
        VideoCodec::Vp8 => video_sample_entry(codec, None, VP8_KEYFRAME).expect("VP8 entry"),
        VideoCodec::Vp9 => video_sample_entry(codec, None, VP9_KEYFRAME).expect("VP9 entry"),
    }
}

/// 音声の sample entry を codec ごとに構築する
fn audio_entry(codec: AudioCodec) -> SampleEntry {
    match codec {
        AudioCodec::Opus => audio_sample_entry(codec, &[], 48_000, 1, 64).expect("Opus entry"),
        AudioCodec::Aac => {
            audio_sample_entry(codec, AAC_LC_48K_MONO_ASC, 48_000, 1, 64).expect("AAC entry")
        }
    }
}

/// chunk の先頭が prft なら解析し、prft を除いた残りの box 列とともに返す
fn split_leading_prft(chunk: &[u8]) -> (&[u8], Option<ProducerReferenceTime>) {
    if chunk.get(4..8) != Some(b"prft".as_slice()) {
        return (chunk, None);
    }
    let (prft, size) = ProducerReferenceTime::decode(chunk).expect("prft を解析できること");
    (&chunk[size..], Some(prft))
}

/// chunk の先頭が emsg なら解析し、emsg を除いた残りの box 列とともに返す
fn split_leading_emsg(chunk: &[u8]) -> (&[u8], Option<EventMessage>) {
    if chunk.get(4..8) != Some(b"emsg".as_slice()) {
        return (chunk, None);
    }
    let (emsg, size) = EventMessage::decode_box(chunk).expect("emsg を解析できること");
    (&chunk[size..], Some(emsg))
}

/// Event Message box が chunk の先頭に置かれ、prft / moof / mdat の順と offset が保たれること
///
/// draft-ietf-moq-cmsf-02 §3.7.5 (Event messages): cmaf の Event Message box は chunk の
/// 先頭に置く。`trun.data_offset` は moof 先頭からのバイト数であり、emsg を前に足しても
/// 変わらない。emsg の無い chunk は従来どおり prft から始まる。
#[test]
fn cmaf_chunk_with_emsg_places_box_before_prft_and_moof() {
    let payload = [0x10, 0x20, 0x30];
    let timestamp = 1_700_000_000_000_000;
    let event = EventMessage {
        flags: 0,
        scheme_id_uri: "urn:example:emsg".to_string(),
        value: "event-value".to_string(),
        timescale: 1_000_000,
        presentation_time: EventMessagePresentationTime::Absolute(timestamp),
        event_duration: 0,
        id: 7,
        message_data: b"event-data".to_vec(),
    };
    let emsg_bytes = event.encode_box().expect("emsg を encode できること");
    let mut writer = ChunkWriter::new(CMAF_TRACK_ID, true);
    let (chunk, tfdt) = writer
        .write_with_encryption_and_emsg(&payload, 33_333, true, timestamp, None, Some(&emsg_bytes))
        .expect("emsg 付き chunk を構築できること");
    assert_eq!(tfdt, timestamp, "tfdt が timestamp であること");

    let (rest, parsed_emsg) = split_leading_emsg(&chunk);
    assert_eq!(
        parsed_emsg,
        Some(event),
        "chunk の先頭に emsg が置かれること"
    );
    let (chunk_body, prft) = split_leading_prft(rest);
    let prft = prft.expect("live capture の chunk は emsg の後に prft を持つこと");
    assert_eq!(
        prft.media_time, tfdt,
        "prft の media_time が tfdt と一致すること"
    );
    assert_eq!(
        chunk_body.get(4..8),
        Some(b"moof".as_slice()),
        "prft の後に moof が続くこと"
    );

    let (moof, moof_size) = MoofBox::decode(chunk_body).expect("moof を decode できること");
    let traf = &moof.traf_boxes[0];
    let trun = &traf.trun_boxes[0];
    let mdat_header_size = mdat_header(payload.len()).expect("mdat header").len();
    assert_eq!(
        usize::try_from(trun.data_offset.expect("data_offset が書かれること"))
            .expect("data_offset は正"),
        moof_size + mdat_header_size,
        "trun.data_offset が moof 先頭から mdat payload を指すこと"
    );

    let init = init_segment_with_pssh(&video_entry(VideoCodec::Vp8), 1_000_000, Vec::new())
        .expect("init segment を構築できること");
    let mut demuxer = Fmp4SegmentDemuxer::new();
    demuxer
        .handle_init_segment(&init)
        .expect("init segment を demux できること");
    // emsg は moof の外側にあるため、demuxer に渡すのは moof 以降の bytes にする
    let samples = demuxer
        .handle_media_segment(chunk_body)
        .expect("chunk を demux できること");
    assert_eq!(samples.len(), 1, "1 sample の chunk であること");
    assert_eq!(samples[0].timestamp, tfdt, "tfdt が一致すること");
    let data_offset = usize::try_from(samples[0].data_offset).expect("data_offset が usize");
    let moof_start = chunk.len() - chunk_body.len();
    assert_eq!(
        &chunk[moof_start + data_offset..moof_start + data_offset + payload.len()],
        &payload,
        "moof 以降の data_offset が chunk 内の payload を指すこと"
    );

    // emsg を渡さない chunk は従来どおり prft から始まる
    let mut plain = ChunkWriter::new(CMAF_TRACK_ID, true);
    let (plain_chunk, _) = plain
        .write_with_encryption_and_emsg(&payload, 33_333, true, 1_000, None, None)
        .expect("emsg 無しの chunk を構築できること");
    assert_eq!(
        plain_chunk.get(4..8),
        Some(b"prft".as_slice()),
        "emsg が無ければ prft が先頭であること"
    );
    assert!(
        split_leading_emsg(&plain_chunk).1.is_none(),
        "emsg を付けないこと"
    );
}

/// emsg と暗号化を両方載せた chunk でも senc / saio の offset が正しいこと
///
/// emsg は moof の外側に置くため、`saio` が指す moof 内の SAI の位置は変わらない。
/// demux で取り出した暗号化情報と、復号した sample が元の平文に戻ることを確かめる。
#[test]
fn cmaf_chunk_with_emsg_and_encryption_keeps_offsets() {
    use moq_cenc::cenc::{SampleEncryption, TrackEncryption};
    use moq_cenc::key::ClearKey;

    const KID: [u8; 16] = [0x42; 16];
    const KEY: [u8; 16] = [0x24; 16];
    let plaintext = vec![0x01, 0x02, 0x03, 0x04, 0x05];
    let clear_entry = audio_entry(AudioCodec::Opus);
    let track = TrackEncryption::cenc(KID, 8).expect("tenc を作れること");
    let protected = moq_cenc::mp4::protect_sample_entry(&clear_entry, &track)
        .expect("sample entry を保護できること");
    let init = init_segment_with_pssh(&protected, 48_000, vec![moq_cenc::mp4::clear_key_pssh(KID)])
        .expect("init segment を構築できること");
    let mut demuxer = Fmp4SegmentDemuxer::new();
    demuxer
        .handle_init_segment(&init)
        .expect("init segment を demux できること");

    let iv = vec![0x5A; 8];
    let key = ClearKey::new(KID, KEY);
    let sample = SampleEncryption {
        iv: iv.clone(),
        subsamples: Vec::new(),
    };
    let ciphertext = moq_cenc::cenc::encrypt_sample(&key, &track, &sample, &plaintext)
        .expect("sample を暗号化できること");
    let encryption_info = SampleEncryptionInfo {
        iv: iv.clone(),
        subsamples: Vec::new(),
        kid: None,
        constant_iv: None,
    };
    let event = EventMessage {
        flags: 0,
        scheme_id_uri: "urn:example:emsg".to_string(),
        value: "event-value".to_string(),
        timescale: 48_000,
        presentation_time: EventMessagePresentationTime::Absolute(90_000),
        event_duration: 0,
        id: 0,
        message_data: vec![0xAA, 0xBB],
    };
    let emsg_bytes = event.encode_box().expect("emsg を encode できること");
    let mut writer = ChunkWriter::new(CMAF_TRACK_ID, true);
    let (chunk, tfdt) = writer
        .write_with_encryption_and_emsg(
            &ciphertext,
            3_000,
            true,
            90_000,
            Some(&encryption_info),
            Some(&emsg_bytes),
        )
        .expect("emsg と暗号化付き chunk を構築できること");

    let (rest, parsed_emsg) = split_leading_emsg(&chunk);
    assert_eq!(
        parsed_emsg,
        Some(event),
        "chunk の先頭に emsg が置かれること"
    );
    let (chunk_body, prft) = split_leading_prft(rest);
    assert!(prft.is_some(), "emsg の後に prft が続くこと");
    let (moof, moof_size) = MoofBox::decode(chunk_body).expect("moof を decode できること");
    let traf = &moof.traf_boxes[0];
    let senc_type_offset = chunk_body[..moof_size]
        .windows(4)
        .position(|window| window == b"senc")
        .expect("moof に senc があること");
    let saio_unknown = traf
        .unknown_boxes
        .iter()
        .find(|unknown| unknown.box_type == SaioBox::TYPE)
        .expect("saio を持つこと");
    let saio_bytes = saio_unknown
        .encode_to_vec()
        .expect("saio を encode できること");
    let (saio, _) = SaioBox::decode(&saio_bytes).expect("saio を decode できること");
    assert_eq!(
        saio.offsets,
        vec![u64::try_from(senc_type_offset + 12).expect("saio offset が u64 に収まること")],
        "saio が moof 内の SAI 先頭を指すこと"
    );
    let trun = &traf.trun_boxes[0];
    let mdat_header_size = mdat_header(ciphertext.len()).expect("mdat header").len();
    assert_eq!(
        usize::try_from(trun.data_offset.expect("data_offset が書かれること"))
            .expect("data_offset は正"),
        moof_size + mdat_header_size,
        "trun.data_offset が emsg の追加後も moof 基準で正しいこと"
    );

    let moof_start = chunk.len() - chunk_body.len();
    let samples = demuxer
        .handle_media_segment(chunk_body)
        .expect("chunk を demux できること");
    assert_eq!(samples.len(), 1, "1 sample の chunk であること");
    assert_eq!(samples[0].timestamp, tfdt, "tfdt が一致すること");
    let data_offset = usize::try_from(samples[0].data_offset).expect("data_offset が usize");
    let sample_data = &chunk[moof_start + data_offset..moof_start + data_offset + ciphertext.len()];
    assert_eq!(
        sample_data,
        ciphertext.as_slice(),
        "payload が暗号文であること"
    );
    let demuxed_encryption = samples[0]
        .encryption_info
        .as_ref()
        .expect("SAI を取り出せること");
    let decrypted = moq_cenc::cenc::decrypt_sample(
        &key,
        &track,
        &SampleEncryption {
            iv: demuxed_encryption.iv.clone(),
            subsamples: demuxed_encryption.subsamples.clone(),
        },
        sample_data,
    )
    .expect("復号できること");
    assert_eq!(
        decrypted, plaintext,
        "emsg 付きでも復号すると平文に戻ること"
    );
}

/// init segment と 1 sample の chunk を組み立て、demuxer で往復できること
///
/// 送信側が決めた tfdt / duration / keyframe / payload が、demux した sample と一致する
/// ことを固定する。demuxer は trun → tfhd → trex の順に size / flags を探し、
/// `!sample_is_non_sync_sample` を keyframe とする。live capture の chunk は moof の前に
/// prft を持ち、prft の media_time と ntp_timestamp が tfdt から決まることを確かめる。
#[test]
fn cmaf_init_segment_and_chunk_round_trip_for_every_codec() {
    for entry in [
        video_entry(VideoCodec::Vp8),
        video_entry(VideoCodec::Vp9),
        video_entry(VideoCodec::Av1),
        video_entry(VideoCodec::H264),
        video_entry(VideoCodec::H265),
        audio_entry(AudioCodec::Opus),
        audio_entry(AudioCodec::Aac),
    ] {
        let entry_name = format!("{entry:?}");
        let init = init_segment_with_pssh(&entry, 1_000_000, Vec::new())
            .expect("init segment を構築できること");
        let mut demuxer = Fmp4SegmentDemuxer::new();
        demuxer
            .handle_init_segment(&init)
            .expect("init segment を demux できること");
        let tracks = demuxer.tracks().expect("トラック情報を取れること");
        assert_eq!(tracks.len(), 1, "init segment は 1 トラックであること");
        assert_eq!(
            tracks[0].timescale.get(),
            1_000_000,
            "mdhd の timescale が指定値であること"
        );

        let payload = [0xAA, 0xBB, 0xCC, 0xDD];
        let mut writer = ChunkWriter::new(CMAF_TRACK_ID, true);
        let (chunk, tfdt) = writer
            .write(&payload, 33_333, true, 1_700_000_000_000_000)
            .expect("chunk を構築できること");
        let (chunk_body, prft) = split_leading_prft(&chunk);
        let prft = prft.expect("live capture の chunk は prft を持つこと");
        assert_eq!(
            prft.reference_track_id, CMAF_TRACK_ID,
            "prft の reference_track_ID が track_ID と一致すること: {entry_name}"
        );
        assert!(
            is_live_capture_flags(prft.flags),
            "prft の flags が live capture の値であること: {entry_name}"
        );
        assert_eq!(
            prft.media_time, tfdt,
            "prft の media_time が tfdt と一致すること: {entry_name}"
        );
        assert_eq!(
            ntp_timestamp_to_unix_us(prft.ntp_timestamp),
            i64::try_from(tfdt).expect("tfdt は i64 に収まること"),
            "prft の ntp_timestamp をマイクロ秒へ戻すと tfdt と一致すること: {entry_name}"
        );
        assert_eq!(
            chunk_body.get(4..8),
            Some(b"moof".as_slice()),
            "prft の直後に moof が続くこと: {entry_name}"
        );
        let samples = demuxer
            .handle_media_segment(&chunk)
            .expect("chunk を demux できること");
        assert_eq!(
            samples.len(),
            1,
            "1 sample の chunk であること: {entry_name}"
        );
        let sample = &samples[0];
        assert_eq!(
            sample.timestamp, tfdt,
            "demux した時刻が tfdt と一致すること"
        );
        assert_eq!(sample.timestamp, 1_700_000_000_000_000);
        assert_eq!(sample.duration, 33_333, "duration が一致すること");
        assert!(sample.keyframe, "keyframe と判定されること");
        let start = usize::try_from(sample.data_offset).expect("data_offset が usize");
        assert_eq!(
            &chunk[start..start + sample.data_size],
            &payload,
            "payload が一致すること"
        );
    }
}

/// live capture でない chunk には prft を付けないこと
///
/// `--input-mp4` / `--input-mp4-reencode` の cmaf の chunk は壁時計ではない入力の時刻を
/// tfdt に使うため、prft を付けない。Object の payload は moof から始まる。
#[test]
fn cmaf_chunk_without_live_capture_has_no_prft() {
    let mut writer = ChunkWriter::new(CMAF_TRACK_ID, false);
    let (chunk, tfdt) = writer
        .write(&[0x01, 0x02], 3_000, true, 90_000)
        .expect("chunk を構築できること");
    let (chunk_body, prft) = split_leading_prft(&chunk);
    assert!(prft.is_none(), "prft を付けないこと");
    assert_eq!(
        chunk_body.get(4..8),
        Some(b"moof".as_slice()),
        "Object の payload は moof から始まること"
    );
    let (moof, _) = MoofBox::decode(chunk_body).expect("moof を decode できること");
    let traf = &moof.traf_boxes[0];
    let tfdt_box = traf.tfdt_box.as_ref().expect("tfdt を持つこと");
    assert_eq!(
        tfdt_box.base_media_decode_time, tfdt,
        "tfdt が timestamp であること"
    );
}

/// 暗号化した CMAF chunk が `senc` / `saiz` / `saio` と暗号化 sample を持つこと
///
/// ISO/IEC 23001-7:2023 7.2.1 の `senc`、ISO/IEC 14496-12:2022 8.7.8 の `saiz`、
/// 8.8.14 の `saio` を traf に置く。`saio` の offset が moof 先頭から `senc` の最初の
/// SAI 先頭までのバイト数と一致すること、demux で SAI を取り出して復号すると元の
/// sample に戻ることを確かめる。映像は subsample 暗号化、音声は full-sample 暗号化である。
#[test]
fn cmaf_chunk_with_encryption_round_trips() {
    use moq_cenc::cenc::{SampleEncryption, TrackEncryption};
    use moq_cenc::key::ClearKey;
    use shiguredo_mp4::boxes::Subsample;

    const KID: [u8; 16] = [0x42; 16];
    const KEY: [u8; 16] = [0x24; 16];
    let cases = [
        (
            "H.264 の subsample 暗号化",
            video_entry(VideoCodec::H264),
            vec![0x00, 0x00, 0x00, 0x04, 0x65, 0x11, 0x22, 0x33],
            vec![Subsample {
                bytes_of_clear_data: 4,
                bytes_of_protected_data: 4,
            }],
        ),
        (
            "Opus の full-sample 暗号化",
            audio_entry(AudioCodec::Opus),
            vec![0x01, 0x02, 0x03, 0x04, 0x05],
            Vec::new(),
        ),
    ];
    for (case, clear_entry, plaintext, subsamples) in cases {
        let track = TrackEncryption::cenc(KID, 8)
            .unwrap_or_else(|e| panic!("{case}: 8 バイト IV の tenc を作れること: {e}"));
        let protected = moq_cenc::mp4::protect_sample_entry(&clear_entry, &track)
            .unwrap_or_else(|e| panic!("{case}: sample entry を保護できること: {e}"));
        let init =
            init_segment_with_pssh(&protected, 90_000, vec![moq_cenc::mp4::clear_key_pssh(KID)])
                .unwrap_or_else(|e| panic!("{case}: init segment を構築できること: {e}"));
        let mut demuxer = Fmp4SegmentDemuxer::new();
        demuxer
            .handle_init_segment(&init)
            .unwrap_or_else(|e| panic!("{case}: init segment を demux できること: {e}"));

        let iv = vec![0x5A; 8];
        let key = ClearKey::new(KID, KEY);
        let sample = SampleEncryption {
            iv: iv.clone(),
            subsamples: subsamples.clone(),
        };
        let ciphertext = moq_cenc::cenc::encrypt_sample(&key, &track, &sample, &plaintext)
            .unwrap_or_else(|e| panic!("{case}: sample を暗号化できること: {e}"));
        let encryption_info = SampleEncryptionInfo {
            iv: iv.clone(),
            subsamples: subsamples.clone(),
            kid: None,
            constant_iv: None,
        };
        let mut writer = ChunkWriter::new(CMAF_TRACK_ID, false);
        let (chunk, tfdt) = writer
            .write_with_encryption(&ciphertext, 3_000, true, 90_000, Some(&encryption_info))
            .unwrap_or_else(|e| panic!("{case}: 暗号化した chunk を構築できること: {e}"));

        let (moof, moof_size) = MoofBox::decode(&chunk)
            .unwrap_or_else(|e| panic!("{case}: moof を decode できること: {e}"));
        let traf = &moof.traf_boxes[0];
        let senc_unknown = traf
            .unknown_boxes
            .iter()
            .find(|unknown| unknown.box_type == SencBox::TYPE)
            .unwrap_or_else(|| panic!("{case}: senc を持つこと"));
        let senc_bytes = senc_unknown
            .encode_to_vec()
            .unwrap_or_else(|e| panic!("{case}: senc を encode できること: {e}"));
        let (senc, _) = SencBox::decode_with_iv_size(&senc_bytes, 8)
            .unwrap_or_else(|e| panic!("{case}: senc を decode できること: {e}"));
        assert_eq!(
            senc.samples.len(),
            1,
            "{case}: 1 sample 分の senc であること"
        );
        assert_eq!(senc.samples[0].iv, iv, "{case}: IV が一致すること");
        assert_eq!(
            senc.samples[0].subsamples, subsamples,
            "{case}: subsample の範囲が一致すること"
        );

        let saiz_unknown = traf
            .unknown_boxes
            .iter()
            .find(|unknown| unknown.box_type == SaizBox::TYPE)
            .unwrap_or_else(|| panic!("{case}: saiz を持つこと"));
        let saiz_bytes = saiz_unknown
            .encode_to_vec()
            .unwrap_or_else(|e| panic!("{case}: saiz を encode できること: {e}"));
        let (saiz, _) = SaizBox::decode(&saiz_bytes)
            .unwrap_or_else(|e| panic!("{case}: saiz を decode できること: {e}"));
        let expected_sai_size = iv.len()
            + if subsamples.is_empty() {
                0
            } else {
                2 + 6 * subsamples.len()
            };
        assert_eq!(
            saiz.sample_count, 1,
            "{case}: 1 sample 分の saiz であること"
        );
        assert_eq!(
            saiz.sample_info_sizes,
            vec![
                u8::try_from(expected_sai_size)
                    .unwrap_or_else(|e| panic!("{case}: SAI 長が u8 に収まること: {e}"))
            ],
            "{case}: SAI の長さが saiz と一致すること"
        );

        let saio_unknown = traf
            .unknown_boxes
            .iter()
            .find(|unknown| unknown.box_type == SaioBox::TYPE)
            .unwrap_or_else(|| panic!("{case}: saio を持つこと"));
        let saio_bytes = saio_unknown
            .encode_to_vec()
            .unwrap_or_else(|e| panic!("{case}: saio を encode できること: {e}"));
        let (saio, _) = SaioBox::decode(&saio_bytes)
            .unwrap_or_else(|e| panic!("{case}: saio を decode できること: {e}"));
        let senc_type_offset = chunk[..moof_size]
            .windows(4)
            .position(|window| window == b"senc")
            .unwrap_or_else(|| panic!("{case}: moof に senc があること"));
        assert_eq!(
            saio.offsets,
            vec![
                u64::try_from(senc_type_offset + 12)
                    .unwrap_or_else(|e| panic!("{case}: saio offset が u64 に収まること: {e}"))
            ],
            "{case}: saio の offset が senc の最初の SAI 先頭を指すこと"
        );

        let samples = demuxer
            .handle_media_segment(&chunk)
            .unwrap_or_else(|e| panic!("{case}: chunk を demux できること: {e}"));
        assert_eq!(samples.len(), 1, "{case}: 1 sample の chunk であること");
        assert_eq!(samples[0].timestamp, tfdt, "{case}: tfdt が一致すること");
        let demuxed_encryption = samples[0]
            .encryption_info
            .as_ref()
            .unwrap_or_else(|| panic!("{case}: demux で SAI を取り出せること"));
        assert_eq!(
            demuxed_encryption.iv, iv,
            "{case}: demux した IV が一致すること"
        );
        assert_eq!(
            demuxed_encryption.subsamples, subsamples,
            "{case}: demux した subsample が一致すること"
        );
        let start = usize::try_from(samples[0].data_offset)
            .unwrap_or_else(|e| panic!("{case}: data_offset が usize に収まること: {e}"));
        let sample_data = &chunk[start..start + samples[0].data_size];
        assert_eq!(
            sample_data, ciphertext,
            "{case}: payload が暗号文であること"
        );
        let decrypted = moq_cenc::cenc::decrypt_sample(
            &key,
            &track,
            &SampleEncryption {
                iv: demuxed_encryption.iv.clone(),
                subsamples: demuxed_encryption.subsamples.clone(),
            },
            sample_data,
        )
        .unwrap_or_else(|e| panic!("{case}: 復号できること: {e}"));
        assert_eq!(
            decrypted, plaintext,
            "{case}: 復号すると元の sample に戻ること"
        );
    }
}

/// 保護された sample entry から init segment を構築できること
///
/// `Fmp4SegmentMuxer` は保護された track の sample すべてに暗号化情報を要求する。
/// init segment の組み立てでも同じ検査が走るため、`encv` / `enca` を渡すときは
/// `tenc` の既定値に合わせた暗号化情報を添える必要がある。これが欠けると
/// `encrypted track requires sample encryption info for every sample` で失敗する。
#[test]
fn cmaf_init_segment_builds_for_a_protected_entry() {
    const KID: [u8; 16] = [0x42; 16];
    let track =
        moq_cenc::cenc::TrackEncryption::cenc(KID, 8).expect("8 バイト IV の tenc を作れること");
    for (codec, encryption) in [
        (VideoCodec::H264, true),
        (VideoCodec::Av1, true),
        (VideoCodec::Vp9, true),
        (VideoCodec::H264, false),
    ] {
        let clear = video_entry(codec);
        let entry = if encryption {
            moq_cenc::mp4::protect_sample_entry(&clear, &track)
                .expect("sample entry を保護できること")
        } else {
            clear
        };
        let init = init_segment_with_pssh(&entry, 90_000, Vec::new())
            .expect("保護された entry でも init segment を構築できること");
        let mut demuxer = Fmp4SegmentDemuxer::new();
        demuxer
            .handle_init_segment(&init)
            .expect("init segment を demux できること");
    }
}

/// 暗号化情報が `tenc` の既定値に一致すること
#[test]
fn cmaf_init_sample_encryption_info_follows_the_tenc_defaults() {
    const KID: [u8; 16] = [0x42; 16];
    let track =
        moq_cenc::cenc::TrackEncryption::cenc(KID, 16).expect("16 バイト IV の tenc を作れること");
    let clear = video_entry(VideoCodec::H264);
    let protected = moq_cenc::mp4::protect_sample_entry(&clear, &track).expect("保護できること");
    let info = init_sample_encryption_info(&protected).expect("暗号化情報を作れること");
    assert_eq!(info.iv.len(), 16, "IV の長さが tenc と一致すること");
    assert!(info.subsamples.is_empty(), "subsample を持たないこと");
    assert!(info.constant_iv.is_none(), "constant IV を持たないこと");
    assert!(
        init_sample_encryption_info(&clear).is_none(),
        "保護されていない entry は暗号化情報を持たないこと"
    );
}

/// 非キーフレームの chunk が non-sync sample として demux されること
#[test]
fn cmaf_chunk_marks_non_keyframes_as_non_sync_samples() {
    let entry = video_entry(VideoCodec::Vp8);
    let init =
        init_segment_with_pssh(&entry, 90_000, Vec::new()).expect("init segment を構築できること");
    let mut demuxer = Fmp4SegmentDemuxer::new();
    demuxer
        .handle_init_segment(&init)
        .expect("init segment を demux できること");
    let mut writer = ChunkWriter::new(CMAF_TRACK_ID, false);
    let (chunk, _) = writer
        .write(&[0x01, 0x02, 0x03], 3_000, false, 90_000)
        .expect("chunk を構築できること");
    let samples = demuxer
        .handle_media_segment(&chunk)
        .expect("chunk を demux できること");
    assert_eq!(samples.len(), 1);
    assert!(!samples[0].keyframe, "非キーフレームとして判定されること");
}

/// trun に duration / size / flags / data_offset が書かれ、tfdt が version 1 であること
///
/// trex の既定値はすべて 0 のため、trun に書かないと demux 側で size 0 になり、すべての
/// sample が keyframe と判定される。送信側の値を trun に明示することを固定する。
#[test]
fn cmaf_chunk_writes_every_trun_field() {
    let payload = [0x10, 0x20, 0x30];
    let mut writer = ChunkWriter::new(CMAF_TRACK_ID, false);
    let (chunk, _) = writer
        .write(&payload, 512, true, 42)
        .expect("chunk を構築できること");

    let (moof, moof_size) = MoofBox::decode(&chunk).expect("moof を decode できること");
    assert_eq!(
        moof.mfhd_box.sequence_number, 1,
        "sequence_number は 1 から"
    );
    assert_eq!(moof.traf_boxes.len(), 1, "traf は 1 つであること");
    let traf = &moof.traf_boxes[0];
    assert_eq!(
        traf.tfhd_box.track_id, CMAF_TRACK_ID,
        "track_ID が一致すること"
    );
    assert!(
        traf.tfhd_box.default_base_is_moof,
        "moof 基準で data_offset を解釈すること"
    );
    let tfdt = traf.tfdt_box.as_ref().expect("tfdt を持つこと");
    assert_eq!(tfdt.version, 1, "tfdt は version 1 であること");
    assert_eq!(
        tfdt.base_media_decode_time, 42,
        "tfdt が timestamp であること"
    );
    assert_eq!(traf.trun_boxes.len(), 1, "trun は 1 つであること");
    let trun = &traf.trun_boxes[0];
    let TrunSamples::PerSample(samples) = &trun.samples else {
        panic!("PerSample の trun が期待される");
    };
    assert_eq!(samples.len(), 1, "1 sample の trun であること");
    assert_eq!(samples[0].duration, Some(512), "duration が書かれること");
    assert_eq!(
        samples[0].size,
        Some(u32::try_from(payload.len()).expect("payload 長は u32")),
        "size が書かれること"
    );
    let flags = samples[0].flags.expect("flags が書かれること");
    assert!(
        !flags.sample_is_non_sync_sample(),
        "keyframe は sync sample"
    );
    let mdat_start: usize = moof_size;
    let data_offset = trun.data_offset.expect("data_offset が書かれること");
    assert_eq!(
        usize::try_from(data_offset).expect("data_offset は正"),
        mdat_start + mdat_header(payload.len()).expect("mdat header").len(),
        "data_offset が moof 先頭から mdat payload までを指すこと"
    );
}

/// tfdt が逆行する場合だけ直前の tfdt + 1 に揃えること
///
/// 直前より大きい Timestamp (間隔が名目の duration より短い場合を含む) はそのまま使う。
/// prft は補正後の tfdt を使うため、逆行を防いだ chunk でも media_time と ntp_timestamp が
/// tfdt と一致する。
#[test]
fn cmaf_chunk_keeps_tfdt_monotonic() {
    let entry = video_entry(VideoCodec::Vp8);
    let init = init_segment_with_pssh(&entry, 1_000_000, Vec::new())
        .expect("init segment を構築できること");
    let mut demuxer = Fmp4SegmentDemuxer::new();
    demuxer
        .handle_init_segment(&init)
        .expect("init segment を demux できること");
    let mut writer = ChunkWriter::new(CMAF_TRACK_ID, true);
    let mut timestamps = Vec::new();
    for timestamp in [1_000u64, 2_000, 1_500, 1_900, 1_900] {
        let (chunk, tfdt) = writer
            .write(&[0x01], 33_333, true, timestamp)
            .expect("chunk を構築できること");
        let samples = demuxer
            .handle_media_segment(&chunk)
            .expect("chunk を demux できること");
        assert_eq!(samples.len(), 1);
        assert_eq!(
            samples[0].timestamp, tfdt,
            "demux した時刻が tfdt と一致すること"
        );
        let (_, prft) = split_leading_prft(&chunk);
        let prft = prft.expect("live capture の chunk は prft を持つこと");
        assert_eq!(
            prft.media_time, tfdt,
            "逆行を防いだ chunk でも prft の media_time が tfdt と一致すること"
        );
        assert_eq!(
            ntp_timestamp_to_unix_us(prft.ntp_timestamp),
            i64::try_from(tfdt).expect("tfdt は i64 に収まること"),
            "逆行を防いだ chunk でも prft の ntp_timestamp が tfdt と一致すること"
        );
        timestamps.push(tfdt);
    }
    assert_eq!(
        timestamps,
        vec![1_000, 2_000, 2_001, 2_002, 2_003],
        "逆行する場合だけ直前の tfdt + 1 に揃えること"
    );
}

/// chunk を並べると mfhd の sequence_number が 1 から増え、tfdt も連続すること
///
/// cmaf の音声は 1 フレームを 1 Object にし、Object ごとに新しい subgroup stream を
/// 開く。終了時のフェードの chunk も同じ track の組み立て状態の続きから組むため、
/// sequence_number が戻らないことを固定する。
#[test]
fn cmaf_chunks_continue_the_sequence_number() {
    let mut writer = ChunkWriter::new(CMAF_TRACK_ID, false);
    let mut sequence_numbers = Vec::new();
    let mut tfdt_values = Vec::new();
    for timestamp in [0u64, 20_000, 40_000] {
        let (chunk, tfdt) = writer
            .write(&[0x01], 20_000, true, timestamp)
            .expect("chunk を組み立てられること");
        let (moof, _) = MoofBox::decode(&chunk).expect("moof を decode できること");
        sequence_numbers.push(moof.mfhd_box.sequence_number);
        tfdt_values.push(tfdt);
    }
    assert_eq!(
        sequence_numbers,
        vec![1, 2, 3],
        "sequence_number が 1 から増えること"
    );
    assert_eq!(
        tfdt_values,
        vec![0, 20_000, 40_000],
        "tfdt が timestamp の続きになること"
    );
}

/// fps / サンプル数から名目の duration を求めること
#[test]
fn cmaf_sample_duration_is_the_nominal_value() {
    assert_eq!(
        video_sample_duration(1_000_000, 30),
        33_333,
        "30 fps の 1 sample は 33333 マイクロ秒であること"
    );
    assert_eq!(
        video_sample_duration(90_000, 30),
        3_000,
        "90 kHz の 30 fps は 3000 であること"
    );
    assert_eq!(
        video_sample_duration(1_000_000, 0),
        1,
        "fps が 0 でも 0 にしないこと"
    );
    assert_eq!(
        audio_sample_duration(1_000_000, 48_000, 960),
        20_000,
        "Opus の 20 ms は 20000 マイクロ秒であること"
    );
    assert_eq!(
        audio_sample_duration(48_000, 48_000, 1024),
        1_024,
        "AAC-LC の 1024 sample は 1024 であること"
    );
}

/// codec ごとの sample entry が期待する型と寸法になること
#[test]
fn cmaf_sample_entries_have_expected_codec_details() {
    let SampleEntry::Vp08(vp08) = video_entry(VideoCodec::Vp8) else {
        panic!("vp08 が期待される");
    };
    assert_eq!(vp08.visual.width, 320, "VP8 の幅はキーフレームから取ること");
    assert_eq!(
        vp08.visual.height, 240,
        "VP8 の高さはキーフレームから取ること"
    );

    let SampleEntry::Vp09(vp09) = video_entry(VideoCodec::Vp9) else {
        panic!("vp09 が期待される");
    };
    assert_eq!(vp09.visual.width, 320, "VP9 の幅はキーフレームから取ること");
    assert_eq!(
        vp09.visual.height, 240,
        "VP9 の高さはキーフレームから取ること"
    );

    let SampleEntry::Av01(av01) = video_entry(VideoCodec::Av1) else {
        panic!("av01 が期待される");
    };
    assert_eq!(av01.av1c_box.config_obus, AV1_CONFIG_OBUS);

    let SampleEntry::Avc1(avc1) = video_entry(VideoCodec::H264) else {
        panic!("avc1 が期待される");
    };
    assert_eq!(avc1.avcc_box.sps_list, vec![H264_SPS.to_vec()]);
    assert_eq!(avc1.avcc_box.pps_list, vec![H264_PPS.to_vec()]);

    let SampleEntry::Hvc1(hvc1) = video_entry(VideoCodec::H265) else {
        panic!("hvc1 が期待される");
    };
    assert_eq!(hvc1.hvcc_box.nalu_arrays.len(), 3, "VPS / SPS / PPS");

    let SampleEntry::Opus(opus) = audio_entry(AudioCodec::Opus) else {
        panic!("Opus が期待される");
    };
    assert_eq!(opus.dops_box.output_channel_count, 1);
    assert_eq!(opus.dops_box.input_sample_rate, 48_000);
    assert_eq!(opus.dops_box.pre_skip, 0);

    let SampleEntry::Mp4a(mp4a) = audio_entry(AudioCodec::Aac) else {
        panic!("mp4a が期待される");
    };
    assert_eq!(mp4a.audio.channelcount, 1);
}

/// VP8 のキーフレームでない payload では sample entry を構築しないこと
#[test]
fn cmaf_sample_entry_requires_a_video_config_for_av1() {
    assert!(
        video_sample_entry(VideoCodec::Av1, None, &[]).is_err(),
        "AV1 は Video Config が無いとエラーになること"
    );
}

/// Opus のチャンネル数が 1 / 2 以外ならエラーになること
#[test]
fn cmaf_opus_sample_entry_rejects_unsupported_channels() {
    assert!(
        audio_sample_entry(AudioCodec::Opus, &[], 48_000, 3, 64).is_err(),
        "3 チャンネルの Opus は sample entry にできないこと"
    );
}
