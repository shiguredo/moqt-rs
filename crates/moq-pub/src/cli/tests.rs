//! cli の単体テスト

use super::*;

/// `--help` / `-h` は必須オプションを要求せずヘルプを返す
///
/// 必須オプションに `.example()` を与えていないと、help モードでも `Opt::None` に
/// なって `then()` が `MissingOpt` を返し、ヘルプが表示されない。
#[test]
fn help_flag_prints_help_without_required_options() {
    for flag in ["--help", "-h"] {
        assert!(
            parse_args(&[flag])
                .expect("ヘルプはエラーにならないこと")
                .is_none(),
            "ヘルプ表示は設定を返さないこと: {flag}"
        );
    }
}

/// テスト用の必須引数
const BASE_ARGS: &[&str] = &[
    "--url",
    "moqt://127.0.0.1:4443",
    "--namespace",
    "moq-example",
];

/// `--stream-mapping` の既定は group である
///
/// draft-ietf-moq-msf-02 §4.1.1 (LOC to MOQT Stream mapping) は、キーが無い場合に
/// `group` と仮定する MUST を定める
#[test]
fn stream_mapping_defaults_to_group() {
    let config = parse_args(BASE_ARGS)
        .expect("オプションの解析に成功すること")
        .expect("設定が返ること");
    assert_eq!(
        config.stream_mapping,
        StreamMapping::Group,
        "既定は group であること"
    );
}

/// `--stream-mapping object` を指定すると object モードになる
#[test]
fn stream_mapping_accepts_object() {
    let mut args = BASE_ARGS.to_vec();
    args.extend_from_slice(&["--stream-mapping", "object"]);
    let config = parse_args(&args)
        .expect("オプションの解析に成功すること")
        .expect("設定が返ること");
    assert_eq!(
        config.stream_mapping,
        StreamMapping::Object,
        "object モードを指定できること"
    );
}

/// `--stream-mapping` の不正値はエラーになる
#[test]
fn stream_mapping_rejects_an_unknown_value() {
    let mut args = BASE_ARGS.to_vec();
    args.extend_from_slice(&["--stream-mapping", "spam"]);
    let Err(error) = parse_args(&args) else {
        panic!("不正な stream mapping はエラーになること");
    };
    assert!(
        format!("{error:?}").contains("invalid --stream-mapping"),
        "不正値であることが理由として分かること: {error:?}"
    );
}

/// `--packaging` の既定は loc である
///
/// 既存の配信経路を変えないため、指定が無ければ LOC packaging を使う。
#[test]
fn packaging_defaults_to_loc() {
    let config = parse_args(BASE_ARGS)
        .expect("オプションの解析に成功すること")
        .expect("設定が返ること");
    assert_eq!(config.packaging, Packaging::Loc, "既定は loc であること");
}

/// `--packaging cmaf` を指定すると cmaf になり、音声は datagram を使わない
///
/// draft-ietf-moq-msf-02 §6 は packaging が定めない限り Object を Subgroup 0 に置く
/// SHOULD を定める。cmaf は音声も subgroup 配送にする。
#[test]
fn packaging_accepts_cmaf_and_forces_audio_subgroups() {
    let mut args = BASE_ARGS.to_vec();
    args.extend_from_slice(&["--packaging", "cmaf"]);
    let config = parse_args(&args)
        .expect("オプションの解析に成功すること")
        .expect("設定が返ること");
    assert_eq!(config.packaging, Packaging::Cmaf, "cmaf を指定できること");
    assert!(
        !config.audio_datagram,
        "cmaf の音声は datagram を使わないこと"
    );
}

/// `--packaging locmaf` をライブ入力で指定できること
#[test]
fn packaging_accepts_locmaf_for_live_inputs() {
    let mut args = BASE_ARGS.to_vec();
    args.extend_from_slice(&["--packaging", "locmaf"]);
    let config = parse_args(&args)
        .expect("オプションの解析に成功すること")
        .expect("設定が返ること");
    assert_eq!(
        config.packaging,
        Packaging::Locmaf,
        "locmaf を指定できること"
    );
    assert!(
        !config.audio_datagram,
        "LOCMAF の音声は datagram を使わないこと"
    );
}

/// `--input-cmaf` と明示した `--packaging` は併用できないこと
///
/// `--input-cmaf` は packaging を locmaf に固定するため、`--packaging` と併用すると
/// どちらを優先するかを決められない。
#[test]
fn packaging_rejects_explicit_use_with_input_cmaf() {
    let mut args = BASE_ARGS.to_vec();
    args.extend_from_slice(&["--input-cmaf", "/tmp/input.mp4", "--packaging", "cmaf"]);
    let Err(error) = parse_args(&args) else {
        panic!("--input-cmaf と --packaging はエラーになること");
    };
    assert!(
        format!("{error:?}").contains("--packaging cannot be used with --input-cmaf"),
        "--input-cmaf と併用できないことが理由として分かること: {error:?}"
    );
}

/// `--input-cmaf-audio` と明示した `--packaging` は併用できないこと
///
/// 0480 が追加した `--input-cmaf-audio` も packaging を locmaf に固定する。
#[test]
fn packaging_rejects_explicit_use_with_input_cmaf_audio() {
    let mut args = BASE_ARGS.to_vec();
    args.extend_from_slice(&["--input-cmaf-audio", "/tmp/audio.mp4", "--packaging", "loc"]);
    let Err(error) = parse_args(&args) else {
        panic!("--input-cmaf-audio と --packaging はエラーになること");
    };
    assert!(
        format!("{error:?}").contains("--packaging cannot be used with --input-cmaf"),
        "--input-cmaf-audio と併用できないことが理由として分かること: {error:?}"
    );
}

/// `--stream-mapping` を明示して `--packaging cmaf` と併用するとエラーになること
///
/// cmaf は packaging が Stream への割り当てを定めず、すべての Object を Subgroup 0 に
/// 置くため、`--stream-mapping` の指定と両立しない。
#[test]
fn packaging_cmaf_accepts_explicit_stream_mapping() {
    // draft-ietf-moq-cmsf-02 §3.5 (Stream mapping) / §3.7.3 (Packaging metadata):
    // cmaf も streamMapping を定義するため、group / object のどちらも指定できる。
    for (value, expected) in [
        ("group", StreamMapping::Group),
        ("object", StreamMapping::Object),
    ] {
        let mut args = BASE_ARGS.to_vec();
        args.extend_from_slice(&["--packaging", "cmaf", "--stream-mapping", value]);
        let config = parse_args(&args)
            .expect("cmaf と明示した --stream-mapping を受理すること")
            .expect("設定が返ること");
        assert_eq!(
            config.stream_mapping, expected,
            "cmaf の streamMapping が {value} になること"
        );
    }
}

/// `--datagram-max-size` は既定値を使い、指定で上書き、範囲外と数値でない値はエラーになる
///
/// 既定値は RFC 9000 §14 (Datagram Size) が定める経路の最小 datagram サイズ (1200 = QUIC
/// パケットヘッダと AEAD タグを含む UDP payload) から、QUIC のパケットヘッダと
/// DATAGRAM frame のヘッダ分を引いた値である。
#[test]
fn datagram_max_size_is_configurable() {
    let config = parse_args(BASE_ARGS)
        .expect("オプションの解析に成功すること")
        .expect("設定が返ること");
    assert_eq!(
        config.datagram_max_size, DEFAULT_DATAGRAM_MAX_SIZE,
        "既定は経路の最小 datagram サイズに収まる値であること"
    );

    let mut args = BASE_ARGS.to_vec();
    args.extend_from_slice(&["--datagram-max-size", "1400"]);
    let config = parse_args(&args)
        .expect("オプションの解析に成功すること")
        .expect("設定が返ること");
    assert_eq!(config.datagram_max_size, 1400, "指定した上限が使われること");

    for value in ["1x", "0", "65536"] {
        let mut args = BASE_ARGS.to_vec();
        args.extend_from_slice(&["--datagram-max-size", value]);
        assert!(
            parse_args(&args).is_err(),
            "範囲外と数値でない上限はエラーになること: {value}"
        );
    }
}

