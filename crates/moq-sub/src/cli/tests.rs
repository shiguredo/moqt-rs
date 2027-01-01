//! cli の単体テスト

use super::*;

/// テスト用の必須引数
const BASE_ARGS: &[&str] = &[
    "--url",
    "moqt://127.0.0.1:4443",
    "--namespace",
    "moq-example",
];

/// テストで使う ClearKey の KID
///
/// UUID 表記では `01234567-89ab-cdef-0123-456789abcdef` になる。
const CLEAR_KEY_KID: &str = "0123456789abcdef0123456789abcdef";

/// テストで使う ClearKey の鍵
const CLEAR_KEY_KEY: &str = "00112233445566778899aabbccddeeff";

/// 音声の待ち時間の下限は既定で 50 ms である
#[test]
fn audio_min_delay_defaults_to_50_ms() {
    let config = parse_args(BASE_ARGS)
        .expect("引数を解釈できること")
        .expect("ヘルプではないこと");
    assert_eq!(config.audio_min_delay_ms, 50);
}

/// 音声の待ち時間の下限は 0〜100 ms の境界を受け付ける
#[test]
fn audio_min_delay_accepts_the_bounds() {
    for value in [0i64, 100] {
        let option = value.to_string();
        let mut args = BASE_ARGS.to_vec();
        args.extend(["--audio-min-delay-ms", &option]);
        let config = parse_args(&args)
            .expect("引数を解釈できること")
            .expect("ヘルプではないこと");
        assert_eq!(config.audio_min_delay_ms, value);
    }
}

/// 音声の待ち時間の下限は範囲外と整数でない値を拒否する
#[test]
fn audio_min_delay_rejects_invalid_values() {
    for value in ["-1", "101", "1.5", "abc", ""] {
        let mut args = BASE_ARGS.to_vec();
        args.extend(["--audio-min-delay-ms", value]);
        assert!(
            parse_args(&args).is_err(),
            "--audio-min-delay-ms {value} を拒否すること"
        );
    }
}

/// `--mp4` を省略した場合は保存せず、指定した場合はパスを設定へ入れる
///
/// 受信した映像 / 音声の保存先を指定するオプションであり、省略時は保存しない。
#[test]
fn mp4_option_sets_the_output_path() {
    let config = parse_args(BASE_ARGS)
        .expect("オプションの解析に成功すること")
        .expect("設定が返ること");
    assert!(
        config.mp4.is_none(),
        "既定では MP4 を保存しないこと (None であること)"
    );

    let mut args = BASE_ARGS.to_vec();
    args.extend(["--mp4", "received.mp4"]);
    let config = parse_args(&args)
        .expect("オプションの解析に成功すること")
        .expect("設定が返ること");
    assert_eq!(
        config.mp4.as_deref(),
        Some("received.mp4"),
        "指定した MP4 の保存先がそのまま設定されること"
    );
}

/// `--mp4` の空文字はエラーになる
///
/// 空文字を保存先にすると書き込み先が決まらないため、起動時に拒否する。
#[test]
fn mp4_rejects_an_empty_path() {
    let mut args = BASE_ARGS.to_vec();
    args.extend(["--mp4", ""]);
    let error = match parse_args(&args) {
        Ok(_) => panic!("空の --mp4 を受理しないこと"),
        Err(error) => error,
    };
    let message = format!("{error:?}");
    assert!(
        message.contains("--mp4 must not be empty"),
        "空のパスであることが理由として分かること: {message}"
    );
}

/// `--no-play` は既定で無効である
///
/// 指定しない限り再生を行い、SDL の初期化とデコードを有効にすることを固定する。
#[test]
fn no_play_defaults_to_disabled() {
    let config = parse_args(BASE_ARGS)
        .expect("オプションの解析に成功すること")
        .expect("設定が返ること");
    assert!(
        !config.no_play,
        "--no-play を指定しない場合は再生を無効にしないこと"
    );
}

/// `--no-play` を指定すると再生を無効にする
///
/// 値を持たないフラグであり、指定だけで再生の無効化が有効になることを固定する。
#[test]
fn no_play_flag_disables_playback() {
    let mut args = BASE_ARGS.to_vec();
    args.push("--no-play");
    let config = parse_args(&args)
        .expect("オプションの解析に成功すること")
        .expect("設定が返ること");
    assert!(
        config.no_play,
        "--no-play を指定した場合は再生を無効にすること"
    );
}

