//! publisher の CLI 引数定義とパース
//!
//! noargs でオプションを定義し、[`Config`] にまとめる。

use std::net::SocketAddr;
use std::time::Duration;

use base64ct::{Base64, Encoding};
use moq_cenc::key::ClearKey;
use shiguredo_moqt::message::common::TrackNamespace;
use shiguredo_moqt::moqt_uri::{ServerUrl, parse_url};
use shiguredo_moqt::msf::{MSF_CATALOG_TRACK_NAME, StreamMapping};
use tokio_moq::Transport;
use tokio_moq::multipath::{
    AckPathPolicy, CongestionControl, DataScheduler, ExplicitPath, InterfaceFilter, LossDetection,
    MAX_REDUNDANT_PATHS, MultipathMode, MultipathOptions, RetransmissionPolicy,
    parse_explicit_paths, parse_interface_names,
};

use crate::pipeline::{AUDIO_TRACK_NAME, SAP_TIMELINE_TRACK_NAME};

/// 映像コーデック種別
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VideoCodec {
    /// AV1 (libaom, 全プラットフォーム)
    Av1,
    /// H.264 (Apple Video Toolbox, macOS 限定)
    H264,
    /// H.265 / HEVC (Apple Video Toolbox, macOS 限定)
    H265,
    /// VP8 形式 (libvpx)
    Vp8,
    /// VP9 形式 (libvpx)
    Vp9,
}

impl VideoCodec {
    fn parse(value: &str) -> Result<Self, String> {
        match value {
            "av1" => Ok(Self::Av1),
            "h264" => Ok(Self::H264),
            "h265" => Ok(Self::H265),
            "vp8" => Ok(Self::Vp8),
            "vp9" => Ok(Self::Vp9),
            other => Err(format!(
                "unknown video codec '{other}' (expected av1, h264, h265, vp8, or vp9)"
            )),
        }
    }
}

/// 音声コーデック種別
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioCodec {
    /// Opus (libopus, 全プラットフォーム)
    Opus,
    /// AAC-LC (Apple Audio Toolbox, macOS 限定)
    Aac,
}

impl AudioCodec {
    fn parse(value: &str) -> Result<Self, String> {
        match value {
            "opus" => Ok(Self::Opus),
            "aac" => Ok(Self::Aac),
            other => Err(format!(
                "unknown audio codec '{other}' (expected opus or aac)"
            )),
        }
    }
}

/// メディアの packaging 種別 (`--packaging` の値)
///
/// draft-ietf-moq-msf-02 §5.2.4 (Packaging) と draft-ietf-moq-cmsf-02 §3.7.1
/// (CMAF packaging type) のうち、この publisher が `--packaging` で選べる値である。
/// `Locmaf` はライブ入力から LOCMAF を組み立てるときに選ぶ。`--input-cmaf` /
/// `--input-cmaf-audio` も LOCMAF を固定するが、そちらの入力とは排他であり、`--packaging`
/// の指定と併用できない。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Packaging {
    /// LOC packaging
    Loc,
    /// CMAF packaging (draft-ietf-moq-cmsf-02)
    Cmaf,
    /// ライブ入力から LOCMAF を組み立てる packaging (draft-einarsson-moq-locmaf-02)
    Locmaf,
}

impl Packaging {
    /// オプションの値を解釈する
    fn parse(value: &str) -> Result<Self, String> {
        match value {
            "loc" => Ok(Self::Loc),
            "cmaf" => Ok(Self::Cmaf),
            "locmaf" => Ok(Self::Locmaf),
            other => Err(format!(
                "unknown packaging '{other}' (expected loc, cmaf, or locmaf)"
            )),
        }
    }
}

/// 入力の DRM システム種別 (`--drm-system` の値)
///
/// FairPlay は証明書サーバーの URL (`certURL`) を必要とするため、値を追加せずに
/// `--drm-cert-url` で宣言する (draft-ietf-moq-cmsf-02 §5.2.1.4.3)。この値は入力の
/// `pssh` が示すシステムとの一致確認に使う。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DrmSystem {
    /// ClearKey
    ClearKey,
    /// Widevine
    Widevine,
}

impl DrmSystem {
    /// オプションの値を解釈する
    fn parse(value: &str) -> Result<Self, String> {
        match value {
            "clearkey" => Ok(Self::ClearKey),
            "widevine" => Ok(Self::Widevine),
            other => Err(format!(
                "unknown DRM system '{other}' (expected clearkey or widevine)"
            )),
        }
    }
}

/// CLI オプション
#[derive(Clone)]
pub struct Config {
    /// 接続先 URL
    pub url: ServerUrl,
    /// トランスポート種別
    ///
    /// `--transport` の指定、無ければ `--url` の `msf` fragment の `connection` で解決する
    /// (`tokio_moq::resolve_transport`)。
    pub transport: Transport,
    /// TLS CA 証明書パス
    ///
    /// 指定すると、その証明書だけをルートとしてサーバー証明書を検証する。省略時は OS の
    /// システムルートストアで検証する。`insecure` と同時には指定できない。
    pub cert: Option<String>,
    /// 証明書検証をスキップする (開発用)
    ///
    /// 接続時に警告ログを出す。`cert` と同時には指定できない。
    pub insecure: bool,
    /// Multipath QUIC (RFC 10069) の設定
    ///
    /// `mode` が `Off` 以外のときだけ Multipath QUIC を広告する。有効にできるのは
    /// tobi-quic のネイティブ QUIC 経路だけである。
    pub multipath: MultipathOptions,
    /// カメラデバイス ID
    pub device_id: Option<String>,
    /// 映像幅
    pub width: u32,
    /// 映像高さ
    pub height: u32,
    /// フレームレート
    pub fps: u32,
    /// ターゲットビットレート kbps
    pub bitrate: u32,
    /// 映像のキーフレーム間隔 (= Group 長) (ms)
    ///
    /// 入力フレームの Timestamp の差分がこの値に達したらキーフレームを強制し、
    /// 新しい Group を開始する。映像のキーフレーム間隔はそのまま Group 長になる
    /// (Group はキーフレームで始まる、draft-ietf-moq-loc-05 §4.2)。フレーム数で
    /// 指定すると実時間長が fps に依存するため、時間で指定する。
    /// MSF カタログの `maxGopDuration` / `maxGroupDuration` の基になる
    /// (draft-ietf-moq-msf-02 §5.2.25 / §5.2.26)。
    pub gop_duration_ms: u32,
    /// Track Namespace (draft-ietf-moq-transport-23 §8.8 表現をパースしたもの)
    pub namespace: TrackNamespace,
    /// PUBLISH_NAMESPACE で namespace を告知するか (`--no-announce-namespace`)
    ///
    /// 既定は有効である。無効にすると PUBLISH_NAMESPACE を送らず、relay から
    /// SUBSCRIBE_TRACKS を受ける経路に入らない。
    pub announce_namespace: bool,
    /// トラック名
    pub track_name: String,
    /// 実カメラを掴まず raden で疑似映像を生成するかどうか
    pub fake_capture_device: bool,
    /// 映像コーデック
    pub video_codec: VideoCodec,
    /// 映像トラックを送信するかどうか
    pub video_enabled: bool,
    /// 音声トラックを送信するかどうか
    pub audio_enabled: bool,
    /// 音声入力デバイス ID
    pub audio_device_id: Option<String>,
    /// 音声コーデック
    pub audio_codec: AudioCodec,
    /// 音声ターゲットビットレート kbps
    pub audio_bitrate: u32,
    /// 音声トラックを datagram で送るかどうか
    ///
    /// 既定は真である (draft-ietf-moq-loc-05 §4.1 (Application with one audio track) は
    /// 1 audio frame = 1 Object = 1 Group と定める)。datagram は再送されないため、遅れた
    /// 音声を届けるより落とす方が A/V のずれを残さない。映像は 1 group = 1 unidirectional
    /// stream で送る (§4.2)。`--audio-subgroup` で subgroup 配送へ切り替える。
    pub audio_datagram: bool,
    /// 音声 Object を 1 つにつき何回 datagram で送るか (1〜3)
    ///
    /// datagram は再送されない (RFC 9221 §3) ため、n 回送るとすべての copy が落ちる確率が
    /// 損失率の n 乗になる。損失の無い経路では品質が変わらない代わりに、音声の帯域と
    /// datagram の数が n 倍になる。4 以上は帯域を無駄にし、0 は音が届かないため 1〜3 に
    /// 限る。subgroup 配送 (`--audio-subgroup`) は Data Stream が再送されるため使わない。
    pub audio_redundancy: u8,
    /// object datagram の上限サイズ (bytes)
    ///
    /// 1 つの QUIC パケットに収まる必要があるため (draft-ietf-moq-loc-05 §4.1)、
    /// 上限を超える object は送らずに対処法を示すエラーにする。
    pub datagram_max_size: usize,
    /// MSF カタログのターゲットレイテンシ (ms)
    ///
    /// 受信側が符号化時刻からどれだけ遅らせて表示するかを示す
    /// (draft-ietf-moq-msf-02 §5.2.9)。音声と映像で同じ値を使う。
    pub target_latency_ms: u32,
    /// publish した Object を保持する時間窓 (ms)
    ///
    /// 保持した Object は subscriber の FETCH で配る
    /// (draft-ietf-moq-transport-23 §3.2 (Fetch))。同じ値を Track Property の
    /// `MAX_CACHE_DURATION` (draft-ietf-moq-transport-23 §10.3) として映像 / 音声の
    /// PUBLISH と SUBSCRIBE_OK で告知する。
    pub cache_duration_ms: u64,
    /// MP4 ファイルの映像トラックをパススルー配信する入力パス
    pub input_mp4: Option<String>,
    /// MP4 ファイルを再エンコードして配信する入力パス
    pub input_mp4_reencode: Option<String>,
    /// fMP4 (CMAF) ファイルを LOCMAF packaging で配信する入力パス
    ///
    /// 1 つの fMP4 ファイルを先頭から走査し、ftyp + moov を CMAF Header、`styp` で区切られる
    /// 各区間を CMAF segment として読む。映像 track だけを扱い、音声は配信しない。
    pub input_cmaf: Option<String>,
    /// fMP4 (CMAF) ファイルの音声トラックを LOCMAF packaging で配信する入力パス
    ///
    /// 1 つの fMP4 ファイルを先頭から走査し、ftyp + moov を CMAF Header、`styp` で区切られる
    /// 各区間を CMAF segment として読む。draft-einarsson-moq-locmaf-02 §4.1 は moov の trak を 1 つに制限する
    /// ため、映像と音声は track ごとにファイルを分けて渡す。
    pub input_cmaf_audio: Option<String>,
    /// 入力 CMAF の DRM システム (`--drm-system`)
    ///
    /// ClearKey は pssh を省略した入力を `tenc.default_kid` から合成できるため、pssh が
    /// 無い入力を ClearKey として扱うときだけ明示する。Widevine は入力の pssh を必須とし、
    /// この値は選択したシステムの pssh が入力にあることの確認に使う。
    pub drm_system: Option<DrmSystem>,
    /// カタログの `drmSystem.laURL` に載せるライセンスサーバーの URL (`--drm-la-url`)
    ///
    /// 値はカタログとして全購読者に配信される。認証トークンなどを含む URL を指定しないこと。
    /// ログとエラーメッセージには値を出さない。
    pub drm_la_url: Option<String>,
    /// カタログの `drmSystem.certURL` に載せる FairPlay の証明書サーバーの URL
    /// (`--drm-cert-url`)
    ///
    /// draft-ietf-moq-cmsf-02 §5.2.1.4.3 は、サーバー証明書を要求する DRM システムの
    /// `certURL` を REQUIRED とする。moq-pub はこの値を FairPlay の entry にだけ載せ、
    /// 映像 track に適用する。値はカタログとして全購読者に配信されるため、認証トークン
    /// などを含む URL を指定しないこと。ログとエラーメッセージには値を出さない。
    pub drm_cert_url: Option<String>,
    /// ClearKey で LOCMAF / cmaf を暗号化する鍵 (`--clear-key`)
    ///
    /// 開発用途に限る。鍵は argv に残るため、ログとエラーメッセージには出さない。
    pub clear_key: Option<ClearKey>,
    /// cmaf の Event Message box の `scheme_id_uri` (`--emsg-scheme-uri`)
    ///
    /// 指定したときだけ cmaf 映像のキーフレーム Object に Event Message box を載せ、
    /// カタログの映像 track の `emsg` に宣言する。
    pub emsg_scheme_uri: Option<String>,
    /// Event Message box の `value` (`--emsg-value`)
    ///
    /// `--emsg-scheme-uri` 指定時だけ指定できる。省略時は box の value を空文字列にし、
    /// カタログの `emsg` の value を `None` (任意の value に一致) にする。
    pub emsg_value: Option<String>,
    /// Event Message box の `message_data` (`--emsg-data-base64` を decode した値)
    ///
    /// 省略時は空。Base64 の解釈は CLI で行い、不正な値はログとエラーメッセージに出さずに
    /// 拒否する。
    pub emsg_data: Vec<u8>,
    /// cmaf 映像の SAP Type timeline track を発行するか (`--sap-timeline`)
    ///
    /// 指定すると cmaf 映像と同じ namespace に `packaging: "eventtimeline"`、
    /// `eventType: "org.ietf.moq.cmsf.sap"`、`depends: [映像 track 名]` の track を追加し、
    /// 映像の各 Object に対応する SAP Type timeline Object を配信する。
    pub sap_timeline: bool,
    /// loc / cmaf packaging の Object を MOQT Stream へ割り当てるモード
    ///
    /// draft-ietf-moq-msf-02 §4.1.1 (LOC to MOQT Stream mapping) と
    /// draft-ietf-moq-cmsf-02 §3.5 (Stream mapping): `group` は 1 Group を 1 Subgroup に
    /// まとめ、`object` は 1 Object ごとに 1 Subgroup を開く。映像トラックのカタログ
    /// `packagingMetadata` に `streamMapping` として載せる (MSF-02 §5.2.5 / CMSF-02 §3.7.3)。
    pub stream_mapping: StreamMapping,
    /// メディアの packaging 種別
    ///
    /// `--packaging` の指定、無ければ `loc` である。`cmaf` では Object に 1 sample 分の
    /// CMAF chunk (moof + mdat) を載せ、カタログに init segment を inline の
    /// initDataList entry として載せる (draft-ietf-moq-cmsf-02 §3.1 / §3.3)。`locmaf` では
    /// 同じ 1 sample を LOCMAF の Object として載せ、CMAF Header をカタログの
    /// initDataList に載せる (draft-einarsson-moq-locmaf-02 §5)。
    pub packaging: Packaging,
}