/// `--target-latency` は既定値を使い、指定で上書き、数値でない値はエラーになる
///
/// 既定の 200 ms は live 配信の example としての値である。受信側はこの値ぶん
/// 遅らせて表示し、音声と映像で同じ値を使う (draft-ietf-moq-msf-02 §5.2.9)。
#[test]
fn target_latency_is_configurable() {
    let config = parse_args(BASE_ARGS)
        .expect("オプションの解析に成功すること")
        .expect("設定が返ること");
    assert_eq!(
        config.target_latency_ms, DEFAULT_TARGET_LATENCY_MS,
        "既定は 200 ms であること"
    );

    let mut args = BASE_ARGS.to_vec();
    args.extend_from_slice(&["--target-latency", "500"]);
    let config = parse_args(&args)
        .expect("オプションの解析に成功すること")
        .expect("設定が返ること");
    assert_eq!(config.target_latency_ms, 500, "指定した値が使われること");

    for value in ["1x", "-1"] {
        let mut args = BASE_ARGS.to_vec();
        args.extend_from_slice(&["--target-latency", value]);
        assert!(
            parse_args(&args).is_err(),
            "数値でない値と負の値はエラーになること: {value}"
        );
    }
}

/// `--gop-duration` (映像のキーフレーム間隔 = Group 長) は既定値を使い、指定で上書き、
/// 0 と数値でない値はエラーになる
///
/// 既定の 2000 ms はフレーム数で指定していた頃の既定 (30 fps × 60 フレーム) と同じ
/// 実時間長であり、fps を変えても Group が同じ長さで進む。
/// 0 ms は毎フレームがキーフレームになり、フレーム数の安全弁も表現できないため拒否する。
#[test]
fn gop_duration_is_configurable() {
    let config = parse_args(BASE_ARGS)
        .expect("オプションの解析に成功すること")
        .expect("設定が返ること");
    assert_eq!(
        config.gop_duration_ms, DEFAULT_GOP_DURATION_MS,
        "既定は 2000 ms であること"
    );

    let mut args = BASE_ARGS.to_vec();
    args.extend_from_slice(&["--gop-duration", "3000"]);
    let config = parse_args(&args)
        .expect("オプションの解析に成功すること")
        .expect("設定が返ること");
    assert_eq!(config.gop_duration_ms, 3_000, "指定した値が使われること");

    for value in ["0", "1x", "-1"] {
        let mut args = BASE_ARGS.to_vec();
        args.extend_from_slice(&["--gop-duration", value]);
        assert!(
            parse_args(&args).is_err(),
            "0 と数値でない値はエラーになること: {value}"
        );
    }
}

/// `--cache-duration` は既定値を使い、指定で上書き、数値でない値はエラーになる
///
/// 既定の 5000 ms は publish した Object を保持して FETCH で配る時間であり、Group 長の
/// 既定 (2000 ms) より長い。同じ値を Track Property の `MAX_CACHE_DURATION` として告知する
/// (draft-ietf-moq-transport-23 §10.3)。0 は「保持しない」を意味するため受理する。
#[test]
fn cache_duration_is_configurable() {
    let config = parse_args(BASE_ARGS)
        .expect("オプションの解析に成功すること")
        .expect("設定が返ること");
    assert_eq!(
        config.cache_duration_ms, DEFAULT_CACHE_DURATION_MS,
        "既定は 5000 ms であること"
    );

    let mut args = BASE_ARGS.to_vec();
    args.extend_from_slice(&["--cache-duration", "15000"]);
    let config = parse_args(&args)
        .expect("オプションの解析に成功すること")
        .expect("設定が返ること");
    assert_eq!(config.cache_duration_ms, 15_000, "指定した値が使われること");

    let mut args = BASE_ARGS.to_vec();
    args.extend_from_slice(&["--cache-duration", "0"]);
    let config = parse_args(&args)
        .expect("オプションの解析に成功すること")
        .expect("設定が返ること");
    assert_eq!(
        config.cache_duration_ms, 0,
        "保持しない時間窓も指定できること"
    );

    for value in ["1x", "-1"] {
        let mut args = BASE_ARGS.to_vec();
        args.extend_from_slice(&["--cache-duration", value]);
        assert!(
            parse_args(&args).is_err(),
            "数値でない値と負の値はエラーになること: {value}"
        );
    }
}

/// 音声やカタログのトラック名と衝突する `--track-name` はエラーになる
///
/// トラック名が衝突すると、購読の解決が映像側へ倒れて別のトラックの購読が映像として
/// 扱われるため、起動時に拒否する。
#[test]
fn track_name_colliding_with_other_tracks_is_rejected() {
    let mut args = BASE_ARGS.to_vec();
    args.extend_from_slice(&["--track-name", "audio"]);
    assert!(
        parse_args(&args).is_err(),
        "音声トラックと衝突する名前はエラーになること"
    );

    let mut args = BASE_ARGS.to_vec();
    args.extend_from_slice(&["--track-name", "audio", "--no-audio"]);
    assert!(
        parse_args(&args).is_ok(),
        "音声トラックを配信しない場合は受理すること"
    );

    let mut args = BASE_ARGS.to_vec();
    args.extend_from_slice(&["--track-name", "catalog"]);
    assert!(
        parse_args(&args).is_err(),
        "カタログトラックと衝突する名前はエラーになること"
    );
}

/// 削除した `--keyframe-interval` は未定義のオプションとしてエラーになる
///
/// Group 長をフレーム数で指定する形に戻さないよう、削除を回帰から守る。
#[test]
fn keyframe_interval_is_rejected() {
    let mut args = BASE_ARGS.to_vec();
    args.extend_from_slice(&["--keyframe-interval", "30"]);
    assert!(
        parse_args(&args).is_err(),
        "削除した --keyframe-interval はエラーになること"
    );
}

/// 削除した `--use-datagram` は未定義のオプションとしてエラーになる
///
/// 映像と音声の一括指定に戻さないよう、削除を回帰から守る。
#[test]
fn use_datagram_is_rejected() {
    let mut args = BASE_ARGS.to_vec();
    args.push("--use-datagram");
    assert!(
        parse_args(&args).is_err(),
        "削除した --use-datagram はエラーになること"
    );
}

/// 音声は既定で datagram 配送になり、`--audio-subgroup` で subgroup 配送になること
///
/// datagram 配送が既定である (draft-ietf-moq-loc-05 §4.1 (Application with one audio
/// track) は 1 audio frame = 1 Object = 1 Group と定める)。映像は 1 group = 1
/// unidirectional stream のままである (§4.2)。
#[test]
fn audio_delivery_defaults_to_datagrams() {
    let config = parse_args(BASE_ARGS)
        .expect("オプションの解析に成功すること")
        .expect("設定が返ること");
    assert!(
        config.audio_datagram,
        "既定では音声トラックを datagram で送ること"
    );

    let mut args = BASE_ARGS.to_vec();
    args.push("--audio-subgroup");
    let config = parse_args(&args)
        .expect("オプションの解析に成功すること")
        .expect("設定が返ること");
    assert!(
        !config.audio_datagram,
        "--audio-subgroup で subgroup stream で送ること"
    );
}