/// `--clear-key` は指定しない限り鍵を持たない
#[test]
fn clear_key_defaults_to_empty() {
    let config = parse_args(BASE_ARGS)
        .expect("オプションの解析に成功すること")
        .expect("設定が返ること");
    assert!(config.clear_keys.is_empty(), "既定では鍵を持たないこと");
}

/// `--clear-key KID:KEY` を KID と鍵の組として解釈すること
///
/// 復号では `tenc.default_KID` と KID を照合するため、KID と鍵がどちらも 16 バイトに
/// 変換されることを固定する。
#[test]
fn clear_key_parses_a_kid_and_key_pair() {
    let value = format!("{}:{}", CLEAR_KEY_KID, CLEAR_KEY_KEY);
    let mut args = BASE_ARGS.to_vec();
    args.extend(["--clear-key", &value]);
    let config = parse_args(&args)
        .expect("オプションの解析に成功すること")
        .expect("設定が返ること");
    assert_eq!(config.clear_keys.len(), 1, "1 つの鍵を持つこと");
    assert_eq!(
        config.clear_keys[0].kid(),
        [
            0x01, 0x23, 0x45, 0x67, 0x89, 0xab, 0xcd, 0xef, 0x01, 0x23, 0x45, 0x67, 0x89, 0xab,
            0xcd, 0xef,
        ],
        "KID が 16 バイトに変換されること"
    );
    assert_eq!(
        config.clear_keys[0].content_key(),
        &[
            0x00, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0x99, 0xaa, 0xbb, 0xcc, 0xdd,
            0xee, 0xff,
        ],
        "鍵が 16 バイトに変換されること"
    );
    assert_eq!(
        config.clear_keys[0].kid_uuid(),
        "01234567-89ab-cdef-0123-456789abcdef",
        "UUID 表記の KID も同じ値になること"
    );
}

/// `--clear-key` は繰り返し指定できること
///
/// 映像と音声で異なる KID を使う配信を 1 回の起動で受信できるようにする。
#[test]
fn clear_key_accepts_multiple_pairs() {
    let first = format!("{}:{}", CLEAR_KEY_KID, CLEAR_KEY_KEY);
    let second = format!(
        "{}:{}",
        "fedcba9876543210fedcba9876543210", "ffeeddccbbaa99887766554433221100"
    );
    let mut args = BASE_ARGS.to_vec();
    args.extend(["--clear-key", &first, "--clear-key", &second]);
    let config = parse_args(&args)
        .expect("オプションの解析に成功すること")
        .expect("設定が返ること");
    assert_eq!(config.clear_keys.len(), 2, "2 つの鍵を持つこと");
    assert_eq!(
        config.clear_keys[0].kid_uuid(),
        "01234567-89ab-cdef-0123-456789abcdef"
    );
    assert_eq!(
        config.clear_keys[1].kid_uuid(),
        "fedcba98-7654-3210-fedc-ba9876543210"
    );
}

/// 同じ KID を繰り返し指定した場合はエラーにすること
///
/// 後から指定した鍵で黙って上書きすると、利用者が指定したつもりの鍵と実際に使う鍵が
/// 食い違うため、起動の時点で拒否する。
#[test]
fn clear_key_rejects_a_duplicate_kid() {
    let first = format!("{}:{}", CLEAR_KEY_KID, CLEAR_KEY_KEY);
    let second = format!(
        "{}:{}",
        "0123456789abcdef0123456789abcdef", "ffeeddccbbaa99887766554433221100"
    );
    let mut args = BASE_ARGS.to_vec();
    args.extend(["--clear-key", &first, "--clear-key", &second]);
    let error = match parse_args(&args) {
        Ok(_) => panic!("同じ KID の重複指定を受理しないこと"),
        Err(error) => error,
    };
    let message = format!("{error:?}");
    assert!(
        message.contains("more than once"),
        "重複した KID であることが分かること: {message}"
    );
}

