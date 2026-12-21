//! moq-pub の CLI のふるまいを実行ファイル経由で固定する
//!
//! `--help` / `-h` がヘルプを表示して正常終了すること、`--url` を省略した実行が
//! エラーになること、`--namespace` を省略した実行が `--url` の `msf` fragment から
//! namespace を取れること (取れない場合はエラーになること) は、引数の解釈結果ではなく
//! プロセスの終了コードと出力で確認する必要がある (実際の利用者の見え方と同じ経路で確かめる)。

use std::num::NonZeroU32;
use std::process::Command;

use shiguredo_mp4::TrackKind;
use shiguredo_mp4::boxes::{
    EncvBox, FrmaBox, PsshBox, SampleEncryptionInfo, SampleEntry, SchiBox, SchmBox, SinfBox,
    TencBox, VisualSampleEntryFields,
};
use shiguredo_mp4::mux::{Fmp4SegmentMuxer, Sample, SegmentMuxerOptions};

/// 引数を渡して moq-pub を実行し、終了コードと標準出力・標準エラーを返す
fn run(args: &[&str]) -> (Option<i32>, String, String) {
    run_with_env(args, &[])
}

/// 環境変数を渡して moq-pub を実行し、終了コードと標準出力・標準エラーを返す
fn run_with_env(args: &[&str], env: &[(&str, &str)]) -> (Option<i32>, String, String) {
    let mut command = Command::new(env!("CARGO_BIN_EXE_moq-pub"));
    command.args(args);
    for (key, value) in env {
        command.env(key, value);
    }
    let output = command.output().expect("moq-pub を実行できること");
    (
        output.status.code(),
        String::from_utf8_lossy(&output.stdout).into_owned(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

/// `--help` はヘルプを表示して正常終了する
#[test]
fn help_prints_help_and_exits_successfully() {
    for flag in ["--help", "-h"] {
        let (code, stdout, stderr) = run(&[flag]);
        assert_eq!(code, Some(0), "正常終了すること ({flag}): {stderr}");
        assert!(
            stdout.contains("Usage:"),
            "使い方が表示されること ({flag}): {stdout}"
        );
        assert!(
            stdout.contains("--url"),
            "--url の説明が表示されること ({flag}): {stdout}"
        );
        assert!(
            stdout.contains("--insecure"),
            "--insecure の説明が表示されること ({flag}): {stdout}"
        );
        assert!(
            stdout.contains("--namespace"),
            "--namespace の説明が表示されること ({flag}): {stdout}"
        );
        assert!(
            stdout.contains("--audio-redundancy"),
            "--audio-redundancy の説明が表示されること ({flag}): {stdout}"
        );
        for option in [
            "--emsg-scheme-uri",
            "--emsg-value",
            "--emsg-data-base64",
            "--sap-timeline",
            "--no-announce-namespace",
        ] {
            assert!(
                stdout.contains(option),
                "{option} の説明が表示されること ({flag}): {stdout}"
            );
        }
        for option in [
            "--multipath-data-scheduler",
            "--multipath-redundant-paths",
            "--multipath-ack-path",
            "--multipath-retransmission",
            "--multipath-loss-detection",
            "--multipath-congestion-control",
            "--multipath-max-concurrent-validations",
            "--multipath-initial-max-path-id",
        ] {
            assert!(
                stdout.contains(option),
                "{option} の説明が表示されること ({flag}): {stdout}"
            );
        }
        assert!(
            stdout.contains("MOQT publisher client"),
            "アプリの説明が表示されること ({flag}): {stdout}"
        );
        let usage = stdout
            .lines()
            .find(|line| line.starts_with("Usage:"))
            .unwrap_or("");
        assert!(
            !usage.contains("--namespace"),
            "省略可能な --namespace が Usage に必須として表示されないこと ({flag}): {usage}"
        );
        assert!(
            stdout.contains("#msf:moq-example--video"),
            "--url の例が MSF fragment を含むこと ({flag}): {stdout}"
        );
        assert!(
            stdout.contains("moqt://"),
            "URL の形式が表示されること ({flag}): {stdout}"
        );
        assert!(
            !stderr.contains("missing '--url' option")
                && !stdout.contains("missing '--url' option"),
            "必須オプションのエラーにならないこと ({flag}): {stdout}{stderr}"
        );
        assert!(
            !stderr.contains("missing '--namespace' option")
                && !stdout.contains("missing '--namespace' option"),
            "必須オプションのエラーにならないこと ({flag}): {stdout}{stderr}"
        );
    }
}

/// `--insecure` は受理され、後続の検証まで進む
///
/// 証明書検証をスキップする指定そのものが option の解釈でエラーにならないことを、
/// その後に評価される `--no-video` / `--no-audio` のエラーで確かめる (接続は行わない)。
#[test]
fn insecure_is_accepted() {
    let (code, stdout, stderr) = run(&[
        "--url",
        "moqt://127.0.0.1:4443#msf:moq-example--video",
        "--insecure",
        "--no-video",
        "--no-audio",
    ]);
    assert_eq!(code, Some(1), "異常終了すること: {stdout}{stderr}");
    assert!(
        stderr.contains("at least one of audio or video"),
        "--insecure の解釈を通って次の検証まで進むこと: {stdout}{stderr}"
    );
}

/// `--cert` と `--insecure` の同時指定はエラーになる
///
/// CA 証明書での検証と検証のスキップは同時に成り立たないため、接続を試みる前に
/// CLI で拒否する。
#[test]
fn cert_and_insecure_cannot_be_used_together() {
    let (code, stdout, stderr) = run(&[
        "--url",
        "moqt://127.0.0.1:4443#msf:moq-example--video",
        "--cert",
        "/nonexistent/ca.pem",
        "--insecure",
    ]);
    assert_eq!(code, Some(1), "異常終了すること: {stdout}{stderr}");
    assert!(
        stderr.contains("--cert") && stderr.contains("--insecure"),
        "同時指定できないことを示すこと: {stdout}{stderr}"
    );
}

/// `--url` を省略した実行は必須オプション欠如のエラーになる
///
/// ヘルプ表示用の例が必須オプションの検証を緩めないことを固定する。
#[test]
fn missing_url_is_reported_as_an_error() {
    let (code, stdout, stderr) = run(&[]);
    assert_eq!(code, Some(1), "異常終了すること: {stdout}{stderr}");
    assert!(
        stderr.contains("--url"),
        "エラーに --url が含まれること: {stdout}{stderr}"
    );
}

/// `--namespace` も `--url` の `msf` fragment も無い実行はエラーになる
///
/// 既定値の `kaki` を持たせないことを、実際の実行ファイルのふるまいとして固定する。
#[test]
fn missing_namespace_is_reported_as_an_error() {
    let (code, stdout, stderr) = run(&["--url", "moqt://127.0.0.1:4443"]);
    assert_eq!(code, Some(1), "異常終了すること: {stdout}{stderr}");
    assert!(
        stderr.contains("--namespace"),
        "エラーに --namespace が含まれること: {stdout}{stderr}"
    );
}

/// `--audio-redundancy` の範囲外と非整数はオプションの検証でエラーになる
///
/// datagram は再送されないため、同じ音声 Object を 1〜3 回送れるようにする。0 は音が届かず、
/// 4 以上は音声の帯域を無駄にするため、接続を試みる前に拒否する。
#[test]
fn audio_redundancy_rejects_values_out_of_range() {
    for value in ["0", "4", "1x"] {
        let (code, stdout, stderr) = run(&[
            "--url",
            "moqt://127.0.0.1:4443#msf:moq-example--video",
            "--audio-redundancy",
            value,
        ]);
        assert_eq!(
            code,
            Some(1),
            "異常終了すること ({value}): {stdout}{stderr}"
        );
        assert!(
            stderr.contains("--audio-redundancy"),
            "エラーに --audio-redundancy が含まれること ({value}): {stdout}{stderr}"
        );
    }
}

/// `--audio-redundancy` の 1 と 3 は受理され、後続の検証まで進む
///
/// 受理されたことを、オプションの検証より後に評価される `--no-video` / `--no-audio` の
/// エラーで確かめる (接続は行わない)。
#[test]
fn audio_redundancy_accepts_one_and_three() {
    for value in ["1", "3"] {
        let (code, stdout, stderr) = run(&[
            "--url",
            "moqt://127.0.0.1:4443#msf:moq-example--video",
            "--no-video",
            "--no-audio",
            "--audio-redundancy",
            value,
        ]);
        assert_eq!(
            code,
            Some(1),
            "異常終了すること ({value}): {stdout}{stderr}"
        );
        assert!(
            stderr.contains("at least one of audio or video"),
            "オプションの検証を通って次の検証まで進むこと ({value}): {stdout}{stderr}"
        );
    }
}

/// `--namespace` を省略しても `--url` の `msf` fragment から namespace を取れる
///
/// namespace の解決より後に検証されるオプションのエラーで、解決が通ったことを確かめる
/// (接続は行わない)。
#[test]
fn msf_fragment_provides_namespace_without_the_option() {
    let (code, stdout, stderr) = run(&[
        "--url",
        "moqt://127.0.0.1:4443#msf:moq-example--video",
        "--no-video",
        "--no-audio",
    ]);
    assert_eq!(code, Some(1), "異常終了すること: {stdout}{stderr}");
    assert!(
        stderr.contains("at least one of audio or video"),
        "namespace の解決より後の検証まで進むこと: {stdout}{stderr}"
    );
    assert!(
        !stderr.contains("--namespace is required"),
        "--namespace のエラーにならないこと: {stdout}{stderr}"
    );
}

/// `--url` の解析エラーは入力 URL を標準エラーに反射しない
///
/// URL の query / fragment は認可トークンを含み得て、解析エラーは標準エラーに出る。
/// noargs の InvalidOpt はオプションの生値を表示するため、値の検証エラーは生値を
/// 含まない経路で返す必要がある。
#[test]
fn invalid_url_error_does_not_echo_the_url() {
    for (url, keyword) in [
        (
            "moqt://example.com/app?token=SECRETVALUE#badvalue",
            "invalid moqt URI fragment",
        ),
        (
            "moqt://example.com/app#msf:ns--track&cat=SECRETVALUE!",
            "invalid cat parameter",
        ),
    ] {
        let (code, stdout, stderr) = run(&["--url", url]);
        assert_eq!(code, Some(1), "異常終了すること ({url}): {stdout}{stderr}");
        assert!(
            stderr.contains(keyword),
            "拒否理由が表示されること ({url}): {stdout}{stderr}"
        );
        assert!(
            stderr.contains("--url"),
            "どのオプションのエラーかを示すこと ({url}): {stdout}{stderr}"
        );
        assert!(
            !stderr.contains("SECRETVALUE"),
            "入力 URL の値を反射しないこと ({url}): {stdout}{stderr}"
        );
    }
}

/// `--input-cmaf` と併用できないオプションがエラーになること
///
/// CMAF 入力は packaging を locmaf に固定し、codec と解像度を入力から決める。
/// LOCMAF は streamMapping を定義しないため、明示指定も受け付けない。
#[test]
fn input_cmaf_rejects_incompatible_options() {
    let cases: &[(&[&str], &str)] = &[
        (&["--input-mp4", "input.mp4"], "cannot be used together"),
        (
            &["--no-video"],
            "--input-cmaf cannot be used with --no-video",
        ),
        (
            &["--video-codec", "h264"],
            "--input-cmaf cannot be used with --video-codec",
        ),
        (
            &["--width", "640"],
            "--input-cmaf cannot be used with --width / --height / --fps",
        ),
        (
            &["--fps", "60"],
            "--input-cmaf cannot be used with --width / --height / --fps",
        ),
        (
            &["--stream-mapping", "group"],
            "--input-cmaf cannot be used with --stream-mapping",
        ),
    ];
    for (extra, expected) in cases {
        let mut args = vec![
            "--url",
            "moqt://127.0.0.1:4443#msf:moq-example--video",
            "--input-cmaf",
            "input.mp4",
        ];
        args.extend_from_slice(extra);
        let (code, stdout, stderr) = run(&args);
        assert_eq!(
            code,
            Some(1),
            "異常終了すること ({extra:?}): {stdout}{stderr}"
        );
        assert!(
            stderr.contains(expected),
            "併用できない理由が表示されること ({extra:?}): {stdout}{stderr}"
        );
    }
}

/// `--input-cmaf` で入力から決まるオプションが警告されて無視されること
///
/// `--bitrate` / `--gop-duration` と音声関係のオプションは入力から決まるため、
/// 警告して無視する (`--input-mp4` と同じ規則)。警告は tracing の warn で出るため、
/// `RUST_LOG=warn` を渡して警告を標準出力へ出力させる。入力ファイルは存在しないため、
/// 警告の後にファイル読み込みのエラーで終了する。
#[test]
fn input_cmaf_warns_about_options_decided_by_the_input() {
    let (code, stdout, stderr) = run_with_env(
        &[
            "--url",
            "moqt://127.0.0.1:4443#msf:moq-example--video",
            "--input-cmaf",
            "/nonexistent/cmaf-input.mp4",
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
        ],
        &[("RUST_LOG", "warn")],
    );
    assert_eq!(code, Some(1), "異常終了すること: {stdout}{stderr}");
    // tracing のログは既定で標準出力へ出る (パイプ時も ANSI は付かない)
    for expected in [
        "--bitrate is ignored when --input-cmaf is set",
        "--gop-duration is ignored when --input-cmaf is set",
        "--audio-device-id is ignored when --input-cmaf is set",
        "--audio-bitrate is ignored when --input-cmaf is set",
        "--audio-subgroup is ignored",
        "--audio-redundancy is ignored",
        "--datagram-max-size is ignored",
    ] {
        assert!(
            stdout.contains(expected),
            "警告が表示されること ({expected}): {stdout}{stderr}"
        );
    }
    assert!(
        stdout.contains("failed to read CMAF file"),
        "警告の後にファイル読み込みのエラーになること: {stdout}{stderr}"
    );
}

/// テスト用の FairPlay の pssh を持つ保護された CMAF を作る
///
/// `tenc` と `schm` は sample entry の `sinf` から、`pssh` は
/// `SegmentMuxerOptions::pssh_boxes` から init segment に書かれる
/// (ISO/IEC 23001-7:2023 6 / 8.1)。sample は per-sample IV (8 バイト) を持つ。
fn fairplay_protected_cmaf() -> Vec<u8> {
    /// 入力のタイムスケール (90 kHz)
    const TIMESCALE: u32 = 90_000;
    /// 1 sample の尺 (30 fps)
    const SAMPLE_DURATION: u32 = 3_000;
    /// テストで使う KID
    const KID: [u8; 16] = [0x11; 16];
    /// FairPlay の system ID (draft-ietf-moq-cmsf-02 §5.2.1.4.1 Table 12)
    const FAIRPLAY_SYSTEM_ID: [u8; 16] = [
        0x94, 0xce, 0x86, 0xfb, 0x07, 0xff, 0x4f, 0x43, 0xad, 0xb8, 0x93, 0xd2, 0xfa, 0x96, 0x8c,
        0xa2,
    ];

    let entry = SampleEntry::Encv(EncvBox {
        visual: VisualSampleEntryFields {
            data_reference_index: VisualSampleEntryFields::DEFAULT_DATA_REFERENCE_INDEX,
            width: 320,
            height: 240,
            horizresolution: VisualSampleEntryFields::DEFAULT_HORIZRESOLUTION,
            vertresolution: VisualSampleEntryFields::DEFAULT_VERTRESOLUTION,
            frame_count: VisualSampleEntryFields::DEFAULT_FRAME_COUNT,
            compressorname: [0; 32],
            depth: VisualSampleEntryFields::DEFAULT_DEPTH,
        },
        sinf_box: SinfBox {
            frma_box: FrmaBox {
                data_format: *b"avc1",
            },
            schm_box: Some(SchmBox {
                scheme_type: *b"cenc",
                scheme_version: 0x0001_0000,
                scheme_uri: None,
            }),
            schi_box: Some(SchiBox {
                tenc_box: Some(TencBox {
                    default_is_protected: 1,
                    default_per_sample_iv_size: 8,
                    default_kid: KID,
                    default_constant_iv: None,
                    default_crypt_byte_block: None,
                    default_skip_byte_block: None,
                }),
                unknown_boxes: Vec::new(),
            }),
            unknown_boxes: Vec::new(),
        },
        unknown_boxes: Vec::new(),
    });
    let mut muxer = Fmp4SegmentMuxer::with_options(SegmentMuxerOptions {
        pssh_boxes: vec![PsshBox {
            version: 0,
            system_id: FAIRPLAY_SYSTEM_ID,
            kids: Vec::new(),
            data: b"fairplay".to_vec(),
        }],
        ..Default::default()
    })
    .expect("pssh 付きの fMP4 muxer を作成できること");
    let data = b"data";
    let sample = Sample {
        track_kind: TrackKind::Video,
        sample_entry: Some(entry),
        keyframe: true,
        timescale: NonZeroU32::new(TIMESCALE).expect("timescale は非ゼロであること"),
        duration: SAMPLE_DURATION,
        composition_time_offset: None,
        data_offset: 0,
        data_size: data.len(),
        encryption_info: Some(SampleEncryptionInfo {
            iv: vec![0; 8],
            subsamples: Vec::new(),
            kid: None,
            constant_iv: None,
        }),
    };
    let metadata = muxer
        .create_media_segment_metadata(&[sample])
        .expect("保護されたメディアセグメントを組み立てられること");
    let mut file = muxer
        .init_segment_bytes()
        .expect("保護された初期化セグメントを組み立てられること");
    file.extend_from_slice(&metadata);
    file.extend_from_slice(data);
    file
}

/// `--input-cmaf` が FairPlay の pssh を持つ保護された CMAF を拒否すること
///
/// draft-ietf-moq-cmsf-02 §5.2.1.4.3 (Certificate URL): FairPlay の certURL は REQUIRED
/// だが、入力の pssh からは得られない。入力の検証は接続前に行うため、接続先が無くても
/// 終了コード 1 で理由が表示される。
#[test]
fn input_cmaf_rejects_a_fairplay_protected_input() {
    let path = std::env::temp_dir().join(format!(
        "moq-pub-cli-cenc-{}-fairplay.mp4",
        std::process::id()
    ));
    std::fs::write(&path, fairplay_protected_cmaf()).expect("CMAF ファイルを書き込めること");
    let path_text = path
        .to_str()
        .expect("一時ファイルのパスが UTF-8 であること");
    let (code, stdout, stderr) = run_with_env(
        &[
            "--url",
            "moqt://127.0.0.1:4443#msf:moq-example--video",
            "--input-cmaf",
            path_text,
        ],
        &[("RUST_LOG", "error")],
    );
    std::fs::remove_file(&path).ok();
    assert_eq!(code, Some(1), "異常終了すること: {stdout}{stderr}");
    assert!(
        stdout.contains("FairPlay"),
        "拒否理由に FairPlay が含まれること: {stdout}{stderr}"
    );
}

/// `--input-cmaf-audio` と `--input-mp4` が併用できないこと
///
/// 排他の検査は、映像の有効・無効を前提にする `--input-mp4` の検証より先に行う。
/// そうしないと `--no-video` を指定していないのに `--no-video` のエラーになる。
#[test]
fn input_cmaf_audio_rejects_mixing_with_mp4_inputs() {
    let (code, stdout, stderr) = run_with_env(
        &[
            "--url",
            "moqt://127.0.0.1:4443#msf:moq-example--video",
            "--input-cmaf-audio",
            "audio-fmp4.mp4",
            "--input-mp4",
            "video.mp4",
        ],
        &[("RUST_LOG", "error")],
    );
    assert_eq!(code, Some(1), "異常終了すること: {stdout}{stderr}");
    let output = format!("{stdout}{stderr}");
    assert!(
        output.contains("--input-cmaf-audio and --input-mp4"),
        "併用できないことを示すこと: {output}"
    );
    assert!(
        !output.contains("--no-video"),
        "--no-video を指定していない入力で --no-video のエラーにしないこと: {output}"
    );
}