/// `--audio-redundancy` は既定 1 回で、1〜3 の整数だけを受理すること
///
/// datagram は再送されない (RFC 9221 §3) ため、n 回送るとすべての copy が落ちる確率が
/// 損失率の n 乗になる。0 は音が届かず、4 以上は音声の帯域を無駄にするため拒否する。
#[test]
fn audio_redundancy_is_configurable() {
    let config = parse_args(BASE_ARGS)
        .expect("オプションの解析に成功すること")
        .expect("設定が返ること");
    assert_eq!(
        config.audio_redundancy, DEFAULT_AUDIO_REDUNDANCY,
        "既定は 1 回であること"
    );

    for value in ["1", "2", "3"] {
        let mut args = BASE_ARGS.to_vec();
        args.extend_from_slice(&["--audio-redundancy", value]);
        let config = parse_args(&args)
            .expect("オプションの解析に成功すること")
            .expect("設定が返ること");
        assert_eq!(
            config.audio_redundancy.to_string(),
            value,
            "指定した回数が使われること: {value}"
        );
    }

    for value in ["0", "4", "1x", "-1", "2.0"] {
        let mut args = BASE_ARGS.to_vec();
        args.extend_from_slice(&["--audio-redundancy", value]);
        assert!(
            parse_args(&args).is_err(),
            "範囲外と非整数はエラーになること: {value}"
        );
    }
}

/// `--audio-subgroup` と併用した `--audio-redundancy` は受理するが冗長化しないこと
///
/// subgroup 配送は Data Stream が再送されるため、同じ Object を 2 回以上送る意味が無い。
/// 指定そのものはエラーにせず、警告して 1 回だけ送る (値は設定に残るが、送信側は
/// `--audio-subgroup` では使わない)。
#[test]
fn audio_redundancy_is_accepted_with_audio_subgroup() {
    let mut args = BASE_ARGS.to_vec();
    args.extend_from_slice(&["--audio-subgroup", "--audio-redundancy", "3"]);
    let config = parse_args(&args)
        .expect("オプションの解析に成功すること")
        .expect("設定が返ること");
    assert!(
        !config.audio_datagram,
        "--audio-subgroup で subgroup stream で送ること"
    );
    assert_eq!(
        config.audio_redundancy, 3,
        "subgroup 配送でも指定そのものは受理すること"
    );
}

/// `--video-codec` が av1 / h264 / h265 / vp8 / vp9 を受け付けること
///
/// 省略時は av1 である。VP8 / VP9 は macOS 以外でも使えるため、macOS 限定の
/// h264 / h265 と同じ扱いにしてはいけない。
#[test]
fn video_codec_accepts_vp8_and_vp9() {
    let cases: &[(&[&str], VideoCodec)] = &[
        (&[], VideoCodec::Av1),
        (&["--video-codec", "av1"], VideoCodec::Av1),
        (&["--video-codec", "h264"], VideoCodec::H264),
        (&["--video-codec", "h265"], VideoCodec::H265),
        (&["--video-codec", "vp8"], VideoCodec::Vp8),
        (&["--video-codec", "vp9"], VideoCodec::Vp9),
    ];
    for (extra, expected) in cases {
        let mut args = BASE_ARGS.to_vec();
        args.extend_from_slice(extra);
        let config = parse_args(&args)
            .expect("オプションの解析に成功すること")
            .expect("設定が返ること");
        assert_eq!(
            config.video_codec, *expected,
            "codec が一致すること: {extra:?}"
        );
    }
}

/// 未対応の映像コーデックはエラーになること
#[test]
fn unknown_video_codec_is_rejected() {
    let mut args = BASE_ARGS.to_vec();
    args.extend_from_slice(&["--video-codec", "vp10"]);
    let Err(error) = parse_args(&args) else {
        panic!("未対応の codec はエラーになること");
    };
    assert!(
        format!("{error:?}").contains("unknown video codec"),
        "未対応の codec であることが分かること: {error:?}"
    );
}

/// `--audio-codec` が opus / aac を受け付けること
///
/// 省略時は opus である。AAC は Apple Audio Toolbox を使うため macOS 限定である。
#[test]
fn audio_codec_accepts_opus_and_aac() {
    let cases: &[(&[&str], AudioCodec)] = &[
        (&[], AudioCodec::Opus),
        (&["--audio-codec", "opus"], AudioCodec::Opus),
        (&["--audio-codec", "aac"], AudioCodec::Aac),
    ];
    for (extra, expected) in cases {
        let mut args = BASE_ARGS.to_vec();
        args.extend_from_slice(extra);
        let config = parse_args(&args)
            .expect("オプションの解析に成功すること")
            .expect("設定が返ること");
        assert_eq!(
            config.audio_codec, *expected,
            "codec が一致すること: {extra:?}"
        );
    }
}

/// 未対応の音声コーデックはエラーになること
#[test]
fn unknown_audio_codec_is_rejected() {
    let mut args = BASE_ARGS.to_vec();
    args.extend_from_slice(&["--audio-codec", "mp3"]);
    let Err(error) = parse_args(&args) else {
        panic!("未対応の codec はエラーになること");
    };
    assert!(
        format!("{error:?}").contains("unknown audio codec"),
        "未対応の codec であることが分かること: {error:?}"
    );
}

/// `--input-mp4` と明示指定した映像オプションの併用がエラーになること
#[test]
fn input_mp4_rejects_explicit_video_options() {
    let cases: &[&[&str]] = &[
        &["--video-codec", "h264"],
        &["--width", "640"],
        &["--height", "480"],
        &["--fps", "60"],
        &["--no-video"],
    ];
    for extra in cases {
        let mut args = BASE_ARGS.to_vec();
        args.extend_from_slice(&["--input-mp4", "input.mp4"]);
        args.extend_from_slice(extra);
        assert!(
            parse_args(&args).is_err(),
            "併用はエラーになること: {args:?}"
        );
    }
}

/// `--input-mp4` が空文字の場合はエラーになること
#[test]
fn input_mp4_rejects_empty_path() {
    let args = [BASE_ARGS, &["--input-mp4", ""]].concat();
    assert!(parse_args(&args).is_err(), "空のパスはエラーになること");
}

/// `--input-mp4-reencode` の併用エラーと音声有効のテスト
#[test]
fn input_mp4_reencode_validations() {
    // --input-mp4 との同時指定はエラー
    let args = [
        BASE_ARGS,
        &["--input-mp4", "a.mp4", "--input-mp4-reencode", "b.mp4"],
    ]
    .concat();
    assert!(
        parse_args(&args).is_err(),
        "--input-mp4 との同時指定はエラーになること"
    );

    // --width / --height / --fps の明示指定はエラー
    for extra in [["--width", "640"], ["--height", "480"], ["--fps", "60"]] {
        let mut args = BASE_ARGS.to_vec();
        args.extend_from_slice(&["--input-mp4-reencode", "input.mp4"]);
        args.extend_from_slice(&extra);
        assert!(
            parse_args(&args).is_err(),
            "解像度 / フレームレートの指定はエラーになること: {args:?}"
        );
    }

    // --no-video / --no-audio は指定できる
    for extra in [&["--no-video"][..], &["--no-audio"][..]] {
        let mut args = BASE_ARGS.to_vec();
        args.extend_from_slice(&["--input-mp4-reencode", "input.mp4"]);
        args.extend_from_slice(extra);
        assert!(
            parse_args(&args).is_ok(),
            "トラック単位の無効化はエラーにならないこと: {args:?}"
        );
    }

    // --audio-bitrate / --video-codec は再エンコードの設定として使う (エラーにならない)
    let mut args = BASE_ARGS.to_vec();
    args.extend_from_slice(&[
        "--input-mp4-reencode",
        "input.mp4",
        "--video-codec",
        "h264",
        "--audio-bitrate",
        "96",
    ]);
    let config = parse_args(&args)
        .expect("パースできること")
        .expect("設定が返ること");
    assert!(config.audio_enabled, "音声トラックは既定で有効であること");
}

/// `--input-mp4` では音声トラックを配信しないこと
#[test]
fn input_mp4_disables_audio_track() {
    let mut args = BASE_ARGS.to_vec();
    args.extend_from_slice(&["--input-mp4", "input.mp4"]);
    let config = parse_args(&args)
        .expect("パースできること")
        .expect("設定が返ること");
    assert_eq!(config.input_mp4.as_deref(), Some("input.mp4"));
    assert!(config.video_enabled, "映像トラックは有効であること");
    assert!(!config.audio_enabled, "音声トラックは配信しないこと");
}