/// 不正な `--clear-key` を拒否すること
///
/// KID / KEY の長さ、16 進数、区切りの検証は `ClearKey::parse` に任せる。
#[test]
fn clear_key_rejects_invalid_values() {
    for value in [
        // コロンが無い
        "0123456789abcdef0123456789abcdef",
        // コロンが複数ある
        "0123456789abcdef0123456789abcdef:00112233445566778899aabbccddeeff:00",
        // KID が短い
        "0123:00112233445566778899aabbccddeeff",
        // KEY が 16 進数でない
        "0123456789abcdef0123456789abcdef:00112233445566778899aabbccddeefg",
        // 値が空
        "",
    ] {
        let mut args = BASE_ARGS.to_vec();
        args.extend(["--clear-key", value]);
        assert!(
            parse_args(&args).is_err(),
            "不正な --clear-key を拒否すること: {value}"
        );
    }
}

/// `--clear-key` のエラーメッセージに鍵の値を含めないこと
///
/// 鍵は argv に残るため、エラーをそのまま端末やログへ出しても鍵を増やさない。
/// noargs の `InvalidOpt` は生値を表示するため、`Error::other` の固定メッセージで
/// 返していることを固定する。
#[test]
fn clear_key_error_does_not_contain_the_key() {
    let value = format!("{}:{}", CLEAR_KEY_KID, "00112233445566778899aabbccddeefg");
    let mut args = BASE_ARGS.to_vec();
    args.extend(["--clear-key", &value]);
    let error = match parse_args(&args) {
        Ok(_) => panic!("16 進数でない KEY を受理しないこと"),
        Err(error) => error,
    };
    let message = format!("{error:?}");
    assert!(
        !message.contains("00112233445566778899aabbccddeefg"),
        "エラーに鍵の値が含まれないこと: {message}"
    );
    assert!(
        !message.contains(&value),
        "エラーに KID:KEY の生値が含まれないこと: {message}"
    );
    assert!(
        message.contains("--clear-key"),
        "どのオプションのエラーか分かること: {message}"
    );

    // 重複した KID は KID だけを理由にし、鍵の値を出さない
    let first = format!("{}:{}", CLEAR_KEY_KID, CLEAR_KEY_KEY);
    let duplicate = format!(
        "{}:{}",
        "0123456789abcdef0123456789abcdef", "ffeeddccbbaa99887766554433221100"
    );
    let mut args = BASE_ARGS.to_vec();
    args.extend(["--clear-key", &first, "--clear-key", &duplicate]);
    let error = match parse_args(&args) {
        Ok(_) => panic!("同じ KID の重複指定を受理しないこと"),
        Err(error) => error,
    };
    let message = format!("{error:?}");
    assert!(
        !message.contains("ffeeddccbbaa99887766554433221100") && !message.contains(CLEAR_KEY_KEY),
        "エラーに鍵の値が含まれないこと: {message}"
    );
}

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

/// `default` と `none` だけを受理する
#[test]
fn audio_output_device_parses_supported_values() {
    assert_eq!(
        AudioOutputDevice::parse("default").expect("default は受理されること"),
        AudioOutputDevice::Default
    );
    assert_eq!(
        AudioOutputDevice::parse("none").expect("none は受理されること"),
        AudioOutputDevice::None
    );
}

/// 未対応のデバイス名、表記ゆれ、空文字はエラーにする
#[test]
fn audio_output_device_rejects_unsupported_values() {
    for value in ["coreaudio", "None", "DEFAULT", ""] {
        let err = AudioOutputDevice::parse(value).expect_err("受理しないこと");
        assert!(
            err.contains("unsupported audio output device"),
            "エラーに理由が含まれること: {err}"
        );
    }
}

/// `--audio-output-device` の既定は `default` である
///
/// 音声トラックの受信とデコードは指定にかかわらず行い、出力先だけを切り替える。
#[test]
fn audio_output_device_defaults_to_default() {
    let config = parse_args(BASE_ARGS)
        .expect("オプションの解析に成功すること")
        .expect("設定が返ること");
    assert_eq!(
        config.audio_output_device,
        AudioOutputDevice::Default,
        "既定の出力先は SDL のデフォルト出力デバイスであること"
    );
}

/// `--audio-output-device` の対応値が設定へ反映される
///
/// 値の解釈は [`AudioOutputDevice::parse`] に任せ、CLI の指定がそのまま
/// 設定へ届くことを固定する。
#[test]
fn audio_output_device_option_accepts_supported_values() {
    for (value, expected) in [
        ("default", AudioOutputDevice::Default),
        ("none", AudioOutputDevice::None),
    ] {
        let mut args = BASE_ARGS.to_vec();
        args.extend(["--audio-output-device", value]);
        let config = parse_args(&args)
            .expect("オプションの解析に成功すること")
            .expect("設定が返ること");
        assert_eq!(
            config.audio_output_device, expected,
            "--audio-output-device {value} がそのまま設定されること"
        );
    }
}