/// `--datagram-max-size` の既定値 (bytes)
///
/// RFC 9000 §14 (Datagram Size) は、経路が最低限支える datagram サイズを 1200 bytes
/// (QUIC パケットヘッダと AEAD タグを含む UDP payload) と定める。判定するのは MOQT の
/// OBJECT_DATAGRAM (ヘッダ + Properties + payload) の長さであり、QUIC のパケットヘッダと
/// packet number、AEAD タグ、DATAGRAM frame の type / Length は含まれないため、その分の
/// 余裕を引いた値を既定にする。
pub(crate) const DEFAULT_DATAGRAM_MAX_SIZE: usize = 1160;

/// `--target-latency` の既定値 (ms)
///
/// live 配信の example としての値。音声と映像で同じ値を使うため、カタログの
/// `targetLatency` にも同じ値を載せる (draft-ietf-moq-msf-02 §5.2.9)。
pub(crate) const DEFAULT_TARGET_LATENCY_MS: u32 = 200;

/// `--gop-duration` の既定値 (ms)
///
/// 映像のキーフレーム間隔 (= Group 長) の既定値。フレーム数で指定していた頃の
/// 既定 (30 fps × 60 フレーム) と同じ実時間長にする。
pub(crate) const DEFAULT_GOP_DURATION_MS: u32 = 2_000;

/// `--cache-duration` の既定値 (ms)
///
/// publish した Object を保持して FETCH で配れる時間である。subscriber が配信の途中で
/// 参加したときに、直近のキーフレームまで遡れる長さとして 5 秒にする。Group 長の既定
/// (`DEFAULT_GOP_DURATION_MS`) より長くないと、現在の Group を保持できない。
pub(crate) const DEFAULT_CACHE_DURATION_MS: u64 = 5_000;

/// `--audio-redundancy` の既定値 (回)
///
/// datagram は再送されない (RFC 9221 §3) ため、損失のある経路では同じ Object を複数回
/// 送ると届く確率が上がる。既定は 1 回であり、冗長化するかどうかは利用者が選ぶ。
pub(crate) const DEFAULT_AUDIO_REDUNDANCY: u8 = 1;

/// ユーザーが明示的に指定したオプションかどうかを判定する
///
/// noargs の `Opt::is_present()` は `default()` で埋めた値でも true を返すため、
/// コマンドライン引数または環境変数で指定された (`Long` / `Short` / `Env`) 場合だけを
/// 明示指定として扱う。
fn is_explicit(opt: &noargs::Opt) -> bool {
    matches!(
        opt,
        noargs::Opt::Long { .. } | noargs::Opt::Short { .. } | noargs::Opt::Env { .. }
    )
}

/// u32 のオプションを取り出し、明示指定されたかどうかも返す
fn take_u32(
    args: &mut noargs::RawArgs,
    name: &'static str,
    ty: &'static str,
    doc: &'static str,
    default: &'static str,
) -> noargs::Result<(u32, bool)> {
    let opt = noargs::opt(name)
        .ty(ty)
        .doc(doc)
        .default(default)
        .take(args);
    let explicit = is_explicit(&opt);
    Ok((opt.then(|o| o.value().parse::<u32>())?, explicit))
}

/// コマンドライン引数を解釈して [`Config`] を返す
///
/// ヘルプ表示やバージョン表示では `None` を返す。
pub fn parse() -> noargs::Result<Option<Config>> {
    parse_from(noargs::raw_args())
}

/// オプションの配列から設定を組み立てる
///
/// プログラム名は含めない (`--url` などのオプションだけを渡す)。コマンドライン以外
/// (E2E テストや組み込み用途) から同じオプションで設定を作るときに使う。
pub fn parse_args(args: &[&str]) -> noargs::Result<Option<Config>> {
    let mut argv = vec![env!("CARGO_PKG_NAME").to_string()];
    argv.extend(args.iter().map(|arg| (*arg).to_string()));
    parse_from(noargs::RawArgs::new(argv.into_iter()))
}