/// `--input-mp4` を指定しない場合は映像 / 音声の既定が変わらないこと
#[test]
fn without_input_mp4_keeps_audio_enabled() {
    let config = parse_args(BASE_ARGS)
        .expect("パースできること")
        .expect("設定が返ること");
    assert!(config.input_mp4.is_none());
    assert!(config.video_enabled, "映像トラックは有効であること");
    assert!(config.audio_enabled, "音声トラックは有効であること");
}

/// `--input-cmaf` では音声トラックを配信せず、映像だけを有効にすること
#[test]
fn input_cmaf_disables_audio_track() {
    let mut args = BASE_ARGS.to_vec();
    args.extend_from_slice(&["--input-cmaf", "input.mp4"]);
    let config = parse_args(&args)
        .expect("パースできること")
        .expect("設定が返ること");
    assert_eq!(config.input_cmaf.as_deref(), Some("input.mp4"));
    assert!(config.video_enabled, "映像トラックは有効であること");
    assert!(!config.audio_enabled, "音声トラックは配信しないこと");
}

/// `--input-cmaf` が空文字の場合はエラーになること
#[test]
fn input_cmaf_rejects_empty_path() {
    let args = [BASE_ARGS, &["--input-cmaf", ""]].concat();
    assert!(parse_args(&args).is_err(), "空のパスはエラーになること");
}

/// `--input-cmaf` と併用できないオプションがエラーになること
///
/// CMAF 入力は packaging を locmaf に固定し、codec と解像度を入力から決める。
/// LOCMAF は streamMapping を定義しないため、明示指定も受け付けない。
#[test]
fn input_cmaf_rejects_incompatible_options() {
    let cases: &[&[&str]] = &[
        &["--input-mp4", "input.mp4"],
        &["--input-mp4-reencode", "input.mp4"],
        &["--video-codec", "h264"],
        &["--width", "640"],
        &["--height", "480"],
        &["--fps", "60"],
        &["--no-video"],
        &["--stream-mapping", "group"],
        &["--stream-mapping", "object"],
    ];
    for extra in cases {
        let mut args = BASE_ARGS.to_vec();
        args.extend_from_slice(&["--input-cmaf", "input.mp4"]);
        args.extend_from_slice(extra);
        assert!(
            parse_args(&args).is_err(),
            "併用はエラーになること: {args:?}"
        );
    }
}

/// `--input-cmaf` では入力から決まるオプションがエラーにならず無視されること
///
/// `--bitrate` / `--gop-duration` / 音声関係のオプションは入力から決まるため、
/// 警告して無視する (`--input-mp4` と同じ規則)。ここでは警告の有無ではなく、
/// オプションの受理だけを固定する。
#[test]
fn input_cmaf_accepts_options_decided_by_the_input() {
    let mut args = BASE_ARGS.to_vec();
    args.extend_from_slice(&[
        "--input-cmaf",
        "input.mp4",
        "--bitrate",
        "5000",
        "--gop-duration",
        "1000",
        "--audio-device-id",
        "device",
        "--audio-bitrate",
        "96",
        "--audio-subgroup",
        "--audio-redundancy",
        "2",
        "--datagram-max-size",
        "1200",
    ]);
    let config = parse_args(&args)
        .expect("パースできること")
        .expect("設定が返ること");
    assert_eq!(config.input_cmaf.as_deref(), Some("input.mp4"));
    assert!(!config.audio_enabled, "音声トラックは配信しないこと");
}

/// `--drm-system` は clearkey / widevine を受け付け、未知の値は英語のエラーになること
///
/// ClearKey は pssh を省略した入力を `tenc.default_kid` から合成できるため、pssh が無い
/// 入力を ClearKey として扱うときだけシステムを明示する。
#[test]
fn drm_system_accepts_clearkey_and_widevine() {
    for (value, expected) in [
        ("clearkey", DrmSystem::ClearKey),
        ("widevine", DrmSystem::Widevine),
    ] {
        let mut args = BASE_ARGS.to_vec();
        args.extend_from_slice(&["--input-cmaf", "input.mp4", "--drm-system", value]);
        let config = parse_args(&args)
            .expect("オプションの解析に成功すること")
            .expect("設定が返ること");
        assert_eq!(
            config.drm_system,
            Some(expected),
            "指定した DRM システムが設定に載ること: {value}"
        );
        assert!(
            config.drm_la_url.is_none(),
            "URL の指定が無ければ None であること"
        );
    }

    let mut args = BASE_ARGS.to_vec();
    args.extend_from_slice(&["--input-cmaf", "input.mp4", "--drm-system", "fairplay"]);
    let Err(error) = parse_args(&args) else {
        panic!("未知の DRM システムはエラーになること");
    };
    assert!(
        format!("{error:?}").contains("unknown DRM system"),
        "未知の値であることが分かること: {error:?}"
    );
}

/// `--drm-la-url` は `--input-cmaf` と併用したときだけ設定に載り、空文字はエラーになること
///
/// `--drm-system` を省略しても指定でき、その場合は入力の pssh が示すシステムに載せる。
#[test]
fn drm_la_url_is_configurable_with_input_cmaf() {
    let mut args = BASE_ARGS.to_vec();
    args.extend_from_slice(&[
        "--input-cmaf",
        "input.mp4",
        "--drm-system",
        "clearkey",
        "--drm-la-url",
        "https://example.com/license",
    ]);
    let config = parse_args(&args)
        .expect("オプションの解析に成功すること")
        .expect("設定が返ること");
    assert_eq!(
        config.drm_system,
        Some(DrmSystem::ClearKey),
        "DRM システムが設定に載ること"
    );
    assert_eq!(
        config.drm_la_url.as_deref(),
        Some("https://example.com/license"),
        "指定した URL が設定に載ること"
    );

    let mut args = BASE_ARGS.to_vec();
    args.extend_from_slice(&[
        "--input-cmaf",
        "input.mp4",
        "--drm-la-url",
        "https://example.com/license",
    ]);
    let config = parse_args(&args)
        .expect("オプションの解析に成功すること")
        .expect("設定が返ること");
    assert!(
        config.drm_system.is_none(),
        "DRM システムの指定は必須ではないこと"
    );

    let mut args = BASE_ARGS.to_vec();
    args.extend_from_slice(&["--input-cmaf", "input.mp4", "--drm-la-url", ""]);
    let Err(error) = parse_args(&args) else {
        panic!("空の --drm-la-url はエラーになること");
    };
    assert!(
        format!("{error:?}").contains("--drm-la-url must not be empty"),
        "空文字であることが分かること: {error:?}"
    );
}

/// CMAF の入力が無いときだけ DRM のオプションを英語のエラーにすること
///
/// DRM の配線は保護された CMAF track に限る。映像 (`--input-cmaf`) と音声
/// (`--input-cmaf-audio`) のどちらの入力でも受け付ける。
#[test]
fn drm_options_require_a_cmaf_input() {
    for extra in [
        &["--drm-system", "clearkey"][..],
        &["--drm-la-url", "https://example.com/license"][..],
    ] {
        let mut args = BASE_ARGS.to_vec();
        args.extend_from_slice(extra);
        let Err(error) = parse_args(&args) else {
            panic!("CMAF の入力が無いときの DRM オプションはエラーになること: {args:?}");
        };
        assert!(
            format!("{error:?}")
                .contains("require --input-cmaf, --input-cmaf-audio, or --clear-key"),
            "CMAF の入力が必要であることが分かること: {error:?}"
        );
    }

    // 音声の CMAF 入力でも DRM オプションを受け付ける
    let mut args = BASE_ARGS.to_vec();
    args.extend_from_slice(&[
        "--input-cmaf-audio",
        "audio.mp4",
        "--drm-system",
        "clearkey",
        "--drm-la-url",
        "https://example.com/license",
    ]);
    let config = parse_args(&args)
        .expect("音声の CMAF 入力と DRM オプションを解析できること")
        .expect("設定が返ること");
    assert_eq!(
        config.drm_system,
        Some(DrmSystem::ClearKey),
        "音声の CMAF 入力でも DRM システムが設定に載ること"
    );
    assert_eq!(
        config.drm_la_url.as_deref(),
        Some("https://example.com/license"),
        "音声の CMAF 入力でもライセンスサーバーの URL が設定に載ること"
    );
}