/// `--audio-output-device` の未対応値はエラーになる
///
/// 未対応のデバイス名を黙って既定へ読み替えず、起動時に拒否することを固定する。
#[test]
fn audio_output_device_option_rejects_unsupported_values() {
    for value in ["coreaudio", ""] {
        let mut args = BASE_ARGS.to_vec();
        args.extend(["--audio-output-device", value]);
        let error = match parse_args(&args) {
            Ok(_) => panic!("--audio-output-device {value:?} を受理しないこと"),
            Err(error) => error,
        };
        let message = format!("{error:?}");
        assert!(
            message.contains("unsupported audio output device"),
            "未対応の出力先であることが理由として分かること: {message}"
        );
    }
}

/// `--subscribe-tracks` は既定で無効である
///
/// 付加的な購読であり、指定しない限り publisher に namespace 単位の PUBLISH を
/// 要求しないことを固定する。
#[test]
fn subscribe_tracks_defaults_to_disabled() {
    let config = parse_args(BASE_ARGS)
        .expect("オプションの解析に成功すること")
        .expect("設定が返ること");
    assert!(
        !config.subscribe_tracks,
        "--subscribe-tracks を指定しない場合は無効であること"
    );
}

/// `--subscribe-tracks` を指定すると有効になる
///
/// 値を持たないフラグであり、指定だけで有効になることを固定する。
#[test]
fn subscribe_tracks_flag_enables_the_request() {
    let mut args = BASE_ARGS.to_vec();
    args.push("--subscribe-tracks");
    let config = parse_args(&args)
        .expect("オプションの解析に成功すること")
        .expect("設定が返ること");
    assert!(
        config.subscribe_tracks,
        "--subscribe-tracks を指定した場合は有効であること"
    );
}

/// RENDEZVOUS_TIMEOUT は既定で 10 秒である
///
/// publisher の起動が購読より遅れても relay が購読を保持できるよう、既定で 0 では
/// なく 10 秒を指定することを固定する。
#[test]
fn rendezvous_timeout_defaults_to_10_seconds() {
    let config = parse_args(BASE_ARGS)
        .expect("オプションの解析に成功すること")
        .expect("設定が返ること");
    assert_eq!(
        config.rendezvous_timeout_ms, 10_000,
        "RENDEZVOUS_TIMEOUT の既定値が 10 秒であること"
    );
}

/// `--rendezvous-timeout-ms` は 0 以上 25 秒以下を受け付ける
///
/// 0 (待たない) と上限を受理し、上限を超える値は制御メッセージの応答待ちと競合する
/// ためエラーにすることを固定する。
#[test]
fn rendezvous_timeout_parses_the_bounds() {
    for (value, expected) in [("0", 0), ("25000", MAX_RENDEZVOUS_TIMEOUT_MS)] {
        let mut args = BASE_ARGS.to_vec();
        args.push("--rendezvous-timeout-ms");
        args.push(value);
        let config = parse_args(&args)
            .expect("オプションの解析に成功すること")
            .expect("設定が返ること");
        assert_eq!(
            config.rendezvous_timeout_ms, expected,
            "--rendezvous-timeout-ms {value} がそのまま設定されること"
        );
    }
}

/// `--rendezvous-timeout-ms` は整数以外と上限超過を拒否する
///
/// 値域外の指定を黙って丸めず、起動時にエラーにすることを固定する。
#[test]
fn rendezvous_timeout_rejects_invalid_values() {
    for value in ["-1", "not-a-number", "25001"] {
        let mut args = BASE_ARGS.to_vec();
        args.push("--rendezvous-timeout-ms");
        args.push(value);
        let err = match parse_args(&args) {
            Ok(_) => panic!("--rendezvous-timeout-ms {value} を受理しないこと"),
            Err(err) => err,
        };
        let message = format!("{err:?}");
        assert!(
            message.contains("--rendezvous-timeout-ms"),
            "エラーにオプション名が含まれること: {message}"
        );
    }
}