/// 生の引数から設定をパースする
///
/// `--version` / `--help` の場合は `Ok(None)` を返す。
fn parse_from(mut args: noargs::RawArgs) -> noargs::Result<Option<Config>> {
    args.metadata_mut().app_name = env!("CARGO_PKG_NAME");
    args.metadata_mut().app_description = env!("CARGO_PKG_DESCRIPTION");

    if noargs::VERSION_FLAG.take(&mut args).is_present() {
        println!("{} {}", env!("CARGO_PKG_NAME"), env!("CARGO_PKG_VERSION"));
        return Ok(None);
    }
    noargs::HELP_FLAG.take_help(&mut args);

    let url_value: String = noargs::opt("url")
        .ty("URL")
        .doc("Server URL (moqt://host[:port]/path; '#msf:ns--track&cat=BASE64' sends a C4M token in SETUP)")
        // 必須オプションは help モードでも Opt::None になり `then()` が MissingOpt を返すため、
        // ヘルプ表示のための例を与えて help モードでも先へ進めるようにする (通常の実行では
        // 例は使われず、`--url` の省略は従来どおり MissingOpt になる)
        .example("moqt://relay.example.com:4433/app#msf:moq-example--video")
        .take(&mut args)
        .then(|o| Ok::<_, std::convert::Infallible>(o.value().to_string()))?;
    // noargs の InvalidOpt はオプションの生値を表示するため、URL の検証エラーは
    // Error::other で返し、query / fragment の認可トークンを標準エラーへ反射させない
    if url_value.is_empty() {
        return Err(noargs::Error::other(&args, "--url is required"));
    }
    let url: ServerUrl =
        parse_url(&url_value).map_err(|e| noargs::Error::other(&args, format!("--url: {e}")))?;

    // `--transport` が省略された場合は `--url` の msf fragment の `connection` を使う
    // (draft-ietf-moq-msf-02 §11.1.1)。解決の規則は `tokio_moq::resolve_transport` を参照
    let transport_doc: &'static str = "Transport (quic | wt-h3 | wt-h2 | qmux | auto; qmux (QMux over TCP+TLS) is \
         experimental; wt-h2 depends on relay support for WT_RESET_STREAM capsules). \
         auto races the available routes with Happy Eyeballs v3 \
         (draft-ietf-happy-happyeyeballs-v3); with 'connection=q' only native QUIC is \
         raced, and with 'connection=wt' the available WebTransport routes are raced. If --transport is \
         omitted, uses the 'connection' parameter of the --url MSF fragment (q: native \
         QUIC, wt: WebTransport over HTTP/3, or wt-h2 with --transport wt-h2 for \
         HTTP/2); otherwise defaults to quic. A conflicting --transport, or \
         'connection=q' with 'connection=wt', is an error";
    let transport_opt: Option<Transport> = noargs::opt("transport")
        .ty("TYPE")
        .doc(transport_doc)
        .take(&mut args)
        .present_and_then(|o| Transport::parse(o.value()))?;
    let transport = tokio_moq::resolve_transport(transport_opt, &url)
        .map_err(|e| noargs::Error::other(&args, e))?;

    let cert: Option<String> = noargs::opt("cert")
        .ty("PATH")
        .doc("TLS CA certificate path (default: the OS system root store)")
        .take(&mut args)
        .present_and_then(|o| Ok::<_, std::convert::Infallible>(o.value().to_string()))?;
    let insecure: bool = noargs::flag("insecure")
        .doc("Skip TLS certificate verification (development only; cannot be used with --cert)")
        .take(&mut args)
        .is_present();
    if cert.is_some() && insecure {
        return Err(noargs::Error::other(
            &args,
            "--cert and --insecure cannot be used together (specify either a CA certificate or insecure mode)",
        ));
    }

    // Multipath QUIC (RFC 10069) は tobi-quic のネイティブ QUIC 経路だけで使える。
    // 既定は無効であり、--multipath を指定したときだけ有効にする。
    let multipath_mode: MultipathMode = noargs::opt("multipath")
        .ty("MODE")
        .doc("Multipath QUIC mode (off | handover | aggregate | backup; default off; aggregate defaults to WeightedRoundRobin with BBRv3; requires native QUIC)")
        .default("off")
        .take(&mut args)
        .then(|o| MultipathMode::parse(o.value()))?;
    let multipath_bind: Option<SocketAddr> = noargs::opt("multipath-bind")
        .ty("ADDR")
        .doc("Bind the initial QUIC socket to this local address (requires --multipath; e.g. 192.0.2.10:0)")
        .take(&mut args)
        .present_and_then(|o| {
            o.value().parse().map_err(|_| {
                format!(
                    "--multipath-bind must be a socket address: {}",
                    o.value()
                )
            })
        })?;
    let multipath_data_scheduler: Option<DataScheduler> = noargs::opt("multipath-data-scheduler")
        .ty("SCHEDULER")
        .doc("Override the Multipath QUIC scheduler for new data (min-rtt | min-completion-time | blest-like | round-robin | rate-aware | weighted-round-robin | weighted-round-robin-delivery-rate | blest | redundant; requires enabled --multipath)")
        .take(&mut args)
        .present_and_then(|o| DataScheduler::parse(o.value()))?;
    let multipath_redundant_paths: Option<u8> = noargs::opt("multipath-redundant-paths")
        .ty("N")
        .doc("Number of paths used by the redundant data scheduler (1-8, default 2; requires --multipath-data-scheduler redundant)")
        .take(&mut args)
        .present_and_then(|o| {
            let value: u8 = o.value().parse().map_err(|_| {
                format!(
                    "--multipath-redundant-paths must be an integer: {}",
                    o.value()
                )
            })?;
            if !(1..=MAX_REDUNDANT_PATHS).contains(&value) {
                return Err(format!(
                    "--multipath-redundant-paths must be between 1 and {MAX_REDUNDANT_PATHS}"
                ));
            }
            Ok(value)
        })?;
    let multipath_ack_path: Option<AckPathPolicy> = noargs::opt("multipath-ack-path")
        .ty("POLICY")
        .doc("Override the Multipath QUIC ACK path policy (shortest-path | same-path | sticky; requires enabled --multipath)")
        .take(&mut args)
        .present_and_then(|o| AckPathPolicy::parse(o.value()))?;
    let multipath_retransmission: Option<RetransmissionPolicy> = noargs::opt("multipath-retransmission")
        .ty("POLICY")
        .doc("Override the Multipath QUIC retransmission path policy (same-path-then-cross-path | cross-path-immediate | earliest-recovery-path | selective-duplicate; requires enabled --multipath)")
        .take(&mut args)
        .present_and_then(|o| RetransmissionPolicy::parse(o.value()))?;
    let multipath_loss_detection: Option<LossDetection> = noargs::opt("multipath-loss-detection")
        .ty("MODE")
        .doc("Multipath QUIC packet loss detection (tolerant | rfc9002; default: tolerant; requires enabled --multipath)")
        .take(&mut args)
        .present_and_then(|o| LossDetection::parse(o.value()))?;
    let multipath_congestion_control: Option<CongestionControl> =
        noargs::opt("multipath-congestion-control")
            .ty("ALGORITHM")
            .doc("Override the Multipath QUIC congestion control (newreno | cubic | bbrv2 | bbrv3 | cuback | balm | lia; requires enabled --multipath)")
            .take(&mut args)
            .present_and_then(|o| CongestionControl::parse(o.value()))?;
    let multipath_interface: Option<Vec<String>> = noargs::opt("multipath-interface")
        .ty("NAMES")
        .doc("Comma-separated network interface names to use for automatic multipath path management (default: all interfaces)")
        .take(&mut args)
        .present_and_then(|o| parse_interface_names(o.value()))?;
    let multipath_interface_deny: Option<Vec<String>> = noargs::opt("multipath-interface-deny")
        .ty("NAMES")
        .doc("Comma-separated network interface names to exclude from automatic multipath path management")
        .take(&mut args)
        .present_and_then(|o| parse_interface_names(o.value()))?;
    if multipath_interface.is_some() && multipath_interface_deny.is_some() {
        return Err(noargs::Error::other(
            &args,
            "--multipath-interface and --multipath-interface-deny cannot be used together",
        ));
    }
    let multipath_max_paths: Option<usize> = noargs::opt("multipath-max-paths")
        .ty("N")
        .doc(
            "Maximum number of active multipath paths including the initial path (1-64, default 2)",
        )
        .take(&mut args)
        .present_and_then(|o| {
            let value: usize = o
                .value()
                .parse()
                .map_err(|_| format!("--multipath-max-paths must be an integer: {}", o.value()))?;
            if !(1..=64).contains(&value) {
                return Err("--multipath-max-paths must be between 1 and 64".to_string());
            }
            Ok(value)
        })?;
    let multipath_initial_max_path_id: Option<u32> =
        noargs::opt("multipath-initial-max-path-id")
            .ty("ID")
            .doc("Maximum Path ID advertised to the peer (1-64; default: max(4, max_paths - 1 + explicit paths); requires enabled --multipath)")
            .take(&mut args)
            .present_and_then(|o| {
                let value: u32 = o.value().parse().map_err(|_| {
                    format!(
                        "--multipath-initial-max-path-id must be an integer: {}",
                        o.value()
                    )
                })?;
                if !(1..=64).contains(&value) {
                    return Err(
                        "--multipath-initial-max-path-id must be between 1 and 64".to_string()
                    );
                }
                Ok(value)
            })?;
    let multipath_max_concurrent_validations: Option<usize> =
        noargs::opt("multipath-max-concurrent-validations")
            .ty("N")
            .doc("Maximum number of concurrent multipath path validations (default 4, greater than zero; requires enabled --multipath)")
            .take(&mut args)
            .present_and_then(|o| {
                let value: usize = o.value().parse().map_err(|_| {
                    format!(
                        "--multipath-max-concurrent-validations must be an integer: {}",
                        o.value()
                    )
                })?;
                if value == 0 {
                    return Err(
                        "--multipath-max-concurrent-validations must be greater than zero"
                            .to_string(),
                    );
                }
                Ok(value)
            })?;
    let multipath_network_monitor_ms: Option<u64> = noargs::opt("multipath-network-monitor-ms")
        .ty("MS")
        .doc("Poll the network interfaces every MS milliseconds and open or close multipath paths automatically (requires --multipath)")
        .take(&mut args)
        .present_and_then(|o| {
            let value: u64 = o.value().parse().map_err(|_| {
                format!(
                    "--multipath-network-monitor-ms must be an integer: {}",
                    o.value()
                )
            })?;
            if value == 0 {
                return Err(
                    "--multipath-network-monitor-ms must be greater than zero".to_string()
                );
            }
            Ok(value)
        })?;
    let multipath_keep_alive_ms: Option<u64> = noargs::opt("multipath-keep-alive-ms")
        .ty("MS")
        .doc("Send keep-alives on multipath standby paths every MS milliseconds (requires --multipath)")
        .take(&mut args)
        .present_and_then(|o| {
            let value: u64 = o.value().parse().map_err(|_| {
                format!(
                    "--multipath-keep-alive-ms must be an integer: {}",
                    o.value()
                )
            })?;
            if value == 0 {
                return Err("--multipath-keep-alive-ms must be greater than zero".to_string());
            }
            Ok(value)
        })?;
    let multipath_open_path: Option<Vec<ExplicitPath>> = noargs::opt("multipath-open-path")
        .ty("PATHS")
        .doc("Comma-separated explicit additional paths to open after connecting (LOCAL or LOCAL=REMOTE; IPv6 addresses require brackets; requires --multipath)")
        .take(&mut args)
        .present_and_then(|o| parse_explicit_paths(o.value()))?;
    let multipath_stats_ms: Option<u64> = noargs::opt("multipath-stats-ms")
        .ty("MS")
        .doc("Log per-path multipath statistics every MS milliseconds (requires --multipath)")
        .take(&mut args)
        .present_and_then(|o| {
            let value: u64 = o
                .value()
                .parse()
                .map_err(|_| format!("--multipath-stats-ms must be an integer: {}", o.value()))?;
            if value == 0 {
                return Err("--multipath-stats-ms must be greater than zero".to_string());
            }
            Ok(value)
        })?;
    if !multipath_mode.is_enabled()
        && (multipath_bind.is_some()
            || multipath_interface.is_some()
            || multipath_interface_deny.is_some()
            || multipath_max_paths.is_some()
            || multipath_initial_max_path_id.is_some()
            || multipath_max_concurrent_validations.is_some()
            || multipath_network_monitor_ms.is_some()
            || multipath_keep_alive_ms.is_some()
            || multipath_open_path.is_some()
            || multipath_stats_ms.is_some()
            || multipath_data_scheduler.is_some()
            || multipath_redundant_paths.is_some()
            || multipath_ack_path.is_some()
            || multipath_retransmission.is_some()
            || multipath_loss_detection.is_some()
            || multipath_congestion_control.is_some())
    {
        return Err(noargs::Error::other(
            &args,
            "multipath options require --multipath <handover|aggregate|backup>",
        ));
    }
    let multipath_data_scheduler = match (multipath_data_scheduler, multipath_redundant_paths) {
        (Some(DataScheduler::Redundant { .. }), Some(max_paths)) => {
            Some(DataScheduler::Redundant { max_paths })
        }
        (Some(scheduler), None) => Some(scheduler),
        (None, None) => None,
        (None, Some(_)) | (Some(_), Some(_)) => {
            return Err(noargs::Error::other(
                &args,
                "--multipath-redundant-paths requires --multipath-data-scheduler redundant",
            ));
        }
    };
    let interface_filter = match (multipath_interface, multipath_interface_deny) {
        (Some(names), None) => InterfaceFilter::Allow(names),
        (None, Some(names)) => InterfaceFilter::Deny(names),
        (None, None) => InterfaceFilter::All,
        (Some(_), Some(_)) => {
            return Err(noargs::Error::other(
                &args,
                "--multipath-interface and --multipath-interface-deny cannot be used together",
            ));
        }
    };
    // 自動開設は初期パスを含めて max_paths 本まで行われるため、追加の Path ID は
    // max_paths - 1 本あればよい。明示パスはそれとは別に開かれるので、両方を
    // 合わせた本数を Path ID の下限にする。既定では従来の下限 4 も維持する。
    let max_paths = multipath_max_paths.unwrap_or(2);
    let explicit_paths = multipath_open_path.unwrap_or_default();
    let required_path_id_limit = u32::try_from(
        max_paths
            .saturating_sub(1)
            .saturating_add(explicit_paths.len()),
    )
    .unwrap_or(u32::MAX);
    let initial_max_path_id = match multipath_initial_max_path_id {
        Some(value) if required_path_id_limit <= 64 && value < required_path_id_limit => {
            return Err(noargs::Error::other(
                &args,
                format!(
                    "--multipath-initial-max-path-id must be at least {required_path_id_limit} for --multipath-max-paths {max_paths} and {} explicit paths",
                    explicit_paths.len()
                ),
            ));
        }
        Some(value) => value,
        None => required_path_id_limit.max(4),
    };
    let multipath = MultipathOptions {
        mode: multipath_mode,
        local_bind: multipath_bind,
        interface_filter,
        max_paths,
        initial_max_path_id,
        max_concurrent_validations: multipath_max_concurrent_validations.unwrap_or(4),
        network_monitor_interval: multipath_network_monitor_ms.map(Duration::from_millis),
        keep_alive_interval: multipath_keep_alive_ms.map(Duration::from_millis),
        data_scheduler: multipath_data_scheduler,
        ack_path: multipath_ack_path,
        retransmission: multipath_retransmission,
        loss_detection: multipath_loss_detection,
        congestion_control: multipath_congestion_control,
        explicit_paths,
        stats_interval: multipath_stats_ms.map(Duration::from_millis),
    };
    if multipath.mode.is_enabled() {
        if let Some(reason) = tokio_moq::multipath_unavailable_reason() {
            return Err(noargs::Error::other(&args, reason));
        }
        if transport != Transport::Quic {
            return Err(noargs::Error::other(
                &args,
                "multipath QUIC requires --transport quic (it is not available for WebTransport or QMux)",
            ));
        }
        multipath
            .validate()
            .map_err(|e| noargs::Error::other(&args, e))?;
    }

    let device_id: Option<String> = noargs::opt("device-id")
        .ty("ID")
        .doc("Camera device ID")
        .take(&mut args)
        .present_and_then(|o| Ok::<_, std::convert::Infallible>(o.value().to_string()))?;

    let (width, width_explicit) = take_u32(&mut args, "width", "PX", "Video width", "1280")?;

    let (height, height_explicit) = take_u32(&mut args, "height", "PX", "Video height", "720")?;

    let (fps, fps_explicit) = take_u32(&mut args, "fps", "FPS", "Frame rate", "30")?;

    let (bitrate, bitrate_explicit) = take_u32(
        &mut args,
        "bitrate",
        "KBPS",
        "Target bitrate in kbps",
        "2000",
    )?;

    // `.default()` は `&'static str` しか取れないため、`DEFAULT_GOP_DURATION_MS` と
    // 一致する値を文字列で渡す (一致は単体テストで固定する)
    let gop_duration_opt = noargs::opt("gop-duration")
        .ty("MS")
        .doc(
            "Video keyframe interval in milliseconds. A Group starts with a keyframe, so this is \
             also the Group duration. A keyframe is forced when this interval elapses on the \
             input timestamps, so the interval does not depend on fps. Ignored when --input-mp4 \
             is set (groups start at the keyframes in the MP4)",
        )
        .default("2000")
        .take(&mut args);
    let gop_duration_explicit = is_explicit(&gop_duration_opt);
    let gop_duration_ms = gop_duration_opt.then(|o| {
        let value = o.value();
        let ms = value
            .parse::<u32>()
            .map_err(|_| format!("invalid --gop-duration: {value}"))?;
        // 0 ms は Group 長として意味を持たず (毎フレームがキーフレームになる)、
        // エンコーダへ渡すフレーム数の安全弁も 0 フレームになってしまうため拒否する
        if ms == 0 {
            return Err(format!(
                "--gop-duration must be 1 or more milliseconds (default {}): {value}",
                DEFAULT_GOP_DURATION_MS
            ));
        }
        Ok(ms)
    })?;

    // `--namespace` は省略可能で、省略した場合は `--url` の msf fragment
    // (draft-ietf-moq-msf-02 §11.1 (URL construction and interpretation)) の
    // track-identifier が示す namespace を使う。どちらにも無い場合はエラーになる。
    let namespace_opt = noargs::opt("namespace")
        .ty("NS")
        .doc("Track namespace (draft-ietf-moq-transport-23 §8.8 form; '-' separates namespace fields, e.g. moq-example). Defaults to the namespace of the MSF fragment in --url")
        // `.example()` を与えない。noargs は例を持つオプションを必須として Usage に
        // 表示するため、省略可能な --namespace に例を与えると必須に見えてしまう。
        // help モードでは --url の例の MSF fragment から namespace を解決する。
        .take(&mut args);
    let namespace_value: Option<String> = namespace_opt
        .present_and_then(|o| Ok::<_, std::convert::Infallible>(o.value().to_string()))?;
    let namespace: TrackNamespace = tokio_moq::resolve_namespace(namespace_value.as_deref(), &url)
        .map_err(|e| noargs::Error::other(&args, e))?;

    let track_name: String = noargs::opt("track-name")
        .ty("NAME")
        .doc("Track name")
        .default("video")
        .take(&mut args)
        .then(|o| Ok::<_, std::convert::Infallible>(o.value().to_string()))?;

    let fake_capture_device: bool = noargs::flag("fake-capture-device")
        .doc("Use raden-generated synthetic video and 440 Hz sine wave audio instead of real devices")
        .take(&mut args)
        .is_present();

    let video_codec_opt = noargs::opt("video-codec")
        .ty("CODEC")
        .doc("Video codec (av1 | h264 | h265 | vp8 | vp9). h264/h265 require macOS")
        .default("av1")
        .take(&mut args);
    let video_codec_explicit = is_explicit(&video_codec_opt);
    let video_codec: VideoCodec = video_codec_opt.then(|o| VideoCodec::parse(o.value()))?;

    let no_video: bool = noargs::flag("no-video")
        .doc("Disable video track publication")
        .take(&mut args)
        .is_present();

    let no_audio: bool = noargs::flag("no-audio")
        .doc("Disable audio track publication")
        .take(&mut args)
        .is_present();

    let sap_timeline: bool = noargs::flag("sap-timeline")
        .doc(
            "Publish a SAP Type timeline track for the cmaf video track (requires --packaging cmaf)",
        )
        .take(&mut args)
        .is_present();

    let no_announce_namespace: bool = noargs::flag("no-announce-namespace")
        .doc("Disable PUBLISH_NAMESPACE announcement after publishing tracks")
        .take(&mut args)
        .is_present();

    let audio_device_id: Option<String> = noargs::opt("audio-device-id")
        .ty("ID")
        .doc("Audio input device ID")
        .take(&mut args)
        .present_and_then(|o| Ok::<_, std::convert::Infallible>(o.value().to_string()))?;

    let (audio_bitrate, audio_bitrate_explicit) = take_u32(
        &mut args,
        "audio-bitrate",
        "KBPS",
        "Audio target bitrate in kbps",
        "64",
    )?;

    let audio_codec_opt = noargs::opt("audio-codec")
        .ty("CODEC")
        .doc("Audio codec (opus | aac). aac requires macOS")
        .default("opus")
        .take(&mut args);
    let audio_codec_explicit = is_explicit(&audio_codec_opt);
    let audio_codec: AudioCodec = audio_codec_opt.then(|o| AudioCodec::parse(o.value()))?;

    // `.default()` は `&'static str` しか取れないため、`DEFAULT_DATAGRAM_MAX_SIZE` と
    // 一致する値を文字列で渡す (一致は単体テストで固定する)
    let datagram_max_size_opt = noargs::opt("datagram-max-size")
        .ty("BYTES")
        .doc("Maximum size of an object datagram in bytes")
        .default("1160")
        .take(&mut args);
    let datagram_max_size_explicit = is_explicit(&datagram_max_size_opt);
    let datagram_max_size = datagram_max_size_opt.then(|o| {
        let value = o.value();
        let size = value
            .parse::<usize>()
            .map_err(|_| format!("invalid --datagram-max-size: {value}"))?;
        // 上限は datagram frame の最大値 (RFC 9221 §3 の max_datagram_frame_size と同じ 65535) で足りる
        if !(1..=65535).contains(&size) {
            return Err(format!(
                "--datagram-max-size must be between 1 and 65535 (default {}): {value}",
                DEFAULT_DATAGRAM_MAX_SIZE
            ));
        }
        Ok(size)
    })?;

    // 音声は OBJECT_DATAGRAM 配送が既定である。`--audio-subgroup` で subgroup 配送へ
    // 切り替える
    let audio_subgroup: bool = noargs::flag("audio-subgroup")
        .doc("Use subgroup streams for the audio track instead of datagrams")
        .take(&mut args)
        .is_present();

    // `.default()` は `&'static str` しか取れないため、`DEFAULT_AUDIO_REDUNDANCY` と
    // 一致する値を文字列で渡す (一致は単体テストで固定する)
    let audio_redundancy_opt = noargs::opt("audio-redundancy")
        .ty("N")
        .doc(
            "Number of copies of each audio object sent as datagrams (1-3). Ignored with \
             --audio-subgroup, which uses subgroup streams",
        )
        .default("1")
        .take(&mut args);
    let audio_redundancy_explicit = is_explicit(&audio_redundancy_opt);
    let audio_redundancy = audio_redundancy_opt.then(|o| {
        let value = o.value();
        let count = value
            .parse::<u8>()
            .map_err(|_| format!("invalid --audio-redundancy: {value}"))?;
        // 0 は音が届かず、4 以上は音声の帯域を無駄にする
        if !(1..=3).contains(&count) {
            return Err(format!(
                "--audio-redundancy must be between 1 and 3 (default {}): {value}",
                DEFAULT_AUDIO_REDUNDANCY
            ));
        }
        Ok(count)
    })?;

    // `.default()` は `&'static str` しか取れないため、`DEFAULT_TARGET_LATENCY_MS` と
    // 一致する値を文字列で渡す (一致は単体テストで固定する)
    let target_latency_opt = noargs::opt("target-latency")
        .ty("MS")
        .doc("Target latency in milliseconds for the catalog")
        .default("200")
        .take(&mut args);
    let target_latency_ms = target_latency_opt.then(|o| {
        let value = o.value();
        value.parse::<u32>().map_err(|_| {
            format!(
                "--target-latency must be a non-negative integer in milliseconds (default {}): {value}",
                DEFAULT_TARGET_LATENCY_MS
            )
        })
    })?;

    // `.default()` は `&'static str` しか取れないため、`DEFAULT_CACHE_DURATION_MS` と
    // 一致する値を文字列で渡す (一致は単体テストで固定する)
    let cache_duration_opt = noargs::opt("cache-duration")
        .ty("MS")
        .doc(
            "Duration in milliseconds that published objects are retained and can be served by \
             FETCH. The same value is announced as the MAX_CACHE_DURATION track property",
        )
        .default("5000")
        .take(&mut args);
    let cache_duration_ms = cache_duration_opt.then(|o| {
        let value = o.value();
        value.parse::<u64>().map_err(|_| {
            format!(
                "--cache-duration must be a non-negative integer in milliseconds (default {}): {value}",
                DEFAULT_CACHE_DURATION_MS
            )
        })
    })?;

    let input_mp4: Option<String> = noargs::opt("input-mp4")
        .ty("PATH")
        .doc("Publish the video track of an MP4 file without re-encoding (audio is not published)")
        .take(&mut args)
        .present_and_then(|o| Ok::<_, std::convert::Infallible>(o.value().to_string()))?;

    let input_mp4_reencode: Option<String> = noargs::opt("input-mp4-reencode")
        .ty("PATH")
        .doc("Decode and re-encode the video and audio tracks of an MP4 file")
        .take(&mut args)
        .present_and_then(|o| Ok::<_, std::convert::Infallible>(o.value().to_string()))?;

    let input_cmaf: Option<String> = noargs::opt("input-cmaf")
        .ty("PATH")
        .doc(
            "Publish the video track of a fragmented MP4 (CMAF) file as LOCMAF packaging \
             without re-encoding (audio is not published)",
        )
        .take(&mut args)
        .present_and_then(|o| Ok::<_, std::convert::Infallible>(o.value().to_string()))?;

    let input_cmaf_audio: Option<String> = noargs::opt("input-cmaf-audio")
        .ty("PATH")
        .doc(
            "Publish the audio track of a fragmented MP4 (CMAF) file as LOCMAF packaging \
             without re-encoding. The file must contain a single audio trak (Opus, mp4a, or a \
             protected enca whose frma is Opus or mp4a); \
             with --input-cmaf, video and audio are read from separate files",
        )
        .take(&mut args)
        .present_and_then(|o| Ok::<_, std::convert::Infallible>(o.value().to_string()))?;

    let drm_system: Option<DrmSystem> = noargs::opt("drm-system")
        .ty("SYSTEM")
        .doc(
            "DRM system of the protected CMAF input (clearkey | widevine). ClearKey can omit \
             the pssh box; specify clearkey to synthesize it from tenc.default_kid. Requires \
             --input-cmaf or --input-cmaf-audio",
        )
        .take(&mut args)
        .present_and_then(|o| DrmSystem::parse(o.value()))?;

    let drm_la_url: Option<String> = noargs::opt("drm-la-url")
        .ty("URL")
        .doc(
            "License server URL published as drmSystem.laURL for the ClearKey or Widevine \
             entry. The value is delivered to every subscriber, so do not include credentials. \
             Requires --input-cmaf or --input-cmaf-audio",
        )
        .take(&mut args)
        .present_and_then(|o| Ok::<_, std::convert::Infallible>(o.value().to_string()))?;

    let clear_key_value: Option<String> = noargs::opt("clear-key")
        .ty("KID:KEY")
        .doc(
            "Encrypt the published LOCMAF or CMAF tracks with ClearKey. KID and KEY are 32 \
             hexadecimal digits separated by ':' (a hyphenated KID is also accepted). Requires \
             --packaging locmaf or cmaf. Development use only: the key is visible in the process list \
             and is never written to the logs",
        )
        .take(&mut args)
        .present_and_then(|o| Ok::<_, std::convert::Infallible>(o.value().to_string()))?;
    let clear_key = match clear_key_value {
        Some(value) => Some(ClearKey::parse(&value).map_err(|e| {
            noargs::Error::other(
                &args,
                format!(
                    "--clear-key must be KID:KEY with 32 hexadecimal digits (a hyphenated KID is also accepted): {e}"
                ),
            )
        })?),
        None => None,
    };

    let emsg_scheme_uri: Option<String> = noargs::opt("emsg-scheme-uri")
        .ty("URI")
        .doc(
            "Declare and emit a cmaf Event Message box (emsg) on each video keyframe \
             Object. Requires --packaging cmaf with a video track; cannot be used with \
             --input-cmaf or --input-cmaf-audio",
        )
        .take(&mut args)
        .present_and_then(|o| Ok::<_, std::convert::Infallible>(o.value().to_string()))?;
    let emsg_value: Option<String> = noargs::opt("emsg-value")
        .ty("VALUE")
        .doc(
            "Value carried in the emsg box and declared in the catalog emsg field. \
             Requires --emsg-scheme-uri; when omitted the box value is empty and the \
             catalog value is omitted",
        )
        .take(&mut args)
        .present_and_then(|o| Ok::<_, std::convert::Infallible>(o.value().to_string()))?;
    let emsg_data_base64: Option<String> = noargs::opt("emsg-data-base64")
        .ty("BASE64")
        .doc(
            "Base64-encoded message_data for the emsg box. Requires --emsg-scheme-uri; \
             defaults to empty",
        )
        .take(&mut args)
        .present_and_then(|o| Ok::<_, std::convert::Infallible>(o.value().to_string()))?;
    let emsg_data_provided = emsg_data_base64.is_some();
    // base64ct のエラーは入力値を含み得るため、値そのものをエラーメッセージへ出さない
    let emsg_data = match emsg_data_base64 {
        Some(value) => Base64::decode_vec(&value).map_err(|_| {
            noargs::Error::other(&args, "--emsg-data-base64 must be Base64 encoded")
        })?,
        None => Vec::new(),
    };

    let drm_cert_url: Option<String> = noargs::opt("drm-cert-url")
        .ty("URL")
        .doc(
            "Certificate server URL published as drmSystem.certURL of the FairPlay entry. \
             The input does not have to carry a FairPlay pssh box. The value is delivered to \
             every subscriber, so do not include credentials. Requires --input-cmaf (the \
             certificate URL applies to the video CMAF track)",
        )
        .take(&mut args)
        .present_and_then(|o| Ok::<_, std::convert::Infallible>(o.value().to_string()))?;

    let stream_mapping_opt = noargs::opt("stream-mapping")
        .ty("MODE")
        .doc(
            "LOC / CMAF to MOQT stream mapping for the video track (group = one subgroup per group, object = one subgroup per object). The mode is announced in the catalog packagingMetadata",
        )
        .default("group")
        .take(&mut args);
    let stream_mapping_explicit = is_explicit(&stream_mapping_opt);
    let stream_mapping = stream_mapping_opt.then(|o| {
        let value = o.value();
        match value {
            "group" => Ok(StreamMapping::Group),
            "object" => Ok(StreamMapping::Object),
            other => Err(format!(
                "invalid --stream-mapping: {other} (expected group or object)"
            )),
        }
    })?;

    // LOCMAF は `--input-cmaf` / `--input-cmaf-audio` でも選ばれるが、ライブ入力から
    // 組み立てるときは `--packaging locmaf` を明示する
    let packaging_opt = noargs::opt("packaging")
        .ty("TYPE")
        .doc(
            "Media packaging (loc | cmaf | locmaf; default loc). cmaf sends one sample per \
             Object as a CMAF chunk (moof + mdat). locmaf sends the same sample as a LOCMAF \
             Object and carries the CMAF Header in the catalog initDataList. Cannot be used \
             with --input-cmaf / --input-cmaf-audio (those inputs already select LOCMAF)",
        )
        .default("loc")
        .take(&mut args);
    let packaging_explicit = is_explicit(&packaging_opt);
    let packaging: Packaging = packaging_opt.then(|o| Packaging::parse(o.value()))?;

    // --input-cmaf-audio だけを指定したときは音声だけを配信するため、映像キャプチャと映像
    // エンコーダを開かない。--input-cmaf と併用したときは映像トラックも配信する
    let cmaf_audio = input_cmaf_audio.is_some();
    let video_enabled = !(no_video || (cmaf_audio && input_cmaf.is_none()));
    // --input-mp4 / --input-cmaf は映像トラックだけを配信するため、音声トラックは常に配信
    // しない。--input-cmaf-audio を併用したときだけ音声トラックを配信する
    let audio_enabled = !no_audio && input_mp4.is_none() && (input_cmaf.is_none() || cmaf_audio);
    // LOCMAF と cmaf の音声は常に subgroup 配送であり、datagram を使わない。
    // cmaf の音声は既定の group stream mapping (Subgroup 0 に置く SHOULD、
    // draft-ietf-moq-cmsf-02 §3.5 / draft-ietf-moq-msf-02 §6) で送るため、
    // `--audio-subgroup` の指定がなくても subgroup で送る
    let audio_datagram = !audio_subgroup && !cmaf_audio && packaging == Packaging::Loc;

    // 音声の CMAF 入力と MP4 の入力は排他である。`--input-mp4` の検証は映像の有効を
    // 前提にするため、`--input-cmaf-audio` が映像を無効にした状態で先に評価されると
    // 誤ったメッセージになる。ここで先に排他を検査する。
    if cmaf_audio && (input_mp4.is_some() || input_mp4_reencode.is_some()) {
        return Err(noargs::Error::other(
            &args,
            "--input-cmaf-audio and --input-mp4 / --input-mp4-reencode cannot be used together",
        ));
    }

    // LOCMAF は入力を packaging として固定するため、`--packaging` と併用できない
    // (draft-einarsson-moq-locmaf-02 §5)
    if packaging_explicit && (input_cmaf.is_some() || input_cmaf_audio.is_some()) {
        return Err(noargs::Error::other(
            &args,
            "--packaging cannot be used with --input-cmaf or --input-cmaf-audio (LOCMAF fixes the packaging to locmaf)",
        ));
    }
    // LOCMAF も streamMapping を定義しない (draft-einarsson-moq-locmaf-02 §5)
    if packaging == Packaging::Locmaf && stream_mapping_explicit {
        return Err(noargs::Error::other(
            &args,
            "--stream-mapping cannot be used with --packaging locmaf (LOCMAF does not define streamMapping)",
        ));
    }

    // datagram 配送を使わない場合、上限の指定は意味を持たない (黙って捨てずに警告する)
    // --input-cmaf / --input-cmaf-audio は音声の組み立てが通常と異なるため、それぞれ専用の
    // 警告を出す。ここで一般的な警告も出すと同じオプションについて 2 行の警告になる。
    if input_cmaf.is_none() && !cmaf_audio {
        if audio_subgroup && !audio_enabled {
            tracing::warn!("--audio-subgroup is ignored because the audio track is not published");
        }
        if datagram_max_size_explicit && (!audio_datagram || !audio_enabled) {
            tracing::warn!(
                "--datagram-max-size is ignored because the audio track is not sent as datagrams"
            );
        }
        // 冗長化は datagram 配送のときだけ意味を持つ。subgroup 配送は Data Stream が再送される
        // ため、同じ Object を 2 回以上送る意味が無い (黙って捨てずに警告する)
        if audio_redundancy_explicit && (!audio_datagram || !audio_enabled) {
            tracing::warn!(
                "--audio-redundancy is ignored because the audio track is not sent as datagrams"
            );
        }
    }
    if !args.metadata().help_mode {
        // トラック名が音声やカタログのトラック名と衝突すると、購読の解決 (track 名 → alias) が
        // 映像側へ倒れ、別のトラックへの購読が映像のキーフレーム要求として扱われる
        if video_enabled && audio_enabled && track_name == AUDIO_TRACK_NAME {
            return Err(noargs::Error::other(
                &args,
                format!(
                    "--track-name must not be {AUDIO_TRACK_NAME} while the audio track is published"
                ),
            ));
        }
        if video_enabled && track_name.as_bytes() == MSF_CATALOG_TRACK_NAME {
            return Err(noargs::Error::other(
                &args,
                format!(
                    "--track-name must not be the catalog track name ({})",
                    String::from_utf8_lossy(MSF_CATALOG_TRACK_NAME)
                ),
            ));
        }
        if video_enabled && sap_timeline && track_name == SAP_TIMELINE_TRACK_NAME {
            return Err(noargs::Error::other(
                &args,
                format!(
                    "--track-name must not be {SAP_TIMELINE_TRACK_NAME} while --sap-timeline is enabled"
                ),
            ));
        }
        if input_mp4.is_some() && input_mp4_reencode.is_some() {
            return Err(noargs::Error::other(
                &args,
                "--input-mp4 and --input-mp4-reencode cannot be used together",
            ));
        }
        // --input-cmaf 系は入力が既に CMAF なので、組み立て直す LOCMAF / cmaf の暗号化とは
        // 併用できない。`--packaging` 自体も併用できないため、packaging を案内すると行き止まりになる
        if clear_key.is_some() && (input_cmaf.is_some() || input_cmaf_audio.is_some()) {
            return Err(noargs::Error::other(
                &args,
                "--clear-key cannot be used with --input-cmaf or --input-cmaf-audio (the input is already packaged)",
            ));
        }
        // --clear-key はライブ LOCMAF / cmaf の暗号化に使う
        if clear_key.is_some() && !matches!(packaging, Packaging::Locmaf | Packaging::Cmaf) {
            return Err(noargs::Error::other(
                &args,
                "--clear-key requires --packaging locmaf or cmaf",
            ));
        }
        if clear_key.is_some() && (drm_system.is_some() || drm_cert_url.is_some()) {
            return Err(noargs::Error::other(
                &args,
                "--clear-key cannot be used with --drm-system or --drm-cert-url (the input is not already protected)",
            ));
        }
        // 映像の CENC は H.264 / H.265 / AV1 / VP9 の subsample 暗号化に対応する。
        // VP8 は VP9 binding が clear 範囲を定めておらず、参照実装も full-sample 暗号化の
        // ままであるため対象外とする。`--input-mp4` のパススルーは入力ファイルのコーデック
        // を使うため CLI では判定できない。対応していないコーデックの MP4 は、起動時の
        // 読み込みで unsupported video codec のエラーになる
        if clear_key.is_some()
            && video_enabled
            && input_mp4.is_none()
            && matches!(video_codec, VideoCodec::Vp8)
        {
            return Err(noargs::Error::other(
                &args,
                "--clear-key does not support VP8 video; specify --video-codec av1, h264, h265, or vp9, or use --no-video",
            ));
        }
        // Event Message box は cmaf の映像キーフレーム Object に載せる。入力が既に
        // パッケージされている LOCMAF 入力や、cmaf 以外の packaging、映像を配信しない
        // 設定では生成先が無いため受け付けない
        if emsg_scheme_uri.is_some() {
            if input_cmaf.is_some() || input_cmaf_audio.is_some() {
                return Err(noargs::Error::other(
                    &args,
                    "--emsg-scheme-uri cannot be used with --input-cmaf or --input-cmaf-audio (the input is already packaged)",
                ));
            }
            if packaging != Packaging::Cmaf {
                return Err(noargs::Error::other(
                    &args,
                    "--emsg-scheme-uri requires --packaging cmaf",
                ));
            }
            if !video_enabled {
                return Err(noargs::Error::other(
                    &args,
                    "--emsg-scheme-uri cannot be used with --no-video",
                ));
            }
        }
        if emsg_scheme_uri.is_none() && (emsg_value.is_some() || emsg_data_provided) {
            return Err(noargs::Error::other(
                &args,
                "--emsg-value and --emsg-data-base64 require --emsg-scheme-uri",
            ));
        }
        // SAP Type timeline は cmaf 映像の Group / Object 境界に対応する track として
        // 組み立てる。入力が既にパッケージされている LOCMAF 入力、cmaf 以外の packaging、
        // 映像を配信しない設定では対象が無いため受け付けない
        if sap_timeline {
            if input_cmaf.is_some() || input_cmaf_audio.is_some() {
                return Err(noargs::Error::other(
                    &args,
                    "--sap-timeline cannot be used with --input-cmaf or --input-cmaf-audio (the input is already packaged)",
                ));
            }
            if packaging != Packaging::Cmaf {
                return Err(noargs::Error::other(
                    &args,
                    "--sap-timeline requires --packaging cmaf",
                ));
            }
            if !video_enabled {
                return Err(noargs::Error::other(
                    &args,
                    "--sap-timeline cannot be used with --no-video",
                ));
            }
        }
        // NUL は emsg box の NUL 終端文字列に書けないため、最初の chunk で失敗する前に拒否する
        if emsg_scheme_uri
            .as_deref()
            .is_some_and(|value| value.as_bytes().contains(&0))
            || emsg_value
                .as_deref()
                .is_some_and(|value| value.as_bytes().contains(&0))
        {
            return Err(noargs::Error::other(
                &args,
                "--emsg-scheme-uri and --emsg-value must not contain a NUL byte",
            ));
        }
        // DRM のオプションは保護された CMAF track に配線する。映像 (--input-cmaf) と
        // 音声 (--input-cmaf-audio) のどちらの入力でも受け付ける。--clear-key では
        // 出力を暗号化するため、--drm-la-url だけを併用できる。
        // エラーメッセージには --drm-la-url の値を出さない
        if (drm_system.is_some() || drm_la_url.is_some())
            && input_cmaf.is_none()
            && input_cmaf_audio.is_none()
            && clear_key.is_none()
        {
            return Err(noargs::Error::other(
                &args,
                "--drm-system and --drm-la-url require --input-cmaf, --input-cmaf-audio, or --clear-key (the DRM options apply to the protected CMAF track)",
            ));
        }
        if drm_la_url.as_deref() == Some("") {
            return Err(noargs::Error::other(
                &args,
                "--drm-la-url must not be empty",
            ));
        }
        // FairPlay の certURL は映像 track の Content Protection に使う。DRM の signaling を
        // 作らない経路で受け付けると、指定したのに保護されていないカタログが出る。
        // エラーメッセージには --drm-cert-url の値を出さない
        if drm_cert_url.is_some() && input_cmaf.is_none() {
            return Err(noargs::Error::other(
                &args,
                "--drm-cert-url requires --input-cmaf (the FairPlay certificate URL applies to the video CMAF track)",
            ));
        }
        if drm_cert_url.as_deref() == Some("") {
            return Err(noargs::Error::other(
                &args,
                "--drm-cert-url must not be empty",
            ));
        }
        if let Some(path) = input_mp4.as_deref() {
            if path.is_empty() {
                return Err(noargs::Error::other(&args, "--input-mp4 must not be empty"));
            }
            if video_codec_explicit {
                return Err(noargs::Error::other(
                    &args,
                    "--input-mp4 cannot be used with --video-codec (the codec is detected from the MP4)",
                ));
            }
            if width_explicit || height_explicit || fps_explicit {
                return Err(noargs::Error::other(
                    &args,
                    "--input-mp4 cannot be used with --width / --height / --fps (they are detected from the MP4)",
                ));
            }
            if !video_enabled {
                return Err(noargs::Error::other(
                    &args,
                    "--input-mp4 cannot be used with --no-video (the MP4 video track is the publishing source)",
                ));
            }
            // 無視するオプションは黙って捨てずに警告する
            if device_id.is_some() {
                tracing::warn!("--device-id is ignored when --input-mp4 is set");
            }
            if fake_capture_device {
                tracing::warn!("--fake-capture-device is ignored when --input-mp4 is set");
            }
            if gop_duration_explicit {
                tracing::warn!(
                    "--gop-duration is ignored when --input-mp4 is set (groups start at the keyframes in the MP4)"
                );
            }
            if bitrate_explicit {
                tracing::warn!(
                    "--bitrate is ignored when --input-mp4 is set (the catalog bitrate is computed from the MP4)"
                );
            }
            if audio_device_id.is_some() {
                tracing::warn!(
                    "--audio-device-id is ignored when --input-mp4 is set (audio is not published)"
                );
            }
            if audio_bitrate_explicit {
                tracing::warn!(
                    "--audio-bitrate is ignored when --input-mp4 is set (audio is not published)"
                );
            }
            if audio_subgroup {
                tracing::warn!(
                    "--audio-subgroup is ignored when --input-mp4 is set (audio is not published)"
                );
            }
        }
        if let Some(path) = input_mp4_reencode.as_deref() {
            if path.is_empty() {
                return Err(noargs::Error::other(
                    &args,
                    "--input-mp4-reencode must not be empty",
                ));
            }
            if width_explicit || height_explicit || fps_explicit {
                return Err(noargs::Error::other(
                    &args,
                    "--input-mp4-reencode cannot be used with --width / --height / --fps (they are detected from the MP4)",
                ));
            }
            // 無視するオプションは黙って捨てずに警告する
            if device_id.is_some() {
                tracing::warn!("--device-id is ignored when --input-mp4-reencode is set");
            }
            if fake_capture_device {
                tracing::warn!("--fake-capture-device is ignored when --input-mp4-reencode is set");
            }
            if audio_device_id.is_some() {
                tracing::warn!(
                    "--audio-device-id is ignored when --input-mp4-reencode is set (audio is decoded from the MP4)"
                );
            }
        }
        if let Some(path) = input_cmaf.as_deref() {
            if path.is_empty() {
                return Err(noargs::Error::other(
                    &args,
                    "--input-cmaf must not be empty",
                ));
            }
            if input_mp4.is_some() || input_mp4_reencode.is_some() {
                return Err(noargs::Error::other(
                    &args,
                    "--input-cmaf and --input-mp4 / --input-mp4-reencode cannot be used together",
                ));
            }
            if !video_enabled {
                return Err(noargs::Error::other(
                    &args,
                    "--input-cmaf cannot be used with --no-video (the CMAF video track is the publishing source)",
                ));
            }
            if video_codec_explicit {
                return Err(noargs::Error::other(
                    &args,
                    "--input-cmaf cannot be used with --video-codec (the codec is detected from the CMAF Header)",
                ));
            }
            if width_explicit || height_explicit || fps_explicit {
                return Err(noargs::Error::other(
                    &args,
                    "--input-cmaf cannot be used with --width / --height / --fps (they are detected from the CMAF Header)",
                ));
            }
            // LOCMAF は streamMapping を定義しない (draft-einarsson-moq-locmaf-02 §5)
            if stream_mapping_explicit {
                return Err(noargs::Error::other(
                    &args,
                    "--input-cmaf cannot be used with --stream-mapping (LOCMAF does not define streamMapping)",
                ));
            }
            // 無視するオプションは黙って捨てずに警告する
            if device_id.is_some() {
                tracing::warn!("--device-id is ignored when --input-cmaf is set");
            }
            if fake_capture_device {
                tracing::warn!("--fake-capture-device is ignored when --input-cmaf is set");
            }
            if bitrate_explicit {
                tracing::warn!(
                    "--bitrate is ignored when --input-cmaf is set (the catalog bitrate is computed from the CMAF)"
                );
            }
            if gop_duration_explicit {
                tracing::warn!(
                    "--gop-duration is ignored when --input-cmaf is set (groups start at the CMAF segments)"
                );
            }
            // 音声関係の警告は --input-cmaf-audio を併用したときには適用しない。音声は
            // その入力から配信し、個別の規則で扱うためである
            if !cmaf_audio {
                if audio_device_id.is_some() {
                    tracing::warn!(
                        "--audio-device-id is ignored when --input-cmaf is set (audio is not published)"
                    );
                }
                if audio_bitrate_explicit {
                    tracing::warn!(
                        "--audio-bitrate is ignored when --input-cmaf is set (audio is not published)"
                    );
                }
                if audio_subgroup {
                    tracing::warn!(
                        "--audio-subgroup is ignored when --input-cmaf is set (audio is not published)"
                    );
                }
                if datagram_max_size_explicit {
                    tracing::warn!(
                        "--datagram-max-size is ignored when --input-cmaf is set (audio is not published)"
                    );
                }
                if audio_redundancy_explicit {
                    tracing::warn!(
                        "--audio-redundancy is ignored when --input-cmaf is set (audio is not published)"
                    );
                }
            }
        }
        if let Some(path) = input_cmaf_audio.as_deref() {
            if path.is_empty() {
                return Err(noargs::Error::other(
                    &args,
                    "--input-cmaf-audio must not be empty",
                ));
            }
            if input_mp4.is_some() || input_mp4_reencode.is_some() {
                return Err(noargs::Error::other(
                    &args,
                    "--input-cmaf-audio and --input-mp4 / --input-mp4-reencode cannot be used together",
                ));
            }
            if no_audio {
                return Err(noargs::Error::other(
                    &args,
                    "--input-cmaf-audio cannot be used with --no-audio (the CMAF audio track is the publishing source)",
                ));
            }
            // codec は CMAF Header の sample entry から決まる
            if audio_codec_explicit {
                return Err(noargs::Error::other(
                    &args,
                    "--input-cmaf-audio cannot be used with --audio-codec (the codec is detected from the CMAF Header)",
                ));
            }
            // LOCMAF は streamMapping を定義しない (draft-einarsson-moq-locmaf-02 §5)
            if stream_mapping_explicit {
                return Err(noargs::Error::other(
                    &args,
                    "--input-cmaf-audio cannot be used with --stream-mapping (LOCMAF does not define streamMapping)",
                ));
            }
            // 音声は常に subgroup 配送であり、--audio-subgroup は受理するが何もしない
            if audio_bitrate_explicit {
                tracing::warn!(
                    "--audio-bitrate is ignored when --input-cmaf-audio is set (the catalog bitrate is computed from the CMAF)"
                );
            }
            if audio_device_id.is_some() {
                tracing::warn!(
                    "--audio-device-id is ignored when --input-cmaf-audio is set (audio is read from the CMAF file)"
                );
            }
            if audio_redundancy_explicit {
                tracing::warn!(
                    "--audio-redundancy is ignored when --input-cmaf-audio is set (LOCMAF audio is always sent as subgroup streams)"
                );
            }
            if datagram_max_size_explicit {
                tracing::warn!(
                    "--datagram-max-size is ignored when --input-cmaf-audio is set (LOCMAF audio is always sent as subgroup streams)"
                );
            }
            // --input-cmaf を併用したときは、その警告と重ならないようここでは出さない
            if input_cmaf.is_none() {
                if device_id.is_some() {
                    tracing::warn!("--device-id is ignored when --input-cmaf-audio is set");
                }
                if fake_capture_device {
                    tracing::warn!(
                        "--fake-capture-device is ignored when --input-cmaf-audio is set"
                    );
                }
            }
            // 音声だけを配信するときは映像キャプチャも映像エンコーダも開かないため、
            // 映像エンコーダ向けのオプションは無視される
            if input_cmaf.is_none() {
                if video_codec_explicit {
                    tracing::warn!(
                        "--video-codec is ignored when only --input-cmaf-audio is set (video is not published)"
                    );
                }
                if width_explicit || height_explicit || fps_explicit {
                    tracing::warn!(
                        "--width / --height / --fps are ignored when only --input-cmaf-audio is set (video is not published)"
                    );
                }
                if bitrate_explicit {
                    tracing::warn!(
                        "--bitrate is ignored when only --input-cmaf-audio is set (video is not published)"
                    );
                }
                if gop_duration_explicit {
                    tracing::warn!(
                        "--gop-duration is ignored when only --input-cmaf-audio is set (video is not published)"
                    );
                }
            }
        }
        if !video_enabled && !audio_enabled {
            return Err(noargs::Error::other(
                &args,
                "at least one of audio or video must be enabled (do not pass both --no-video and --no-audio)",
            ));
        }
    }

    if let Some(help) = args.finish()? {
        print!("{help}");
        return Ok(None);
    }

    Ok(Some(Config {
        url,
        transport,
        cert,
        insecure,
        multipath,
        device_id,
        width,
        height,
        fps,
        bitrate,
        gop_duration_ms,
        namespace,
        announce_namespace: !no_announce_namespace,
        track_name,
        fake_capture_device,
        video_codec,
        video_enabled,
        audio_enabled,
        audio_device_id,
        audio_codec,
        audio_bitrate,
        audio_datagram,
        audio_redundancy,
        datagram_max_size,
        target_latency_ms,
        cache_duration_ms,
        input_mp4,
        input_mp4_reencode,
        input_cmaf,
        input_cmaf_audio,
        drm_system,
        drm_la_url,
        drm_cert_url,
        clear_key,
        emsg_scheme_uri,
        emsg_value,
        emsg_data,
        sap_timeline,
        stream_mapping,
        packaging,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    use shiguredo_moqt::name;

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

    /// `--url` を省略した通常の実行は従来どおりエラーになる
    ///
    /// ヘルプ表示用の `.example()` が必須オプションの検証を緩めないことを固定する。
    #[test]
    fn missing_url_is_still_an_error() {
        assert!(
            parse_args(&[]).is_err(),
            "必須オプションの欠如はエラーになること"
        );
    }

    /// テスト用の必須引数
    const BASE_ARGS: &[&str] = &[
        "--url",
        "moqt://127.0.0.1:4443",
        "--namespace",
        "moq-example",
    ];

    /// `--url` の `msf` fragment に `connection` が無いときの `--transport` の既定は `quic` である
    ///
    /// 接続種別の指定が無いときの既定は native QUIC である。
    #[test]
    fn transport_defaults_to_quic() {
        let config = parse_args(BASE_ARGS)
            .expect("オプションの解析に成功すること")
            .expect("設定が返ること");
        assert_eq!(
            config.transport,
            Transport::Quic,
            "既定は QUIC 直接接続であること"
        );
    }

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

    /// `--transport` を省略した場合は `--url` の `msf` fragment の `connection` を使う
    ///
    /// draft-ietf-moq-msf-02 §11.1.1 (Reserved fragment parameters) の `connection` は client に
    /// 接続種別を MUST で指定する (`q` は native QUIC、`wt` は WebTransport)。`wt` は WebTransport の
    /// 実装を指定しないため `wt-h3` を既定にする。
    /// moq-sub と同じ規則である。
    #[test]
    fn transport_follows_the_msf_fragment_connection() {
        let args = [
            "--url",
            "moqt://127.0.0.1:4443#msf:spam-egg--video&connection=wt",
        ];

        let config = parse_args(&args)
            .expect("オプションの解析に成功すること")
            .expect("設定が返ること");
        assert_eq!(
            config.transport,
            Transport::WtH3,
            "connection=wt は WebTransport (既定 wt-h3) になること"
        );

        let args = [
            "--url",
            "moqt://127.0.0.1:4443#msf:spam-egg--video&connection=q",
        ];
        let config = parse_args(&args)
            .expect("オプションの解析に成功すること")
            .expect("設定が返ること");
        assert_eq!(
            config.transport,
            Transport::Quic,
            "connection=q は native QUIC になること"
        );
    }

    /// `--transport qmux` は QMux 経路になる
    ///
    /// QMux は MSF fragment の `connection` に対応する値を持たない (native QUIC でも
    /// WebTransport でもない) ため、fragment が接続種別を指定していないときだけ選べる。
    #[test]
    fn transport_accepts_explicit_qmux() {
        let args = [
            "--url",
            "moqt://127.0.0.1:4443#msf:spam-egg--video",
            "--transport",
            "qmux",
        ];
        let config = parse_args(&args)
            .expect("オプションの解析に成功すること")
            .expect("設定が返ること");
        assert_eq!(
            config.transport,
            Transport::Qmux,
            "--transport qmux がそのまま使われること"
        );
    }

    /// `--transport auto` は Happy Eyeballs v3 の自動選択になる
    #[test]
    fn transport_accepts_explicit_auto() {
        let mut args = BASE_ARGS.to_vec();
        args.extend_from_slice(&["--transport", "auto"]);
        let config = parse_args(&args)
            .expect("オプションの解析に成功すること")
            .expect("設定が返ること");
        assert_eq!(
            config.transport,
            Transport::Auto,
            "--transport auto がそのまま使われること"
        );
    }

    /// `--transport auto` は `connection` の要求とも両立する
    #[test]
    fn transport_accepts_auto_with_connection_requirement() {
        for connection in ["q", "wt"] {
            let url = format!("moqt://127.0.0.1:4443#msf:spam-egg--video&connection={connection}");
            let args = [
                "--url",
                url.as_str(),
                "--namespace",
                "moq-example",
                "--transport",
                "auto",
            ];
            let config = parse_args(&args)
                .expect("オプションの解析に成功すること")
                .expect("設定が返ること");
            assert_eq!(
                config.transport,
                Transport::Auto,
                "connection={connection} と --transport auto は両立すること"
            );
        }
    }

    /// `connection=wt` と整合する `--transport` の明示はそのまま使う
    #[test]
    fn transport_accepts_explicit_webtransport_with_fragment() {
        let args = [
            "--url",
            "moqt://127.0.0.1:4443#msf:spam-egg--video&connection=wt",
            "--transport",
            "wt-h2",
        ];
        let config = parse_args(&args)
            .expect("オプションの解析に成功すること")
            .expect("設定が返ること");
        assert_eq!(
            config.transport,
            Transport::WtH2,
            "connection=wt と --transport wt-h2 は整合し、明示が使われること"
        );
    }

    /// `connection` と矛盾する `--transport` はエラーにする
    ///
    /// `connection` は接続種別を MUST で指定するため、`--transport` で上書きできない。
    #[test]
    fn transport_rejects_explicit_conflicting_with_fragment() {
        let args = [
            "--url",
            "moqt://127.0.0.1:4443#msf:spam-egg--video&connection=wt",
            "--transport",
            "quic",
        ];
        let Err(error) = parse_args(&args) else {
            panic!("connection=wt と --transport quic はエラーになること");
        };
        assert!(
            format!("{error:?}").contains("connection=wt"),
            "矛盾した fragment が理由として分かること: {error:?}"
        );

        let args = [
            "--url",
            "moqt://127.0.0.1:4443#msf:spam-egg--video&connection=q",
            "--transport",
            "wt-h3",
        ];
        let Err(error) = parse_args(&args) else {
            panic!("connection=q と --transport wt-h3 はエラーになること");
        };
        assert!(
            format!("{error:?}").contains("connection=q"),
            "矛盾した fragment が理由として分かること: {error:?}"
        );
    }

    /// `connection=q` と `connection=wt` の同時指定はエラーにする
    ///
    /// 2 つの MUST が両立しないため、どちらかを選ぶことはできない。
    #[test]
    fn transport_rejects_conflicting_connections() {
        let args = [
            "--url",
            "moqt://127.0.0.1:4443#msf:spam-egg--video&connection=q&connection=wt",
        ];
        let Err(error) = parse_args(&args) else {
            panic!("q と wt の同時指定はエラーになること");
        };
        assert!(
            format!("{error:?}").contains("cannot be used together"),
            "両立しないことが理由として分かること: {error:?}"
        );
    }

    /// `connection` の不正値はエラーにする
    ///
    /// 値の検証は `MsfFragment::connection_types` に任せる。
    #[test]
    fn transport_rejects_invalid_connection_value() {
        let args = [
            "--url",
            "moqt://127.0.0.1:4443#msf:spam-egg--video&connection=xx",
        ];
        let Err(error) = parse_args(&args) else {
            panic!("connection の不正値はエラーになること");
        };
        assert!(
            format!("{error:?}").contains("invalid connection parameter value"),
            "connection の値の検証エラーとして分かること: {error:?}"
        );
    }

    /// `--namespace` に指定した値が設定に入る
    #[test]
    fn namespace_uses_the_explicit_option() {
        let config = parse_args(BASE_ARGS)
            .expect("オプションの解析に成功すること")
            .expect("設定が返ること");
        assert_eq!(
            name::serialize_namespace(&config.namespace),
            "moq-example",
            "指定した namespace が使われること"
        );
    }

    /// `--namespace` を省略した場合は `--url` の `msf` fragment の namespace を使う
    ///
    /// 以前は `kaki` を既定値にしていたため、指定を忘れると `kaki` へ配信していた。
    /// 現在は `--url` の `msf` fragment から取り、どちらにも無い場合はエラーにする。
    #[test]
    fn namespace_falls_back_to_the_msf_fragment() {
        let args = ["--url", "moqt://127.0.0.1:4443#msf:spam-egg--video"];
        let config = parse_args(&args)
            .expect("オプションの解析に成功すること")
            .expect("設定が返ること");
        assert_eq!(
            name::serialize_namespace(&config.namespace),
            "spam-egg",
            "msf fragment の namespace が使われること"
        );
        assert_eq!(
            config.namespace.fields().len(),
            2,
            "#msf:spam-egg--video の '-' が namespace フィールドの区切りになること"
        );

        // MSF URI の track-identifier は URI 層の `%XX` をデータバイトとしてデコードするため、
        // `%2D` は区切りではなく 1 フィールドの `-` になる
        let args = ["--url", "moqt://127.0.0.1:4443#msf:spam%2Degg--video"];
        let config = parse_args(&args)
            .expect("オプションの解析に成功すること")
            .expect("設定が返ること");
        assert_eq!(
            config.namespace.fields().to_vec(),
            vec![b"spam-egg".to_vec()],
            "'%2D' がリテラルの '-' として 1 フィールドになること"
        );
    }

    /// `--namespace` と `msf` fragment の両方がある場合は `--namespace` を使う
    #[test]
    fn namespace_option_overrides_the_msf_fragment() {
        let args = [
            "--url",
            "moqt://127.0.0.1:4443#msf:spam-egg--video",
            "--namespace",
            "moq-example",
        ];
        let config = parse_args(&args)
            .expect("オプションの解析に成功すること")
            .expect("設定が返ること");
        assert_eq!(
            name::serialize_namespace(&config.namespace),
            "moq-example",
            "指定した namespace が msf fragment より優先されること"
        );
    }

    /// `--namespace` も `msf` fragment も無い場合はエラーになる
    #[test]
    fn namespace_is_required_without_msf_fragment() {
        for url in [
            // fragment が無い
            "moqt://127.0.0.1:4443",
            // msf 以外の fragment type
            "moqt://127.0.0.1:4443#type:moq-example--video",
            // msf fragment の namespace が 0 フィールド
            "moqt://127.0.0.1:4443#msf:--video",
        ] {
            let args = ["--url", url];
            assert!(
                parse_args(&args).is_err(),
                "namespace を解決できない場合はエラーになること: {url}"
            );
        }
    }

    /// `--namespace` の空文字はエラーになる
    ///
    /// 空文字は §8.8 では 0 フィールドの namespace になるが、example は 1 つ以上のフィールドを
    /// 持つ namespace を扱うため、CLI の時点で拒否する。
    #[test]
    fn namespace_rejects_empty_value() {
        let args = ["--url", "moqt://127.0.0.1:4443", "--namespace", ""];
        assert!(
            parse_args(&args).is_err(),
            "空の namespace はエラーになること"
        );
    }

    /// `--namespace` は §8.8 表現として解釈し、`-` を namespace フィールドの区切りにする
    ///
    /// `-` は区切りなので、フィールド内のリテラルな `-` は `.2d` として書く。
    #[test]
    fn namespace_uses_the_section_8_8_form() {
        let args = ["--url", "moqt://127.0.0.1:4443", "--namespace", "spam-egg"];
        let config = parse_args(&args)
            .expect("オプションの解析に成功すること")
            .expect("設定が返ること");
        assert_eq!(
            name::serialize_namespace(&config.namespace),
            "spam-egg",
            "'-' が区切りとして往復すること"
        );
        assert_eq!(
            config.namespace.fields().len(),
            2,
            "'spam-egg' は 2 フィールドになること"
        );

        let args = [
            "--url",
            "moqt://127.0.0.1:4443",
            "--namespace",
            "spam.2degg",
        ];
        let config = parse_args(&args)
            .expect("オプションの解析に成功すること")
            .expect("設定が返ること");
        assert_eq!(
            config.namespace.fields().to_vec(),
            vec![b"spam-egg".to_vec()],
            "'.2d' がリテラルの '-' として 1 フィールドになること"
        );
    }

    /// §8.8 として不正な `--namespace` はエラーになる
    ///
    /// `/` はリテラル表現できないため `.2f` として書く必要があり、裸のままだとエラーになる。
    #[test]
    fn namespace_rejects_non_canonical_values() {
        for value in [
            // リテラル表現できないバイト
            "moq/example",
            // 連続ハイフンによる空フィールド
            "moq--example",
            // 先頭 / 末尾のハイフンによる空フィールド
            "-moq",
            "moq-",
            // リテラル表現可能バイトの hex 化
            ".61",
            // 大文字 hex
            "moq.2Et",
        ] {
            let args = ["--url", "moqt://127.0.0.1:4443", "--namespace", value];
            assert!(
                parse_args(&args).is_err(),
                "§8.8 として不正な値はエラーになること: {value}"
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
                        panic!(
                            "--packaging {packaging} --video-codec {codec} を受け付けること: {e:?}"
                        )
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

    /// Multipath の既定が無効であること
    #[test]
    fn multipath_defaults_to_off() {
        let config = parse_args(BASE_ARGS)
            .expect("パースできること")
            .expect("設定が返ること");
        assert_eq!(config.multipath.mode, MultipathMode::Off);
        assert_eq!(config.multipath.interface_filter, InterfaceFilter::All);
        assert_eq!(config.multipath.max_paths, 2);
        assert_eq!(config.multipath.initial_max_path_id, 4);
        assert_eq!(config.multipath.max_concurrent_validations, 4);
        assert!(config.multipath.network_monitor_interval.is_none());
        assert!(config.multipath.keep_alive_interval.is_none());
        assert!(config.multipath.data_scheduler.is_none());
        assert!(config.multipath.ack_path.is_none());
        assert!(config.multipath.retransmission.is_none());
        assert!(config.multipath.loss_detection.is_none());
        assert!(config.multipath.congestion_control.is_none());
    }

    /// Multipath の付随オプションは、未指定と明示的な `off` の両方で拒否すること
    #[test]
    fn multipath_options_require_the_mode() {
        for mode_args in [&[][..], &["--multipath", "off"][..]] {
            for (option, value) in [
                ("--multipath-max-paths", "3"),
                ("--multipath-initial-max-path-id", "8"),
                ("--multipath-max-concurrent-validations", "2"),
                ("--multipath-data-scheduler", "redundant"),
                ("--multipath-redundant-paths", "3"),
                ("--multipath-ack-path", "sticky"),
                ("--multipath-retransmission", "cross-path-immediate"),
                ("--multipath-loss-detection", "rfc9002"),
                ("--multipath-loss-detection", "tolerant"),
                ("--multipath-congestion-control", "bbrv3"),
            ] {
                let mut args = BASE_ARGS.to_vec();
                args.extend_from_slice(mode_args);
                args.extend_from_slice(&[option, value]);
                let error = parse_args(&args)
                    .err()
                    .expect("Multipath が無効な場合は付随オプションを拒否すること");
                let message = format!("{error:?}");
                assert!(
                    message.contains("require --multipath <handover|aggregate|backup>"),
                    "{option} は有効なモードの指定が必要であることを示すこと: {message}"
                );
            }
        }
    }

    /// 公開する値が対応する設定に反映され、省略した項目を上書きしないこと
    #[cfg(not(windows))]
    #[test]
    fn multipath_scheduler_options_are_independent() {
        let parse = |option, value| {
            let mut args = BASE_ARGS.to_vec();
            args.extend_from_slice(&["--multipath", "aggregate", option, value]);
            parse_args(&args)
                .expect("パースできること")
                .expect("設定が返ること")
                .multipath
        };
        for (value, expected) in [
            ("min-rtt", DataScheduler::MinRtt),
            ("min-completion-time", DataScheduler::MinCompletionTime),
            ("blest-like", DataScheduler::BlestLike),
            ("round-robin", DataScheduler::RoundRobin),
            ("rate-aware", DataScheduler::RateAware),
            ("weighted-round-robin", DataScheduler::WeightedRoundRobin),
            (
                "weighted-round-robin-delivery-rate",
                DataScheduler::WeightedRoundRobinDeliveryRate,
            ),
            ("blest", DataScheduler::Blest),
            ("redundant", DataScheduler::Redundant { max_paths: 2 }),
        ] {
            let options = parse("--multipath-data-scheduler", value);
            assert_eq!(options.data_scheduler, Some(expected), "入力値: {value}");
            assert!(options.retransmission.is_none(), "再送の既定を維持すること");
        }
        for (value, expected) in [
            (
                "same-path-then-cross-path",
                RetransmissionPolicy::SamePathThenCrossPath,
            ),
            (
                "cross-path-immediate",
                RetransmissionPolicy::CrossPathImmediate,
            ),
            (
                "earliest-recovery-path",
                RetransmissionPolicy::EarliestRecoveryPath,
            ),
            (
                "selective-duplicate",
                RetransmissionPolicy::SelectiveDuplicate,
            ),
        ] {
            let options = parse("--multipath-retransmission", value);
            assert_eq!(options.retransmission, Some(expected), "入力値: {value}");
            assert!(
                options.data_scheduler.is_none(),
                "新規データの既定を維持すること"
            );
        }
    }

    /// ACK 返送パスと輻輳制御の各値を独立に設定へ反映すること
    #[cfg(not(windows))]
    #[test]
    fn multipath_ack_path_and_congestion_control_are_independent() {
        let parse = |option, value| {
            let mut args = BASE_ARGS.to_vec();
            args.extend_from_slice(&["--multipath", "aggregate", option, value]);
            parse_args(&args)
                .expect("パースできること")
                .expect("設定が返ること")
                .multipath
        };
        for (value, expected) in [
            ("shortest-path", AckPathPolicy::ShortestPath),
            ("same-path", AckPathPolicy::SamePath),
            ("sticky", AckPathPolicy::Sticky),
        ] {
            let options = parse("--multipath-ack-path", value);
            assert_eq!(options.ack_path, Some(expected), "入力値: {value}");
            assert!(options.data_scheduler.is_none());
            assert!(options.retransmission.is_none());
            assert!(options.congestion_control.is_none());
        }
        for (value, expected) in [
            ("newreno", CongestionControl::NewReno),
            ("cubic", CongestionControl::Cubic),
            ("bbrv2", CongestionControl::BbrV2),
            ("bbrv3", CongestionControl::BbrV3),
            ("cuback", CongestionControl::Cuback),
            ("balm", CongestionControl::Balm),
            ("lia", CongestionControl::Lia),
        ] {
            let options = parse("--multipath-congestion-control", value);
            assert_eq!(
                options.congestion_control,
                Some(expected),
                "入力値: {value}"
            );
            assert!(options.data_scheduler.is_none());
            assert!(options.ack_path.is_none());
            assert!(options.retransmission.is_none());
        }
    }

    /// 冗長送信の最大パス数は、冗長スケジューラーを指定したときだけ変更できること
    #[cfg(not(windows))]
    #[test]
    fn multipath_redundant_paths_override_requires_redundant_scheduler() {
        let mut args = BASE_ARGS.to_vec();
        args.extend_from_slice(&[
            "--multipath",
            "aggregate",
            "--multipath-data-scheduler",
            "redundant",
            "--multipath-redundant-paths",
            "3",
        ]);
        let options = parse_args(&args)
            .expect("パースできること")
            .expect("設定が返ること")
            .multipath;
        assert_eq!(
            options.data_scheduler,
            Some(DataScheduler::Redundant { max_paths: 3 }),
            "指定した最大パス数を冗長スケジューラーへ反映すること"
        );

        for scheduler_args in [&[][..], &["--multipath-data-scheduler", "round-robin"][..]] {
            let mut args = BASE_ARGS.to_vec();
            args.extend_from_slice(&["--multipath", "aggregate"]);
            args.extend_from_slice(scheduler_args);
            args.extend_from_slice(&["--multipath-redundant-paths", "3"]);
            let error = parse_args(&args)
                .err()
                .expect("冗長スケジューラー以外では最大パス数を指定できないこと");
            let message = format!("{error:?}");
            assert!(
                message.contains("--multipath-data-scheduler redundant"),
                "冗長スケジューラーが必要であることを示すこと: {message}"
            );
        }
    }

    /// Path ID の上限は Path 数から算出し、明示した場合は不足だけを拒否すること
    #[cfg(not(windows))]
    #[test]
    fn multipath_initial_max_path_id_can_be_overridden() {
        let mut args = BASE_ARGS.to_vec();
        args.extend_from_slice(&[
            "--multipath",
            "aggregate",
            "--multipath-max-paths",
            "3",
            "--multipath-initial-max-path-id",
            "8",
        ]);
        let options = parse_args(&args)
            .expect("パースできること")
            .expect("設定が返ること")
            .multipath;
        assert_eq!(options.initial_max_path_id, 8);

        let mut args = BASE_ARGS.to_vec();
        args.extend_from_slice(&[
            "--multipath",
            "aggregate",
            "--multipath-max-paths",
            "4",
            "--multipath-initial-max-path-id",
            "2",
        ]);
        let error = parse_args(&args)
            .err()
            .expect("Path 数に足りない Path ID の上限を拒否すること");
        let message = format!("{error:?}");
        assert!(
            message.contains("--multipath-initial-max-path-id") && message.contains("at least 3"),
            "必要な下限を示すこと: {message}"
        );

        // 自動開設 4 本 (初期パスを含む) で必要な Path ID は 3 本までだが、
        // 明示パス 1 本を加えた合計は 4 本になる。Path ID の上限 4 で足りる。
        let mut args = BASE_ARGS.to_vec();
        args.extend_from_slice(&[
            "--multipath",
            "aggregate",
            "--multipath-max-paths",
            "4",
            "--multipath-open-path",
            "127.0.0.1:0",
            "--multipath-initial-max-path-id",
            "4",
        ]);
        let options = parse_args(&args)
            .expect("パースできること")
            .expect("設定が返ること")
            .multipath;
        assert_eq!(
            options.initial_max_path_id, 4,
            "明示パスを含めた Path ID の下限ちょうどを受理すること"
        );

        // 自動開設 64 本 (初期パスを含む) と明示パス 1 本の合計は 64 で、
        // 省略時の Path ID の上限も 64 になる。
        let mut args = BASE_ARGS.to_vec();
        args.extend_from_slice(&[
            "--multipath",
            "aggregate",
            "--multipath-max-paths",
            "64",
            "--multipath-open-path",
            "127.0.0.1:0",
        ]);
        let options = parse_args(&args)
            .expect("パースできること")
            .expect("設定が返ること")
            .multipath;
        assert_eq!(
            options.initial_max_path_id, 64,
            "最大の max_paths と明示パス 1 本の Path ID を確保すること"
        );
    }

    /// 数値系 Multipath オプションの範囲外と整数以外を拒否すること
    #[cfg(not(windows))]
    #[test]
    fn multipath_numeric_options_reject_invalid_values() {
        for (options, expected) in [
            (
                &[
                    "--multipath-data-scheduler",
                    "redundant",
                    "--multipath-redundant-paths",
                    "0",
                ][..],
                "between 1 and 8",
            ),
            (
                &[
                    "--multipath-data-scheduler",
                    "redundant",
                    "--multipath-redundant-paths",
                    "9",
                ][..],
                "between 1 and 8",
            ),
            (
                &[
                    "--multipath-data-scheduler",
                    "redundant",
                    "--multipath-redundant-paths",
                    "x",
                ][..],
                "must be an integer",
            ),
            (
                &["--multipath-max-concurrent-validations", "0"][..],
                "greater than zero",
            ),
            (
                &["--multipath-max-concurrent-validations", "x"][..],
                "must be an integer",
            ),
            (
                &["--multipath-initial-max-path-id", "0"][..],
                "between 1 and 64",
            ),
            (
                &["--multipath-initial-max-path-id", "65"][..],
                "between 1 and 64",
            ),
            (
                &["--multipath-initial-max-path-id", "x"][..],
                "must be an integer",
            ),
            (
                &[
                    "--multipath-max-paths",
                    "64",
                    "--multipath-open-path",
                    "127.0.0.1:0,127.0.0.1:0",
                ][..],
                "beyond 64",
            ),
        ] {
            let mut args = BASE_ARGS.to_vec();
            args.extend_from_slice(&["--multipath", "aggregate"]);
            args.extend_from_slice(options);
            let error = parse_args(&args).err().expect("不正な値を拒否すること");
            let message = format!("{error:?}");
            assert!(
                message.contains(expected),
                "期待するエラーを含むこと ({expected}): {message}"
            );
        }
    }

    /// 損失検出は等号付き構文でも指定でき、送信スケジューラーと再送方針を上書きしないこと
    #[cfg(not(windows))]
    #[test]
    fn multipath_loss_detection_is_independent() {
        for (option, expected) in [
            ("--multipath-loss-detection=rfc9002", LossDetection::Rfc9002),
            (
                "--multipath-loss-detection=tolerant",
                LossDetection::Tolerant,
            ),
        ] {
            let mut args = BASE_ARGS.to_vec();
            args.extend_from_slice(&["--multipath", "aggregate", option]);
            let options = parse_args(&args)
                .expect("パースできること")
                .expect("設定が返ること")
                .multipath;
            assert_eq!(options.loss_detection, Some(expected));
            assert!(options.data_scheduler.is_none());
            assert!(options.retransmission.is_none());
        }
    }

    /// 未知の値を無視せず、オプション名と選択肢を含むエラーを返すこと
    #[test]
    fn multipath_policy_options_reject_unknown_values() {
        for (option, expected_value) in [
            ("--multipath-data-scheduler", "min-completion-time"),
            ("--multipath-retransmission", "cross-path-immediate"),
            ("--multipath-loss-detection", "rfc9002"),
            ("--multipath-ack-path", "shortest-path"),
            ("--multipath-congestion-control", "bbrv3"),
        ] {
            let mut args = BASE_ARGS.to_vec();
            args.extend_from_slice(&["--multipath", "aggregate", option, "unknown"]);
            let error = parse_args(&args).err().expect("未知の値は拒否すること");
            let message = format!("{error:?}");
            assert!(
                message.contains(option) && message.contains(expected_value),
                "オプション名と対応する値を示すこと: {message}"
            );
        }
    }

    /// 未知の Multipath モードを拒否すること
    #[test]
    fn multipath_rejects_unknown_modes() {
        let mut args = BASE_ARGS.to_vec();
        args.extend_from_slice(&["--multipath", "redundant"]);
        let error = match parse_args(&args) {
            Ok(_) => panic!("未知の Multipath モードを受理しないこと"),
            Err(error) => error,
        };
        let message = format!("{error:?}");
        assert!(
            message.contains("off, handover, aggregate, backup"),
            "受け付けるモードの一覧を含めること: {message}"
        );
    }

    /// インターフェースの許可と拒否を同時に指定できないこと
    #[test]
    fn multipath_rejects_allow_and_deny_interfaces_together() {
        let mut args = BASE_ARGS.to_vec();
        args.extend_from_slice(&[
            "--multipath",
            "handover",
            "--multipath-interface",
            "en0",
            "--multipath-interface-deny",
            "wlan0",
        ]);
        let error = match parse_args(&args) {
            Ok(_) => panic!("許可と拒否の同時指定を受理しないこと"),
            Err(error) => error,
        };
        let message = format!("{error:?}");
        assert!(
            message.contains("cannot be used together"),
            "同時指定できないことを示すこと: {message}"
        );
    }

    /// Multipath の各オプションを設定へ反映すること
    #[cfg(not(windows))]
    #[test]
    fn multipath_options_are_parsed() {
        let mut args = BASE_ARGS.to_vec();
        args.extend_from_slice(&[
            "--multipath",
            "aggregate",
            "--multipath-bind",
            "127.0.0.1:0",
            "--multipath-interface",
            "en0, wlan0",
            "--multipath-max-paths",
            "3",
            "--multipath-max-concurrent-validations",
            "6",
            "--multipath-data-scheduler",
            "redundant",
            "--multipath-redundant-paths",
            "3",
            "--multipath-ack-path",
            "sticky",
            "--multipath-retransmission",
            "selective-duplicate",
            "--multipath-loss-detection",
            "rfc9002",
            "--multipath-congestion-control",
            "bbrv2",
            "--multipath-network-monitor-ms",
            "1000",
            "--multipath-keep-alive-ms",
            "5000",
            "--multipath-open-path",
            "127.0.0.1:0=127.0.0.1:4433, [::1]:0",
            "--multipath-stats-ms",
            "1000",
        ]);
        let config = parse_args(&args)
            .expect("パースできること")
            .expect("設定が返ること");
        assert_eq!(config.multipath.mode, MultipathMode::Aggregate);
        assert_eq!(
            config.multipath.local_bind,
            Some(
                "127.0.0.1:0"
                    .parse()
                    .expect("ループバックアドレスのリテラルを解析できること")
            )
        );
        assert_eq!(
            config.multipath.interface_filter,
            InterfaceFilter::Allow(vec!["en0".to_string(), "wlan0".to_string()])
        );
        assert_eq!(config.multipath.max_paths, 3);
        assert_eq!(
            config.multipath.max_concurrent_validations, 6,
            "同時パス検証数の上限を反映すること"
        );
        assert_eq!(
            config.multipath.data_scheduler,
            Some(DataScheduler::Redundant { max_paths: 3 }),
            "冗長スケジューラーの最大パス数を反映すること"
        );
        assert_eq!(
            config.multipath.ack_path,
            Some(AckPathPolicy::Sticky),
            "ACK 返送パスを反映すること"
        );
        assert_eq!(
            config.multipath.retransmission,
            Some(RetransmissionPolicy::SelectiveDuplicate),
            "再送パスを反映すること"
        );
        assert_eq!(
            config.multipath.loss_detection,
            Some(LossDetection::Rfc9002),
            "損失検出を反映すること"
        );
        assert_eq!(
            config.multipath.congestion_control,
            Some(CongestionControl::BbrV2),
            "輻輳制御を反映すること"
        );
        assert_eq!(
            config.multipath.network_monitor_interval,
            Some(Duration::from_millis(1000))
        );
        assert_eq!(
            config.multipath.keep_alive_interval,
            Some(Duration::from_millis(5000))
        );
        assert_eq!(
            config.multipath.explicit_paths,
            vec![
                ExplicitPath {
                    local: "127.0.0.1:0"
                        .parse()
                        .expect("IPv4 のソケットアドレスを解析できること"),
                    remote: Some(
                        "127.0.0.1:4433"
                            .parse()
                            .expect("IPv4 のソケットアドレスを解析できること"),
                    ),
                },
                ExplicitPath {
                    local: "[::1]:0"
                        .parse()
                        .expect("IPv6 のソケットアドレスを解析できること"),
                    remote: None,
                },
            ]
        );
        assert_eq!(
            config.multipath.stats_interval,
            Some(Duration::from_millis(1000))
        );
        assert_eq!(
            config.multipath.initial_max_path_id, 4,
            "自動開設 3 本 (初期パスを含む) と明示 2 本の Path ID を確保すること"
        );
    }

    /// Multipath 専用の設定を指定しても native QUIC 以外では使えないこと
    #[cfg(not(windows))]
    #[test]
    fn multipath_requires_native_quic() {
        for transport in ["wt-h2", "wt-h3", "qmux", "auto"] {
            let mut args = BASE_ARGS.to_vec();
            args.extend_from_slice(&[
                "--multipath",
                "aggregate",
                "--transport",
                transport,
                "--multipath-loss-detection=rfc9002",
            ]);
            let error = parse_args(&args)
                .err()
                .expect("native QUIC でない経路の Multipath を拒否すること");
            let message = format!("{error:?}");
            assert!(
                message.contains("--transport quic"),
                "native QUIC が必要であることを示すこと ({transport}): {message}"
            );
        }
    }

    /// Windows では Multipath を指定できないこと
    #[cfg(windows)]
    #[test]
    fn multipath_is_rejected_on_windows() {
        let mut args = BASE_ARGS.to_vec();
        args.extend_from_slice(&["--multipath", "handover"]);
        let error = match parse_args(&args) {
            Ok(_) => panic!("Windows で Multipath を受理しないこと"),
            Err(error) => error,
        };
        let message = format!("{error:?}");
        assert!(
            message.contains("multipath QUIC is not supported on Windows"),
            "Windows では Multipath を利用できないことを示すこと: {message}"
        );
    }
}