/// DRM オプションのエラーメッセージに `--drm-la-url` の値を出さないこと
///
/// この値は認証トークンを含み得るため、ログとエラーメッセージへ反射させない。
#[test]
fn drm_la_url_value_is_not_echoed_in_errors() {
    let value = "https://example.com/license?token=SECRET";
    let mut args = BASE_ARGS.to_vec();
    args.extend_from_slice(&["--input-mp4", "input.mp4", "--drm-la-url", value]);
    let Err(error) = parse_args(&args) else {
        panic!("CMAF の入力が無いときの --drm-la-url はエラーになること");
    };
    assert!(
        !format!("{error:?}").contains("SECRET"),
        "URL の値をエラーメッセージに出さないこと: {error:?}"
    );
}

/// テスト用の ClearKey
const CLEAR_KEY: &str = "01234567-89ab-cdef-0123-456789abcdef:00112233445566778899aabbccddeeff";

/// `--clear-key` は `--packaging locmaf` または `--packaging cmaf` と併用したときだけ有効になること
#[test]
fn clear_key_requires_locmaf_or_cmaf() {
    let mut args = BASE_ARGS.to_vec();
    args.extend_from_slice(&["--clear-key", CLEAR_KEY]);
    let Err(error) = parse_args(&args) else {
        panic!("packaging 指定の無い --clear-key はエラーになること");
    };
    assert!(
        format!("{error:?}").contains("requires --packaging locmaf or cmaf"),
        "locmaf または cmaf が必要であることが分かること: {error:?}"
    );

    for (packaging, expected) in [("locmaf", Packaging::Locmaf), ("cmaf", Packaging::Cmaf)] {
        let mut args = BASE_ARGS.to_vec();
        args.extend_from_slice(&[
            "--packaging",
            packaging,
            "--no-video",
            "--clear-key",
            CLEAR_KEY,
        ]);
        let config = parse_args(&args)
            .unwrap_or_else(|e| {
                panic!("--packaging {packaging} で --clear-key を受理すること: {e:?}")
            })
            .expect("設定が返ること");
        assert!(
            config.clear_key.is_some(),
            "{packaging} で ClearKey が設定されること"
        );
        assert_eq!(
            config.packaging, expected,
            "{packaging} が設定に反映されること"
        );
    }

    // 既にパッケージ済みの CMAF 入力には --clear-key を併用できない
    for input in [
        &["--input-cmaf", "input.mp4"][..],
        &["--input-cmaf-audio", "audio.mp4"][..],
    ] {
        let mut args = BASE_ARGS.to_vec();
        args.extend_from_slice(input);
        args.extend_from_slice(&["--clear-key", CLEAR_KEY]);
        let Err(error) = parse_args(&args) else {
            panic!("--input-cmaf 系と --clear-key は併用できないこと: {args:?}");
        };
        assert!(
            format!("{error:?}").contains("--input-cmaf"),
            "既にパッケージ済みの入力であることが分かること: {error:?}"
        );
    }
}

/// `--clear-key` が KID と鍵にパースされること
#[test]
fn clear_key_parses_and_sets_config() {
    let mut args = BASE_ARGS.to_vec();
    args.extend_from_slice(&[
        "--packaging",
        "locmaf",
        "--no-video",
        "--clear-key",
        CLEAR_KEY,
    ]);
    let config = parse_args(&args)
        .expect("オプションの解析に成功すること")
        .expect("設定が返ること");
    assert_eq!(config.packaging, Packaging::Locmaf, "locmaf であること");
    let key = config
        .clear_key
        .as_ref()
        .expect("ClearKey が設定されること");
    assert_eq!(
        key.kid_uuid(),
        "01234567-89ab-cdef-0123-456789abcdef",
        "KID が設定されること"
    );
}

/// `--clear-key` は VP8 の映像コーデックを拒否すること
///
/// VP9 binding は VP8 の clear 範囲を定めておらず、参照実装も subsample 暗号化を
/// 行っていないため、VP8 は映像の CENC の対象外である。
#[test]
fn clear_key_rejects_unsupported_video_codec() {
    for packaging in ["locmaf", "cmaf"] {
        let mut args = BASE_ARGS.to_vec();
        args.extend_from_slice(&[
            "--packaging",
            packaging,
            "--video-codec",
            "vp8",
            "--clear-key",
            CLEAR_KEY,
        ]);
        let Err(error) = parse_args(&args) else {
            panic!("VP8 と --clear-key の併用はエラーになること: {packaging}");
        };
        assert!(
            format!("{error:?}").contains("does not support VP8"),
            "対応コーデックが分かること: {error:?}"
        );
    }
}

/// `--clear-key` が H.264 / H.265 / AV1 / VP9 を受け付けること
#[test]
fn clear_key_accepts_supported_video_codecs() {
    for packaging in ["locmaf", "cmaf"] {
        for codec in ["av1", "h264", "h265", "vp9"] {
            let mut args = BASE_ARGS.to_vec();
            args.extend_from_slice(&[
                "--packaging",
                packaging,
                "--video-codec",
                codec,
                "--clear-key",
                CLEAR_KEY,
            ]);
            let config = parse_args(&args)
                .unwrap_or_else(|e| {
                    panic!("--packaging {packaging} --video-codec {codec} を受け付けること: {e:?}")
                })
                .expect("設定が返ること");
            assert!(
                config.clear_key.is_some(),
                "--packaging {packaging} --video-codec {codec} で ClearKey が設定されること"
            );
        }
    }
}

/// `--input-mp4` では映像コーデックを入力から決めるため、`--clear-key` をコーデックで
/// 拒否しないこと
#[test]
fn clear_key_accepts_mp4_passthrough_without_video_codec() {
    for packaging in ["locmaf", "cmaf"] {
        let mut args = BASE_ARGS.to_vec();
        args.extend_from_slice(&[
            "--packaging",
            packaging,
            "--input-mp4",
            "input.mp4",
            "--clear-key",
            CLEAR_KEY,
        ]);
        let config = parse_args(&args)
            .expect("オプションの解析に成功すること")
            .expect("設定が返ること");
        assert_eq!(
            config.input_mp4.as_deref(),
            Some("input.mp4"),
            "MP4 パススルーの入力が設定されること: {packaging}"
        );
        assert!(
            config.clear_key.is_some(),
            "ClearKey が設定されること: {packaging}"
        );
    }
}

/// `--clear-key` のエラーメッセージに鍵の値が含まれないこと
#[test]
fn clear_key_does_not_echo_the_value() {
    let value = "0123:nothex";
    let mut args = BASE_ARGS.to_vec();
    args.extend_from_slice(&["--packaging", "locmaf", "--no-video", "--clear-key", value]);
    let Err(error) = parse_args(&args) else {
        panic!("不正な --clear-key はエラーになること");
    };
    let text = format!("{error:?}");
    assert!(
        !text.contains("nothex"),
        "エラーメッセージに鍵の値が含まれないこと: {text}"
    );
}

/// `--clear-key` と `--drm-system` は併用できないこと
#[test]
fn clear_key_cannot_be_used_with_drm_system() {
    let mut args = BASE_ARGS.to_vec();
    args.extend_from_slice(&[
        "--packaging",
        "locmaf",
        "--no-video",
        "--clear-key",
        CLEAR_KEY,
        "--drm-system",
        "clearkey",
    ]);
    let Err(error) = parse_args(&args) else {
        panic!("--drm-system と --clear-key の併用はエラーになること");
    };
    assert!(
        format!("{error:?}").contains("cannot be used with --drm-system"),
        "併用できないことが分かること: {error:?}"
    );
}

/// `--clear-key` と `--drm-la-url` は併用できること
#[test]
fn clear_key_can_be_used_with_drm_la_url() {
    let mut args = BASE_ARGS.to_vec();
    args.extend_from_slice(&[
        "--packaging",
        "locmaf",
        "--no-video",
        "--clear-key",
        CLEAR_KEY,
        "--drm-la-url",
        "https://example.com/clearkey",
    ]);
    let config = parse_args(&args)
        .expect("オプションの解析に成功すること")
        .expect("設定が返ること");
    assert!(config.clear_key.is_some(), "ClearKey が設定されること");
    assert_eq!(
        config.drm_la_url.as_deref(),
        Some("https://example.com/clearkey"),
        "laURL が設定されること"
    );
}

/// `--emsg-scheme-uri` と付随オプションが cmaf の映像 track で設定されること
///
/// draft-ietf-moq-cmsf-02 §3.7.5 (Event messages): cmaf の映像 track のキーフレーム
/// Object に Event Message box を載せる設定を CLI から渡せる。`--emsg-data-base64` は
/// Base64 を decode したバイト列を保持する。
#[test]
fn emsg_options_are_accepted_for_cmaf_video() {
    let mut args = BASE_ARGS.to_vec();
    args.extend_from_slice(&[
        "--packaging",
        "cmaf",
        "--emsg-scheme-uri",
        "urn:example:emsg",
        "--emsg-value",
        "event-1",
        "--emsg-data-base64",
        "AQIDBA==",
    ]);
    let config = parse_args(&args)
        .expect("オプションの解析に成功すること")
        .expect("設定が返ること");
    assert_eq!(config.packaging, Packaging::Cmaf, "cmaf であること");
    assert_eq!(
        config.emsg_scheme_uri.as_deref(),
        Some("urn:example:emsg"),
        "schemeIdUri が設定されること"
    );
    assert_eq!(
        config.emsg_value.as_deref(),
        Some("event-1"),
        "value が設定されること"
    );
    assert_eq!(
        config.emsg_data,
        vec![1, 2, 3, 4],
        "message_data が Base64 から decode されること"
    );
    assert!(config.video_enabled, "映像を配信すること");

    // --emsg-value / --emsg-data-base64 を省略できる
    let mut args = BASE_ARGS.to_vec();
    args.extend_from_slice(&[
        "--input-mp4",
        "input.mp4",
        "--packaging",
        "cmaf",
        "--emsg-scheme-uri",
        "urn:example:emsg",
    ]);
    let config = parse_args(&args)
        .expect("オプションの解析に成功すること")
        .expect("設定が返ること");
    assert_eq!(
        config.emsg_value, None,
        "value を省略した場合は設定されないこと"
    );
    assert!(
        config.emsg_data.is_empty(),
        "data を省略した場合は空であること"
    );

    // --clear-key との併用も許可する
    let mut args = BASE_ARGS.to_vec();
    args.extend_from_slice(&[
        "--packaging",
        "cmaf",
        "--emsg-scheme-uri",
        "urn:example:emsg",
        "--clear-key",
        CLEAR_KEY,
    ]);
    let config = parse_args(&args)
        .expect("オプションの解析に成功すること")
        .expect("設定が返ること");
    assert!(
        config.emsg_scheme_uri.is_some() && config.clear_key.is_some(),
        "Event Message と ClearKey を併用できること"
    );
}

/// `--emsg-scheme-uri` を cmaf の映像 track 以外で指定するとエラーになること
#[test]
fn emsg_scheme_uri_rejects_unsupported_packaging_and_inputs() {
    // packaging 未指定 (loc) と loc / locmaf は拒否する
    let mut args = BASE_ARGS.to_vec();
    args.extend_from_slice(&["--emsg-scheme-uri", "urn:example:emsg"]);
    let Err(error) = parse_args(&args) else {
        panic!("--packaging cmaf の無い --emsg-scheme-uri はエラーになること");
    };
    assert!(
        format!("{error:?}").contains("requires --packaging cmaf"),
        "cmaf が必要であることが分かること: {error:?}"
    );
    for packaging in ["loc", "locmaf"] {
        let mut args = BASE_ARGS.to_vec();
        args.extend_from_slice(&[
            "--packaging",
            packaging,
            "--emsg-scheme-uri",
            "urn:example:emsg",
        ]);
        let Err(error) = parse_args(&args) else {
            panic!("--packaging {packaging} の --emsg-scheme-uri はエラーになること");
        };
        assert!(
            format!("{error:?}").contains("requires --packaging cmaf"),
            "{packaging} では cmaf が必要であることが分かること: {error:?}"
        );
    }

    // 映像を配信しない設定では Event Message を載せる Object が無い
    let mut args = BASE_ARGS.to_vec();
    args.extend_from_slice(&[
        "--packaging",
        "cmaf",
        "--no-video",
        "--emsg-scheme-uri",
        "urn:example:emsg",
    ]);
    let Err(error) = parse_args(&args) else {
        panic!("--no-video と --emsg-scheme-uri は併用できないこと");
    };
    assert!(
        format!("{error:?}").contains("cannot be used with --no-video"),
        "--no-video と併用できないことが分かること: {error:?}"
    );

    // 既にパッケージされた入力は cmaf として組み立て直せない
    for input in [
        &["--input-cmaf", "input.mp4"][..],
        &["--input-cmaf-audio", "audio.mp4"][..],
    ] {
        let mut args = BASE_ARGS.to_vec();
        args.extend_from_slice(input);
        args.extend_from_slice(&["--emsg-scheme-uri", "urn:example:emsg"]);
        let Err(error) = parse_args(&args) else {
            panic!("--input-cmaf 系と --emsg-scheme-uri は併用できないこと: {args:?}");
        };
        assert!(
            format!("{error:?}").contains("--input-cmaf"),
            "既にパッケージ済みの入力であることが分かること: {error:?}"
        );
    }
}

/// PUBLISH_NAMESPACE の告知が既定で有効になり、`--no-announce-namespace` で無効になること
#[test]
fn announce_namespace_is_enabled_by_default_and_can_be_disabled() {
    let config = parse_args(BASE_ARGS)
        .expect("オプションの解析に成功すること")
        .expect("設定が返ること");
    assert!(config.announce_namespace, "既定で namespace を告知すること");

    let mut args = BASE_ARGS.to_vec();
    args.push("--no-announce-namespace");
    let config = parse_args(&args)
        .expect("オプションの解析に成功すること")
        .expect("設定が返ること");
    assert!(
        !config.announce_namespace,
        "--no-announce-namespace で告知を無効にすること"
    );
}

/// `--sap-timeline` が cmaf の映像 track と他のオプションと併用できること
///
/// SAP Type timeline は cmaf 映像の Group / Object 境界に対応する track として
/// 発行する。Event Message の宣言、ClearKey 暗号化、streamMapping の指定と併用できる。
#[test]
fn sap_timeline_is_accepted_for_cmaf_video() {
    let mut args = BASE_ARGS.to_vec();
    args.extend_from_slice(&[
        "--input-mp4",
        "input.mp4",
        "--packaging",
        "cmaf",
        "--sap-timeline",
        "--emsg-scheme-uri",
        "urn:example:emsg",
        "--stream-mapping",
        "object",
        "--clear-key",
        CLEAR_KEY,
    ]);
    let config = parse_args(&args)
        .expect("オプションの解析に成功すること")
        .expect("設定が返ること");
    assert!(config.sap_timeline, "SAP Type timeline が有効になること");
    assert_eq!(config.packaging, Packaging::Cmaf, "cmaf であること");
    assert_eq!(
        config.stream_mapping,
        StreamMapping::Object,
        "object mapping と併用できること"
    );
    assert!(
        config.emsg_scheme_uri.is_some(),
        "Event Message と併用できること"
    );
    assert!(
        config.clear_key.is_some(),
        "ClearKey 暗号化と併用できること"
    );
}

/// `--sap-timeline` を cmaf の映像 track 以外で指定するとエラーになること
#[test]
fn sap_timeline_rejects_unsupported_packaging_and_inputs() {
    // packaging 未指定 (loc) と loc / locmaf は拒否する
    let mut args = BASE_ARGS.to_vec();
    args.extend_from_slice(&["--sap-timeline"]);
    let Err(error) = parse_args(&args) else {
        panic!("--packaging cmaf の無い --sap-timeline はエラーになること");
    };
    assert!(
        format!("{error:?}").contains("requires --packaging cmaf"),
        "cmaf が必要であることが分かること: {error:?}"
    );
    for packaging in ["loc", "locmaf"] {
        let mut args = BASE_ARGS.to_vec();
        args.extend_from_slice(&["--packaging", packaging, "--sap-timeline"]);
        let Err(error) = parse_args(&args) else {
            panic!("--packaging {packaging} の --sap-timeline はエラーになること");
        };
        assert!(
            format!("{error:?}").contains("requires --packaging cmaf"),
            "{packaging} では cmaf が必要であることが分かること: {error:?}"
        );
    }

    // 映像を配信しない設定では timeline を作る media Object が無い
    let mut args = BASE_ARGS.to_vec();
    args.extend_from_slice(&["--packaging", "cmaf", "--no-video", "--sap-timeline"]);
    let Err(error) = parse_args(&args) else {
        panic!("--no-video と --sap-timeline は併用できないこと");
    };
    assert!(
        format!("{error:?}").contains("cannot be used with --no-video"),
        "--no-video と併用できないことが分かること: {error:?}"
    );

    // 既にパッケージされた入力は cmaf として組み立て直せない
    for input in [
        &["--input-cmaf", "input.mp4"][..],
        &["--input-cmaf-audio", "audio.mp4"][..],
    ] {
        let mut args = BASE_ARGS.to_vec();
        args.extend_from_slice(input);
        args.extend_from_slice(&["--sap-timeline"]);
        let Err(error) = parse_args(&args) else {
            panic!("--input-cmaf 系と --sap-timeline は併用できないこと: {args:?}");
        };
        assert!(
            format!("{error:?}").contains("--input-cmaf"),
            "既にパッケージ済みの入力であることが分かること: {error:?}"
        );
    }
}

/// `--track-name` が SAP Type timeline の固定トラック名と衝突するとエラーになること
#[test]
fn sap_timeline_track_name_must_not_collide() {
    let mut args = BASE_ARGS.to_vec();
    args.extend_from_slice(&[
        "--packaging",
        "cmaf",
        "--sap-timeline",
        "--track-name",
        "sap-timeline",
    ]);
    let Err(error) = parse_args(&args) else {
        panic!("--track-name と SAP Type timeline 名の衝突はエラーになること");
    };
    assert!(
        format!("{error:?}").contains("must not be sap-timeline"),
        "衝突するトラック名であることが分かること: {error:?}"
    );

    // --sap-timeline を指定しなければ同じ --track-name を拒否しない
    let mut args = BASE_ARGS.to_vec();
    args.extend_from_slice(&["--packaging", "cmaf", "--track-name", "sap-timeline"]);
    let config = parse_args(&args)
        .expect("オプションの解析に成功すること")
        .expect("設定が返ること");
    assert_eq!(
        config.track_name, "sap-timeline",
        "SAP Type timeline を発行しないときは映像のトラック名として使えること"
    );
}

/// `--emsg-value` と `--emsg-data-base64` は `--emsg-scheme-uri` が必須であること
#[test]
fn emsg_value_and_data_require_scheme_uri() {
    for option in [
        &["--emsg-value", "event-1"][..],
        &["--emsg-data-base64", "AQID"][..],
    ] {
        let mut args = BASE_ARGS.to_vec();
        args.extend_from_slice(&["--packaging", "cmaf"]);
        args.extend_from_slice(option);
        let Err(error) = parse_args(&args) else {
            panic!("--emsg-scheme-uri の無い {option:?} はエラーになること");
        };
        assert!(
            format!("{error:?}").contains("require --emsg-scheme-uri"),
            "schemeIdUri が必要であることが分かること: {error:?}"
        );
    }
}

/// `--emsg-data-base64` の不正値はエラーにし、値そのものを出さないこと
#[test]
fn emsg_data_base64_rejects_an_invalid_value_without_echoing_it() {
    let value = "SECRET-INVALID-BASE64!!!";
    let mut args = BASE_ARGS.to_vec();
    args.extend_from_slice(&[
        "--packaging",
        "cmaf",
        "--emsg-scheme-uri",
        "urn:example:emsg",
        "--emsg-data-base64",
        value,
    ]);
    let Err(error) = parse_args(&args) else {
        panic!("不正な --emsg-data-base64 はエラーになること");
    };
    let text = format!("{error:?}");
    assert!(
        text.contains("must be Base64 encoded"),
        "Base64 として不正であることが分かること: {text}"
    );
    assert!(
        !text.contains(value),
        "エラーメッセージに値が含まれないこと: {text}"
    );
}

/// `--drm-cert-url` が `--input-cmaf` と併用されたときだけ設定に載ること
///
/// FairPlay の `certURL` は映像 track の Content Protection に使う。音声との併用時も
/// 映像 track にだけ適用するため、設定には載せる。
#[test]
fn drm_cert_url_is_configurable_with_input_cmaf() {
    let mut args = BASE_ARGS.to_vec();
    args.extend_from_slice(&[
        "--input-cmaf",
        "input.mp4",
        "--drm-cert-url",
        "https://example.com/fairplay/cert",
    ]);
    let config = parse_args(&args)
        .expect("オプションの解析に成功すること")
        .expect("設定が返ること");
    assert_eq!(
        config.drm_cert_url.as_deref(),
        Some("https://example.com/fairplay/cert"),
        "指定した証明書 URL が設定に載ること"
    );
    assert!(
        config.drm_system.is_none() && config.drm_la_url.is_none(),
        "他の DRM オプションの指定は必須ではないこと"
    );

    // 音声との併用でも映像 track に適用するため受理する
    let mut args = BASE_ARGS.to_vec();
    args.extend_from_slice(&[
        "--input-cmaf",
        "video.mp4",
        "--input-cmaf-audio",
        "audio.mp4",
        "--drm-cert-url",
        "https://example.com/fairplay/cert",
    ]);
    let config = parse_args(&args)
        .expect("映像と音声の入力と --drm-cert-url を解析できること")
        .expect("設定が返ること");
    assert_eq!(
        config.drm_cert_url.as_deref(),
        Some("https://example.com/fairplay/cert"),
        "映像と音声の入力でも設定に載ること"
    );
}

/// `--drm-cert-url` は `--input-cmaf` が無いときは英語のエラーになること
///
/// FairPlay の `certURL` は映像 track の Content Protection に使う。`--input-cmaf-audio`
/// だけの入力と、映像 track を配信しない入力では signaling を作らないため受理しない。
#[test]
fn drm_cert_url_requires_input_cmaf() {
    for extra in [
        &["--drm-cert-url", "https://example.com/fairplay/cert"][..],
        &[
            "--input-mp4",
            "input.mp4",
            "--drm-cert-url",
            "https://example.com/fairplay/cert",
        ][..],
        &[
            "--input-mp4-reencode",
            "input.mp4",
            "--drm-cert-url",
            "https://example.com/fairplay/cert",
        ][..],
        &[
            "--input-cmaf-audio",
            "audio.mp4",
            "--drm-cert-url",
            "https://example.com/fairplay/cert",
        ][..],
    ] {
        let mut args = BASE_ARGS.to_vec();
        args.extend_from_slice(extra);
        let Err(error) = parse_args(&args) else {
            panic!("--input-cmaf の無い --drm-cert-url はエラーになること: {args:?}");
        };
        assert!(
            format!("{error:?}").contains("--drm-cert-url requires --input-cmaf"),
            "映像の CMAF 入力が必要であることが分かること: {error:?}"
        );
    }
}

/// 空の `--drm-cert-url` は英語のエラーになること
///
/// 空の URL は証明書サーバーを指さず、カタログの `certURL` の検証でも拒否される。
#[test]
fn drm_cert_url_must_not_be_empty() {
    let mut args = BASE_ARGS.to_vec();
    args.extend_from_slice(&["--input-cmaf", "input.mp4", "--drm-cert-url", ""]);
    let Err(error) = parse_args(&args) else {
        panic!("空の --drm-cert-url はエラーになること");
    };
    assert!(
        format!("{error:?}").contains("--drm-cert-url must not be empty"),
        "空文字であることが分かること: {error:?}"
    );
}

/// `--drm-cert-url` のエラーメッセージに値を出さないこと
///
/// この値は認証トークンを含み得るため、ログとエラーメッセージへ反射させない。
#[test]
fn drm_cert_url_value_is_not_echoed_in_errors() {
    let value = "https://example.com/fairplay/cert?token=SECRET";
    let mut args = BASE_ARGS.to_vec();
    args.extend_from_slice(&["--input-mp4", "input.mp4", "--drm-cert-url", value]);
    let Err(error) = parse_args(&args) else {
        panic!("--input-cmaf の無い --drm-cert-url はエラーになること");
    };
    assert!(
        !format!("{error:?}").contains("SECRET"),
        "URL の値をエラーメッセージに出さないこと: {error:?}"
    );
}

/// `--input-cmaf-audio` だけを指定すると音声だけを配信すること
///
/// draft-einarsson-moq-locmaf-02 §4.1 / §6 は moov の trak を 1 つに制限するため、映像と音声は track ごとに
/// ファイルを分ける。音声だけの入力では映像キャプチャも映像エンコーダも開かず、音声は
/// 常に subgroup 配送にする。
#[test]
fn input_cmaf_audio_publishes_only_audio() {
    let mut args = BASE_ARGS.to_vec();
    args.extend_from_slice(&["--input-cmaf-audio", "audio.mp4"]);
    let config = parse_args(&args)
        .expect("パースできること")
        .expect("設定が返ること");
    assert_eq!(config.input_cmaf_audio.as_deref(), Some("audio.mp4"));
    assert!(!config.video_enabled, "映像トラックは配信しないこと");
    assert!(config.audio_enabled, "音声トラックを配信すること");
    assert!(
        !config.audio_datagram,
        "LOCMAF の音声は subgroup 配送であること"
    );
}

/// `--input-cmaf-audio` と `--input-cmaf` を併用すると映像と音声の 2 track になること
///
/// 映像と音声は別ファイルから読み、1 つのカタログで配信する。
#[test]
fn input_cmaf_audio_can_be_combined_with_input_cmaf() {
    let mut args = BASE_ARGS.to_vec();
    args.extend_from_slice(&[
        "--input-cmaf",
        "video.mp4",
        "--input-cmaf-audio",
        "audio.mp4",
    ]);
    let config = parse_args(&args)
        .expect("パースできること")
        .expect("設定が返ること");
    assert!(config.video_enabled, "映像トラックを配信すること");
    assert!(config.audio_enabled, "音声トラックを配信すること");
    assert!(!config.audio_datagram, "音声は subgroup 配送であること");
}

/// `--input-cmaf-audio` だけの指定では `--no-video` を併用できること
#[test]
fn input_cmaf_audio_accepts_no_video() {
    let mut args = BASE_ARGS.to_vec();
    args.extend_from_slice(&["--input-cmaf-audio", "audio.mp4", "--no-video"]);
    let config = parse_args(&args)
        .expect("パースできること")
        .expect("設定が返ること");
    assert!(!config.video_enabled, "映像トラックは配信しないこと");
    assert!(config.audio_enabled, "音声トラックを配信すること");
}

/// `--input-cmaf-audio` が空文字の場合はエラーになること
#[test]
fn input_cmaf_audio_rejects_empty_path() {
    let args = [BASE_ARGS, &["--input-cmaf-audio", ""]].concat();
    assert!(parse_args(&args).is_err(), "空のパスはエラーになること");
}

/// `--input-cmaf-audio` と併用できないオプションがエラーになること
///
/// codec は CMAF Header の sample entry から決まり、LOCMAF は streamMapping を定義しない。
/// 音声の入力と MP4 入力は排他である。
#[test]
fn input_cmaf_audio_rejects_incompatible_options() {
    let cases: &[&[&str]] = &[
        &["--input-mp4", "input.mp4"],
        &["--input-mp4-reencode", "input.mp4"],
        &["--no-audio"],
        &["--audio-codec", "aac"],
        &["--stream-mapping", "group"],
        &["--stream-mapping", "object"],
    ];
    for extra in cases {
        let mut args = BASE_ARGS.to_vec();
        args.extend_from_slice(&["--input-cmaf-audio", "audio.mp4"]);
        args.extend_from_slice(extra);
        assert!(
            parse_args(&args).is_err(),
            "併用はエラーになること: {args:?}"
        );
    }
}

/// `--input-cmaf-audio` では入力から決まるオプションがエラーにならず無視されること
///
/// `--audio-bitrate` / `--audio-device-id` / `--audio-redundancy` / `--datagram-max-size` /
/// `--device-id` / `--fake-capture-device` と、音声だけを配信するときの映像エンコーダ
/// 向けオプションは、警告して無視する。`--audio-subgroup` は受理するが何もしない。
/// ここでは警告の有無ではなく、オプションの受理だけを固定する。
#[test]
fn input_cmaf_audio_accepts_options_decided_by_the_input() {
    let mut args = BASE_ARGS.to_vec();
    args.extend_from_slice(&[
        "--input-cmaf-audio",
        "audio.mp4",
        "--audio-subgroup",
        "--audio-bitrate",
        "96",
        "--audio-device-id",
        "device",
        "--audio-redundancy",
        "2",
        "--datagram-max-size",
        "1200",
        "--device-id",
        "camera",
        "--fake-capture-device",
        "--video-codec",
        "h264",
        "--width",
        "640",
        "--height",
        "480",
        "--fps",
        "60",
        "--bitrate",
        "5000",
        "--gop-duration",
        "1000",
    ]);
    let config = parse_args(&args)
        .expect("パースできること")
        .expect("設定が返ること");
    assert_eq!(config.input_cmaf_audio.as_deref(), Some("audio.mp4"));
    assert!(!config.video_enabled, "映像トラックは配信しないこと");
    assert!(
        !config.audio_datagram,
        "LOCMAF の音声は subgroup 配送であること"
    );
}

/// `--input-cmaf-audio` と `--input-cmaf` の併用では映像側の制約が残ること
///
/// 併用時は映像トラックも配信するため、`--no-video` / `--video-codec` などの
/// `--input-cmaf` の制約をそのまま適用する。
#[test]
fn input_cmaf_audio_keeps_the_input_cmaf_constraints() {
    let cases: &[&[&str]] = &[
        &["--video-codec", "h264"],
        &["--width", "640"],
        &["--no-video"],
        &["--stream-mapping", "object"],
    ];
    for extra in cases {
        let mut args = BASE_ARGS.to_vec();
        args.extend_from_slice(&[
            "--input-cmaf",
            "video.mp4",
            "--input-cmaf-audio",
            "audio.mp4",
        ]);
        args.extend_from_slice(extra);
        assert!(
            parse_args(&args).is_err(),
            "併用はエラーになること: {args:?}"
        );
    }
}
