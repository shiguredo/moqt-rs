//! publisher の CLI 引数定義とパース
//!
//! noargs でオプションを定義し、[`Config`] にまとめる。

use base64ct::{Base64, Encoding};
use moq_cenc::key::ClearKey;
use shiguredo_moqt::message::common::TrackNamespace;
use shiguredo_moqt::moqt_uri::ServerUrl;
use shiguredo_moqt::msf::{MSF_CATALOG_TRACK_NAME, StreamMapping};
use tokio_moq::Transport;
use tokio_moq::multipath::MultipathOptions;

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

/// 映像キャプチャと映像エンコーダのオプション
///
/// `--device-id` から `--gop-duration` までを保持する。
struct VideoCaptureOptions {
    /// カメラデバイス ID
    device_id: Option<String>,
    /// 映像幅
    width: u32,
    /// `--width` を明示指定したかどうか
    width_explicit: bool,
    /// 映像高さ
    height: u32,
    /// `--height` を明示指定したかどうか
    height_explicit: bool,
    /// フレームレート
    fps: u32,
    /// `--fps` を明示指定したかどうか
    fps_explicit: bool,
    /// ターゲットビットレート kbps
    bitrate: u32,
    /// `--bitrate` を明示指定したかどうか
    bitrate_explicit: bool,
    /// 映像のキーフレーム間隔 (= Group 長) (ms)
    gop_duration_ms: u32,
    /// `--gop-duration` を明示指定したかどうか
    gop_duration_explicit: bool,
}

/// `--device-id` から `--gop-duration` までを解析する
fn parse_video_capture_options(args: &mut noargs::RawArgs) -> noargs::Result<VideoCaptureOptions> {
    let device_id: Option<String> = noargs::opt("device-id")
        .ty("ID")
        .doc("Camera device ID")
        .take(args)
        .present_and_then(|o| Ok::<_, std::convert::Infallible>(o.value().to_string()))?;

    let (width, width_explicit) = take_u32(args, "width", "PX", "Video width", "1280")?;

    let (height, height_explicit) = take_u32(args, "height", "PX", "Video height", "720")?;

    let (fps, fps_explicit) = take_u32(args, "fps", "FPS", "Frame rate", "30")?;

    let (bitrate, bitrate_explicit) =
        take_u32(args, "bitrate", "KBPS", "Target bitrate in kbps", "2000")?;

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
        .take(args);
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

    Ok(VideoCaptureOptions {
        device_id,
        width,
        width_explicit,
        height,
        height_explicit,
        fps,
        fps_explicit,
        bitrate,
        bitrate_explicit,
        gop_duration_ms,
        gop_duration_explicit,
    })
}

/// トラックとパブリッシュのオプション
struct TrackOptions {
    /// Track Namespace
    namespace: TrackNamespace,
    /// トラック名
    track_name: String,
    /// 実カメラを掴まず raden で疑似映像を生成するかどうか
    fake_capture_device: bool,
}

/// `--namespace` / `--track-name` / `--fake-capture-device` を解析する
fn parse_track_options(
    args: &mut noargs::RawArgs,
    url: &ServerUrl,
) -> noargs::Result<TrackOptions> {
    let namespace: TrackNamespace = tokio_moq::cli::parse_namespace(args, url)?;

    let track_name: String = noargs::opt("track-name")
        .ty("NAME")
        .doc("Track name")
        .default("video")
        .take(args)
        .then(|o| Ok::<_, std::convert::Infallible>(o.value().to_string()))?;

    let fake_capture_device: bool = noargs::flag("fake-capture-device")
        .doc("Use raden-generated synthetic video and 440 Hz sine wave audio instead of real devices")
        .take(args)
        .is_present();

    Ok(TrackOptions {
        namespace,
        track_name,
        fake_capture_device,
    })
}

/// 映像トラックのオプション
struct VideoOptions {
    /// 映像コーデック
    video_codec: VideoCodec,
    /// `--video-codec` を明示指定したかどうか
    video_codec_explicit: bool,
    /// 映像トラックを送信しないかどうか (`--no-video`)
    no_video: bool,
}

/// `--video-codec` と `--no-video` を解析する
fn parse_video_options(args: &mut noargs::RawArgs) -> noargs::Result<VideoOptions> {
    let video_codec_opt = noargs::opt("video-codec")
        .ty("CODEC")
        .doc("Video codec (av1 | h264 | h265 | vp8 | vp9). h264/h265 require macOS")
        .default("av1")
        .take(args);
    let video_codec_explicit = is_explicit(&video_codec_opt);
    let video_codec: VideoCodec = video_codec_opt.then(|o| VideoCodec::parse(o.value()))?;

    let no_video: bool = noargs::flag("no-video")
        .doc("Disable video track publication")
        .take(args)
        .is_present();

    Ok(VideoOptions {
        video_codec,
        video_codec_explicit,
        no_video,
    })
}

/// 配信フラグのオプション
struct PublishFlagOptions {
    /// 音声トラックを送信しないかどうか (`--no-audio`)
    no_audio: bool,
    /// cmaf 映像の SAP Type timeline track を発行するかどうか (`--sap-timeline`)
    sap_timeline: bool,
    /// namespace を告知しないかどうか (`--no-announce-namespace`)
    no_announce_namespace: bool,
}

/// `--no-audio` / `--sap-timeline` / `--no-announce-namespace` を解析する
fn parse_publish_flag_options(args: &mut noargs::RawArgs) -> noargs::Result<PublishFlagOptions> {
    let no_audio: bool = noargs::flag("no-audio")
        .doc("Disable audio track publication")
        .take(args)
        .is_present();

    let sap_timeline: bool = noargs::flag("sap-timeline")
        .doc(
            "Publish a SAP Type timeline track for the cmaf video track (requires --packaging cmaf)",
        )
        .take(args)
        .is_present();

    let no_announce_namespace: bool = noargs::flag("no-announce-namespace")
        .doc("Disable PUBLISH_NAMESPACE announcement after publishing tracks")
        .take(args)
        .is_present();

    Ok(PublishFlagOptions {
        no_audio,
        sap_timeline,
        no_announce_namespace,
    })
}

/// 音声トラックと datagram 配送のオプション
struct AudioOptions {
    /// 音声入力デバイス ID
    audio_device_id: Option<String>,
    /// 音声ターゲットビットレート kbps
    audio_bitrate: u32,
    /// `--audio-bitrate` を明示指定したかどうか
    audio_bitrate_explicit: bool,
    /// 音声コーデック
    audio_codec: AudioCodec,
    /// `--audio-codec` を明示指定したかどうか
    audio_codec_explicit: bool,
    /// object datagram の上限サイズ (bytes)
    datagram_max_size: usize,
    /// `--datagram-max-size` を明示指定したかどうか
    datagram_max_size_explicit: bool,
    /// 音声トラックを subgroup で送るかどうか (`--audio-subgroup`)
    audio_subgroup: bool,
    /// 音声 Object を 1 つにつき何回 datagram で送るか (1〜3)
    audio_redundancy: u8,
    /// `--audio-redundancy` を明示指定したかどうか
    audio_redundancy_explicit: bool,
}

/// 音声トラックと datagram 配送のオプションを解析する
fn parse_audio_options(args: &mut noargs::RawArgs) -> noargs::Result<AudioOptions> {
    let audio_device_id: Option<String> = noargs::opt("audio-device-id")
        .ty("ID")
        .doc("Audio input device ID")
        .take(args)
        .present_and_then(|o| Ok::<_, std::convert::Infallible>(o.value().to_string()))?;

    let (audio_bitrate, audio_bitrate_explicit) = take_u32(
        args,
        "audio-bitrate",
        "KBPS",
        "Audio target bitrate in kbps",
        "64",
    )?;

    let audio_codec_opt = noargs::opt("audio-codec")
        .ty("CODEC")
        .doc("Audio codec (opus | aac). aac requires macOS")
        .default("opus")
        .take(args);
    let audio_codec_explicit = is_explicit(&audio_codec_opt);
    let audio_codec: AudioCodec = audio_codec_opt.then(|o| AudioCodec::parse(o.value()))?;

    // `.default()` は `&'static str` しか取れないため、`DEFAULT_DATAGRAM_MAX_SIZE` と
    // 一致する値を文字列で渡す (一致は単体テストで固定する)
    let datagram_max_size_opt = noargs::opt("datagram-max-size")
        .ty("BYTES")
        .doc("Maximum size of an object datagram in bytes")
        .default("1160")
        .take(args);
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
        .take(args)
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
        .take(args);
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

    Ok(AudioOptions {
        audio_device_id,
        audio_bitrate,
        audio_bitrate_explicit,
        audio_codec,
        audio_codec_explicit,
        datagram_max_size,
        datagram_max_size_explicit,
        audio_subgroup,
        audio_redundancy,
        audio_redundancy_explicit,
    })
}

/// MSF カタログと Object 保持時間のオプション
struct CatalogOptions {
    /// MSF カタログのターゲットレイテンシ (ms)
    target_latency_ms: u32,
    /// publish した Object を保持する時間窓 (ms)
    cache_duration_ms: u64,
}

/// `--target-latency` と `--cache-duration` を解析する
fn parse_catalog_options(args: &mut noargs::RawArgs) -> noargs::Result<CatalogOptions> {
    // `.default()` は `&'static str` しか取れないため、`DEFAULT_TARGET_LATENCY_MS` と
    // 一致する値を文字列で渡す (一致は単体テストで固定する)
    let target_latency_opt = noargs::opt("target-latency")
        .ty("MS")
        .doc("Target latency in milliseconds for the catalog")
        .default("200")
        .take(args);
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
        .take(args);
    let cache_duration_ms = cache_duration_opt.then(|o| {
        let value = o.value();
        value.parse::<u64>().map_err(|_| {
            format!(
                "--cache-duration must be a non-negative integer in milliseconds (default {}): {value}",
                DEFAULT_CACHE_DURATION_MS
            )
        })
    })?;

    Ok(CatalogOptions {
        target_latency_ms,
        cache_duration_ms,
    })
}

/// 入力ソースのオプション
struct InputOptions {
    /// MP4 ファイルの映像トラックをパススルー配信する入力パス
    input_mp4: Option<String>,
    /// MP4 ファイルを再エンコードして配信する入力パス
    input_mp4_reencode: Option<String>,
    /// fMP4 (CMAF) ファイルを LOCMAF packaging で配信する入力パス
    input_cmaf: Option<String>,
    /// fMP4 (CMAF) ファイルの音声トラックを LOCMAF packaging で配信する入力パス
    input_cmaf_audio: Option<String>,
}

/// `--input-mp4` から `--input-cmaf-audio` までを解析する
fn parse_input_options(args: &mut noargs::RawArgs) -> noargs::Result<InputOptions> {
    let input_mp4: Option<String> = noargs::opt("input-mp4")
        .ty("PATH")
        .doc("Publish the video track of an MP4 file without re-encoding (audio is not published)")
        .take(args)
        .present_and_then(|o| Ok::<_, std::convert::Infallible>(o.value().to_string()))?;

    let input_mp4_reencode: Option<String> = noargs::opt("input-mp4-reencode")
        .ty("PATH")
        .doc("Decode and re-encode the video and audio tracks of an MP4 file")
        .take(args)
        .present_and_then(|o| Ok::<_, std::convert::Infallible>(o.value().to_string()))?;

    let input_cmaf: Option<String> = noargs::opt("input-cmaf")
        .ty("PATH")
        .doc(
            "Publish the video track of a fragmented MP4 (CMAF) file as LOCMAF packaging \
             without re-encoding (audio is not published)",
        )
        .take(args)
        .present_and_then(|o| Ok::<_, std::convert::Infallible>(o.value().to_string()))?;

    let input_cmaf_audio: Option<String> = noargs::opt("input-cmaf-audio")
        .ty("PATH")
        .doc(
            "Publish the audio track of a fragmented MP4 (CMAF) file as LOCMAF packaging \
             without re-encoding. The file must contain a single audio trak (Opus, mp4a, or a \
             protected enca whose frma is Opus or mp4a); \
             with --input-cmaf, video and audio are read from separate files",
        )
        .take(args)
        .present_and_then(|o| Ok::<_, std::convert::Infallible>(o.value().to_string()))?;

    Ok(InputOptions {
        input_mp4,
        input_mp4_reencode,
        input_cmaf,
        input_cmaf_audio,
    })
}

/// DRM と ClearKey のオプション
struct DrmOptions {
    /// 入力 CMAF の DRM システム
    drm_system: Option<DrmSystem>,
    /// カタログの `drmSystem.laURL` に載せるライセンスサーバーの URL
    drm_la_url: Option<String>,
    /// ClearKey で LOCMAF / cmaf を暗号化する鍵
    clear_key: Option<ClearKey>,
}

/// `--drm-system` / `--drm-la-url` / `--clear-key` を解析する
fn parse_drm_options(args: &mut noargs::RawArgs) -> noargs::Result<DrmOptions> {
    let drm_system: Option<DrmSystem> = noargs::opt("drm-system")
        .ty("SYSTEM")
        .doc(
            "DRM system of the protected CMAF input (clearkey | widevine). ClearKey can omit \
             the pssh box; specify clearkey to synthesize it from tenc.default_kid. Requires \
             --input-cmaf or --input-cmaf-audio",
        )
        .take(args)
        .present_and_then(|o| DrmSystem::parse(o.value()))?;

    let drm_la_url: Option<String> = noargs::opt("drm-la-url")
        .ty("URL")
        .doc(
            "License server URL published as drmSystem.laURL for the ClearKey or Widevine \
             entry. The value is delivered to every subscriber, so do not include credentials. \
             Requires --input-cmaf or --input-cmaf-audio",
        )
        .take(args)
        .present_and_then(|o| Ok::<_, std::convert::Infallible>(o.value().to_string()))?;

    let clear_key_value: Option<String> = noargs::opt("clear-key")
        .ty("KID:KEY")
        .doc(
            "Encrypt the published LOCMAF or CMAF tracks with ClearKey. KID and KEY are 32 \
             hexadecimal digits separated by ':' (a hyphenated KID is also accepted). Requires \
             --packaging locmaf or cmaf. Development use only: the key is visible in the process list \
             and is never written to the logs",
        )
        .take(args)
        .present_and_then(|o| Ok::<_, std::convert::Infallible>(o.value().to_string()))?;
    let clear_key = match clear_key_value {
        Some(value) => Some(ClearKey::parse(&value).map_err(|e| {
            noargs::Error::other(
                args,
                format!(
                    "--clear-key must be KID:KEY with 32 hexadecimal digits (a hyphenated KID is also accepted): {e}"
                ),
            )
        })?),
        None => None,
    };

    Ok(DrmOptions {
        drm_system,
        drm_la_url,
        clear_key,
    })
}

/// Event Message (emsg) のオプション
struct EmsgOptions {
    /// cmaf の Event Message box の `scheme_id_uri`
    emsg_scheme_uri: Option<String>,
    /// Event Message box の `value`
    emsg_value: Option<String>,
    /// `--emsg-data-base64` が指定されたかどうか
    emsg_data_provided: bool,
    /// Event Message box の `message_data` (`--emsg-data-base64` を decode した値)
    emsg_data: Vec<u8>,
}

/// `--emsg-scheme-uri` / `--emsg-value` / `--emsg-data-base64` を解析する
fn parse_emsg_options(args: &mut noargs::RawArgs) -> noargs::Result<EmsgOptions> {
    let emsg_scheme_uri: Option<String> = noargs::opt("emsg-scheme-uri")
        .ty("URI")
        .doc(
            "Declare and emit a cmaf Event Message box (emsg) on each video keyframe \
             Object. Requires --packaging cmaf with a video track; cannot be used with \
             --input-cmaf or --input-cmaf-audio",
        )
        .take(args)
        .present_and_then(|o| Ok::<_, std::convert::Infallible>(o.value().to_string()))?;
    let emsg_value: Option<String> = noargs::opt("emsg-value")
        .ty("VALUE")
        .doc(
            "Value carried in the emsg box and declared in the catalog emsg field. \
             Requires --emsg-scheme-uri; when omitted the box value is empty and the \
             catalog value is omitted",
        )
        .take(args)
        .present_and_then(|o| Ok::<_, std::convert::Infallible>(o.value().to_string()))?;
    let emsg_data_base64: Option<String> = noargs::opt("emsg-data-base64")
        .ty("BASE64")
        .doc(
            "Base64-encoded message_data for the emsg box. Requires --emsg-scheme-uri; \
             defaults to empty",
        )
        .take(args)
        .present_and_then(|o| Ok::<_, std::convert::Infallible>(o.value().to_string()))?;
    let emsg_data_provided = emsg_data_base64.is_some();
    // base64ct のエラーは入力値を含み得るため、値そのものをエラーメッセージへ出さない
    let emsg_data = match emsg_data_base64 {
        Some(value) => Base64::decode_vec(&value)
            .map_err(|_| noargs::Error::other(args, "--emsg-data-base64 must be Base64 encoded"))?,
        None => Vec::new(),
    };

    Ok(EmsgOptions {
        emsg_scheme_uri,
        emsg_value,
        emsg_data_provided,
        emsg_data,
    })
}

/// `--drm-cert-url` を解析する
///
/// カタログの `drmSystem.certURL` に載せる FairPlay の証明書サーバーの URL を返す。
/// 値はログとエラーメッセージに出さない。
fn parse_drm_cert_url(args: &mut noargs::RawArgs) -> noargs::Result<Option<String>> {
    let drm_cert_url: Option<String> = noargs::opt("drm-cert-url")
        .ty("URL")
        .doc(
            "Certificate server URL published as drmSystem.certURL of the FairPlay entry. \
             The input does not have to carry a FairPlay pssh box. The value is delivered to \
             every subscriber, so do not include credentials. Requires --input-cmaf (the \
             certificate URL applies to the video CMAF track)",
        )
        .take(args)
        .present_and_then(|o| Ok::<_, std::convert::Infallible>(o.value().to_string()))?;

    Ok(drm_cert_url)
}

/// stream mapping と packaging のオプション
struct PackagingOptions {
    /// loc / cmaf packaging の Object を MOQT Stream へ割り当てるモード
    stream_mapping: StreamMapping,
    /// `--stream-mapping` を明示指定したかどうか
    stream_mapping_explicit: bool,
    /// メディアの packaging 種別
    packaging: Packaging,
    /// `--packaging` を明示指定したかどうか
    packaging_explicit: bool,
}

/// `--stream-mapping` と `--packaging` を解析する
fn parse_packaging_options(args: &mut noargs::RawArgs) -> noargs::Result<PackagingOptions> {
    let stream_mapping_opt = noargs::opt("stream-mapping")
        .ty("MODE")
        .doc(
            "LOC / CMAF to MOQT stream mapping for the video track (group = one subgroup per group, object = one subgroup per object). The mode is announced in the catalog packagingMetadata",
        )
        .default("group")
        .take(args);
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
        .take(args);
    let packaging_explicit = is_explicit(&packaging_opt);
    let packaging: Packaging = packaging_opt.then(|o| Packaging::parse(o.value()))?;

    Ok(PackagingOptions {
        stream_mapping,
        stream_mapping_explicit,
        packaging,
        packaging_explicit,
    })
}

/// すべての CLI オプションの解析結果
struct CliOptions {
    /// 映像キャプチャと映像エンコーダのオプション
    video_capture: VideoCaptureOptions,
    /// トラックとパブリッシュのオプション
    track: TrackOptions,
    /// 映像トラックのオプション
    video: VideoOptions,
    /// 配信フラグのオプション
    publish_flags: PublishFlagOptions,
    /// 音声トラックと datagram 配送のオプション
    audio: AudioOptions,
    /// MSF カタログと Object 保持時間のオプション
    catalog: CatalogOptions,
    /// 入力ソースのオプション
    input: InputOptions,
    /// DRM と ClearKey のオプション
    drm: DrmOptions,
    /// Event Message (emsg) のオプション
    emsg: EmsgOptions,
    /// カタログの `drmSystem.certURL` に載せる FairPlay の証明書サーバーの URL
    drm_cert_url: Option<String>,
    /// stream mapping と packaging のオプション
    packaging: PackagingOptions,
}

/// 解析順序を保ったまま CLI オプションをまとめて解析する
///
/// オプションの解析順序はヘルプの表示順とエラーの優先順位に影響するため、
/// 元の順序を変えないこと。
fn parse_cli_options(args: &mut noargs::RawArgs, url: &ServerUrl) -> noargs::Result<CliOptions> {
    let video_capture = parse_video_capture_options(args)?;
    let track = parse_track_options(args, url)?;
    let video = parse_video_options(args)?;
    let publish_flags = parse_publish_flag_options(args)?;
    let audio = parse_audio_options(args)?;
    let catalog = parse_catalog_options(args)?;
    let input = parse_input_options(args)?;
    let drm = parse_drm_options(args)?;
    let emsg = parse_emsg_options(args)?;
    let drm_cert_url = parse_drm_cert_url(args)?;
    let packaging = parse_packaging_options(args)?;

    Ok(CliOptions {
        video_capture,
        track,
        video,
        publish_flags,
        audio,
        catalog,
        input,
        drm,
        emsg,
        drm_cert_url,
        packaging,
    })
}

/// 有効なトラックと音声の配送方法
struct DerivedState {
    /// `--input-cmaf-audio` が指定されたかどうか
    cmaf_audio: bool,
    /// 映像トラックを配信するかどうか
    video_enabled: bool,
    /// 音声トラックを配信するかどうか
    audio_enabled: bool,
    /// 音声トラックを datagram で送るかどうか
    audio_datagram: bool,
}

/// 入力種別と packaging から有効なトラックと配送方法を導出する
fn derive_state(options: &CliOptions) -> DerivedState {
    // --input-cmaf-audio だけを指定したときは音声だけを配信するため、映像キャプチャと映像
    // エンコーダを開かない。--input-cmaf と併用したときは映像トラックも配信する
    let cmaf_audio = options.input.input_cmaf_audio.is_some();
    let video_enabled =
        !(options.video.no_video || (cmaf_audio && options.input.input_cmaf.is_none()));
    // --input-mp4 / --input-cmaf は映像トラックだけを配信するため、音声トラックは常に配信
    // しない。--input-cmaf-audio を併用したときだけ音声トラックを配信する
    let audio_enabled = !options.publish_flags.no_audio
        && options.input.input_mp4.is_none()
        && (options.input.input_cmaf.is_none() || cmaf_audio);
    // LOCMAF と cmaf の音声は常に subgroup 配送であり、datagram を使わない。
    // cmaf の音声は既定の group stream mapping (Subgroup 0 に置く SHOULD、
    // draft-ietf-moq-cmsf-02 §3.5 / draft-ietf-moq-msf-02 §6) で送るため、
    // `--audio-subgroup` の指定がなくても subgroup で送る
    let audio_datagram = !options.audio.audio_subgroup
        && !cmaf_audio
        && options.packaging.packaging == Packaging::Loc;

    DerivedState {
        cmaf_audio,
        video_enabled,
        audio_enabled,
        audio_datagram,
    }
}

/// 解析結果を検証する
///
/// 検証の順序と警告の順序は利用者に見えるエラーの優先順位に影響するため、
/// 元の順序を変えないこと。
fn validate_options(
    args: &noargs::RawArgs,
    options: &CliOptions,
    state: &DerivedState,
) -> noargs::Result<()> {
    validate_input_packaging_conflicts(args, options, state)?;
    warn_ignored_audio_options(options, state);
    if !args.metadata().help_mode {
        validate_track_names(args, options, state)?;
        validate_mp4_exclusivity(args, options)?;
        validate_clear_key(args, options, state)?;
        validate_emsg_scheme(args, options, state)?;
        validate_sap_timeline(args, options, state)?;
        validate_emsg_nul(args, options)?;
        validate_drm_requirements(args, options)?;
        validate_input_mp4(args, options, state)?;
        validate_input_mp4_reencode(args, options)?;
        validate_input_cmaf(args, options, state)?;
        validate_input_cmaf_audio(args, options)?;
        validate_at_least_one_track(args, state)?;
    }
    Ok(())
}

/// 音声の CMAF 入力と MP4 入力の排他、および packaging の排他を検証する
fn validate_input_packaging_conflicts(
    args: &noargs::RawArgs,
    options: &CliOptions,
    state: &DerivedState,
) -> noargs::Result<()> {
    // 音声の CMAF 入力と MP4 の入力は排他である。`--input-mp4` の検証は映像の有効を
    // 前提にするため、`--input-cmaf-audio` が映像を無効にした状態で先に評価されると
    // 誤ったメッセージになる。ここで先に排他を検査する。
    if state.cmaf_audio
        && (options.input.input_mp4.is_some() || options.input.input_mp4_reencode.is_some())
    {
        return Err(noargs::Error::other(
            args,
            "--input-cmaf-audio and --input-mp4 / --input-mp4-reencode cannot be used together",
        ));
    }

    // LOCMAF は入力を packaging として固定するため、`--packaging` と併用できない
    // (draft-einarsson-moq-locmaf-02 §5)
    if options.packaging.packaging_explicit
        && (options.input.input_cmaf.is_some() || options.input.input_cmaf_audio.is_some())
    {
        return Err(noargs::Error::other(
            args,
            "--packaging cannot be used with --input-cmaf or --input-cmaf-audio (LOCMAF fixes the packaging to locmaf)",
        ));
    }
    // LOCMAF も streamMapping を定義しない (draft-einarsson-moq-locmaf-02 §5)
    if options.packaging.packaging == Packaging::Locmaf && options.packaging.stream_mapping_explicit
    {
        return Err(noargs::Error::other(
            args,
            "--stream-mapping cannot be used with --packaging locmaf (LOCMAF does not define streamMapping)",
        ));
    }
    Ok(())
}

/// datagram 配送を使わない場合に無視される音声オプションを警告する
fn warn_ignored_audio_options(options: &CliOptions, state: &DerivedState) {
    // datagram 配送を使わない場合、上限の指定は意味を持たない (黙って捨てずに警告する)
    // --input-cmaf / --input-cmaf-audio は音声の組み立てが通常と異なるため、それぞれ専用の
    // 警告を出す。ここで一般的な警告も出すと同じオプションについて 2 行の警告になる。
    if options.input.input_cmaf.is_none() && !state.cmaf_audio {
        if options.audio.audio_subgroup && !state.audio_enabled {
            tracing::warn!("--audio-subgroup is ignored because the audio track is not published");
        }
        if options.audio.datagram_max_size_explicit
            && (!state.audio_datagram || !state.audio_enabled)
        {
            tracing::warn!(
                "--datagram-max-size is ignored because the audio track is not sent as datagrams"
            );
        }
        // 冗長化は datagram 配送のときだけ意味を持つ。subgroup 配送は Data Stream が再送される
        // ため、同じ Object を 2 回以上送る意味が無い (黙って捨てずに警告する)
        if options.audio.audio_redundancy_explicit
            && (!state.audio_datagram || !state.audio_enabled)
        {
            tracing::warn!(
                "--audio-redundancy is ignored because the audio track is not sent as datagrams"
            );
        }
    }
}

/// トラック名が音声・カタログ・SAP timeline の固定トラック名と衝突しないことを検証する
fn validate_track_names(
    args: &noargs::RawArgs,
    options: &CliOptions,
    state: &DerivedState,
) -> noargs::Result<()> {
    // トラック名が音声やカタログのトラック名と衝突すると、購読の解決 (track 名 → alias) が
    // 映像側へ倒れ、別のトラックへの購読が映像のキーフレーム要求として扱われる
    if state.video_enabled && state.audio_enabled && options.track.track_name == AUDIO_TRACK_NAME {
        return Err(noargs::Error::other(
            args,
            format!(
                "--track-name must not be {AUDIO_TRACK_NAME} while the audio track is published"
            ),
        ));
    }
    if state.video_enabled && options.track.track_name.as_bytes() == MSF_CATALOG_TRACK_NAME {
        return Err(noargs::Error::other(
            args,
            format!(
                "--track-name must not be the catalog track name ({})",
                String::from_utf8_lossy(MSF_CATALOG_TRACK_NAME)
            ),
        ));
    }
    if state.video_enabled
        && options.publish_flags.sap_timeline
        && options.track.track_name == SAP_TIMELINE_TRACK_NAME
    {
        return Err(noargs::Error::other(
            args,
            format!(
                "--track-name must not be {SAP_TIMELINE_TRACK_NAME} while --sap-timeline is enabled"
            ),
        ));
    }
    Ok(())
}

/// `--input-mp4` と `--input-mp4-reencode` の排他を検証する
fn validate_mp4_exclusivity(args: &noargs::RawArgs, options: &CliOptions) -> noargs::Result<()> {
    if options.input.input_mp4.is_some() && options.input.input_mp4_reencode.is_some() {
        return Err(noargs::Error::other(
            args,
            "--input-mp4 and --input-mp4-reencode cannot be used together",
        ));
    }
    Ok(())
}

/// ClearKey 暗号化のオプションの組み合わせを検証する
fn validate_clear_key(
    args: &noargs::RawArgs,
    options: &CliOptions,
    state: &DerivedState,
) -> noargs::Result<()> {
    // --input-cmaf 系は入力が既に CMAF なので、組み立て直す LOCMAF / cmaf の暗号化とは
    // 併用できない。`--packaging` 自体も併用できないため、packaging を案内すると行き止まりになる
    if options.drm.clear_key.is_some()
        && (options.input.input_cmaf.is_some() || options.input.input_cmaf_audio.is_some())
    {
        return Err(noargs::Error::other(
            args,
            "--clear-key cannot be used with --input-cmaf or --input-cmaf-audio (the input is already packaged)",
        ));
    }
    // --clear-key はライブ LOCMAF / cmaf の暗号化に使う
    if options.drm.clear_key.is_some()
        && !matches!(
            options.packaging.packaging,
            Packaging::Locmaf | Packaging::Cmaf
        )
    {
        return Err(noargs::Error::other(
            args,
            "--clear-key requires --packaging locmaf or cmaf",
        ));
    }
    if options.drm.clear_key.is_some()
        && (options.drm.drm_system.is_some() || options.drm_cert_url.is_some())
    {
        return Err(noargs::Error::other(
            args,
            "--clear-key cannot be used with --drm-system or --drm-cert-url (the input is not already protected)",
        ));
    }
    // 映像の CENC は H.264 / H.265 / AV1 / VP9 の subsample 暗号化に対応する。
    // VP8 は VP9 binding が clear 範囲を定めておらず、参照実装も full-sample 暗号化の
    // ままであるため対象外とする。`--input-mp4` のパススルーは入力ファイルのコーデック
    // を使うため CLI では判定できない。対応していないコーデックの MP4 は、起動時の
    // 読み込みで unsupported video codec のエラーになる
    if options.drm.clear_key.is_some()
        && state.video_enabled
        && options.input.input_mp4.is_none()
        && matches!(options.video.video_codec, VideoCodec::Vp8)
    {
        return Err(noargs::Error::other(
            args,
            "--clear-key does not support VP8 video; specify --video-codec av1, h264, h265, or vp9, or use --no-video",
        ));
    }
    Ok(())
}

/// Event Message box のオプションの組み合わせを検証する
fn validate_emsg_scheme(
    args: &noargs::RawArgs,
    options: &CliOptions,
    state: &DerivedState,
) -> noargs::Result<()> {
    // Event Message box は cmaf の映像キーフレーム Object に載せる。入力が既に
    // パッケージされている LOCMAF 入力や、cmaf 以外の packaging、映像を配信しない
    // 設定では生成先が無いため受け付けない
    if options.emsg.emsg_scheme_uri.is_some() {
        if options.input.input_cmaf.is_some() || options.input.input_cmaf_audio.is_some() {
            return Err(noargs::Error::other(
                args,
                "--emsg-scheme-uri cannot be used with --input-cmaf or --input-cmaf-audio (the input is already packaged)",
            ));
        }
        if options.packaging.packaging != Packaging::Cmaf {
            return Err(noargs::Error::other(
                args,
                "--emsg-scheme-uri requires --packaging cmaf",
            ));
        }
        if !state.video_enabled {
            return Err(noargs::Error::other(
                args,
                "--emsg-scheme-uri cannot be used with --no-video",
            ));
        }
    }
    if options.emsg.emsg_scheme_uri.is_none()
        && (options.emsg.emsg_value.is_some() || options.emsg.emsg_data_provided)
    {
        return Err(noargs::Error::other(
            args,
            "--emsg-value and --emsg-data-base64 require --emsg-scheme-uri",
        ));
    }
    Ok(())
}

/// SAP Type timeline のオプションの組み合わせを検証する
fn validate_sap_timeline(
    args: &noargs::RawArgs,
    options: &CliOptions,
    state: &DerivedState,
) -> noargs::Result<()> {
    // SAP Type timeline は cmaf 映像の Group / Object 境界に対応する track として
    // 組み立てる。入力が既にパッケージされている LOCMAF 入力、cmaf 以外の packaging、
    // 映像を配信しない設定では対象が無いため受け付けない
    if options.publish_flags.sap_timeline {
        if options.input.input_cmaf.is_some() || options.input.input_cmaf_audio.is_some() {
            return Err(noargs::Error::other(
                args,
                "--sap-timeline cannot be used with --input-cmaf or --input-cmaf-audio (the input is already packaged)",
            ));
        }
        if options.packaging.packaging != Packaging::Cmaf {
            return Err(noargs::Error::other(
                args,
                "--sap-timeline requires --packaging cmaf",
            ));
        }
        if !state.video_enabled {
            return Err(noargs::Error::other(
                args,
                "--sap-timeline cannot be used with --no-video",
            ));
        }
    }
    Ok(())
}

/// Event Message box の文字列に NUL バイトが含まれないことを検証する
fn validate_emsg_nul(args: &noargs::RawArgs, options: &CliOptions) -> noargs::Result<()> {
    // NUL は emsg box の NUL 終端文字列に書けないため、最初の chunk で失敗する前に拒否する
    if options
        .emsg
        .emsg_scheme_uri
        .as_deref()
        .is_some_and(|value| value.as_bytes().contains(&0))
        || options
            .emsg
            .emsg_value
            .as_deref()
            .is_some_and(|value| value.as_bytes().contains(&0))
    {
        return Err(noargs::Error::other(
            args,
            "--emsg-scheme-uri and --emsg-value must not contain a NUL byte",
        ));
    }
    Ok(())
}

/// DRM オプションが保護された CMAF track を対象にしていることを検証する
fn validate_drm_requirements(args: &noargs::RawArgs, options: &CliOptions) -> noargs::Result<()> {
    // DRM のオプションは保護された CMAF track に配線する。映像 (--input-cmaf) と
    // 音声 (--input-cmaf-audio) のどちらの入力でも受け付ける。--clear-key では
    // 出力を暗号化するため、--drm-la-url だけを併用できる。
    // エラーメッセージには --drm-la-url の値を出さない
    if (options.drm.drm_system.is_some() || options.drm.drm_la_url.is_some())
        && options.input.input_cmaf.is_none()
        && options.input.input_cmaf_audio.is_none()
        && options.drm.clear_key.is_none()
    {
        return Err(noargs::Error::other(
            args,
            "--drm-system and --drm-la-url require --input-cmaf, --input-cmaf-audio, or --clear-key (the DRM options apply to the protected CMAF track)",
        ));
    }
    if options.drm.drm_la_url.as_deref() == Some("") {
        return Err(noargs::Error::other(args, "--drm-la-url must not be empty"));
    }
    // FairPlay の certURL は映像 track の Content Protection に使う。DRM の signaling を
    // 作らない経路で受け付けると、指定したのに保護されていないカタログが出る。
    // エラーメッセージには --drm-cert-url の値を出さない
    if options.drm_cert_url.is_some() && options.input.input_cmaf.is_none() {
        return Err(noargs::Error::other(
            args,
            "--drm-cert-url requires --input-cmaf (the FairPlay certificate URL applies to the video CMAF track)",
        ));
    }
    if options.drm_cert_url.as_deref() == Some("") {
        return Err(noargs::Error::other(
            args,
            "--drm-cert-url must not be empty",
        ));
    }
    Ok(())
}

/// `--input-mp4` の検証と、無視されるオプションの警告を行う
fn validate_input_mp4(
    args: &noargs::RawArgs,
    options: &CliOptions,
    state: &DerivedState,
) -> noargs::Result<()> {
    let Some(path) = options.input.input_mp4.as_deref() else {
        return Ok(());
    };
    if path.is_empty() {
        return Err(noargs::Error::other(args, "--input-mp4 must not be empty"));
    }
    if options.video.video_codec_explicit {
        return Err(noargs::Error::other(
            args,
            "--input-mp4 cannot be used with --video-codec (the codec is detected from the MP4)",
        ));
    }
    if options.video_capture.width_explicit
        || options.video_capture.height_explicit
        || options.video_capture.fps_explicit
    {
        return Err(noargs::Error::other(
            args,
            "--input-mp4 cannot be used with --width / --height / --fps (they are detected from the MP4)",
        ));
    }
    if !state.video_enabled {
        return Err(noargs::Error::other(
            args,
            "--input-mp4 cannot be used with --no-video (the MP4 video track is the publishing source)",
        ));
    }
    // 無視するオプションは黙って捨てずに警告する
    if options.video_capture.device_id.is_some() {
        tracing::warn!("--device-id is ignored when --input-mp4 is set");
    }
    if options.track.fake_capture_device {
        tracing::warn!("--fake-capture-device is ignored when --input-mp4 is set");
    }
    if options.video_capture.gop_duration_explicit {
        tracing::warn!(
            "--gop-duration is ignored when --input-mp4 is set (groups start at the keyframes in the MP4)"
        );
    }
    if options.video_capture.bitrate_explicit {
        tracing::warn!(
            "--bitrate is ignored when --input-mp4 is set (the catalog bitrate is computed from the MP4)"
        );
    }
    if options.audio.audio_device_id.is_some() {
        tracing::warn!(
            "--audio-device-id is ignored when --input-mp4 is set (audio is not published)"
        );
    }
    if options.audio.audio_bitrate_explicit {
        tracing::warn!(
            "--audio-bitrate is ignored when --input-mp4 is set (audio is not published)"
        );
    }
    if options.audio.audio_subgroup {
        tracing::warn!(
            "--audio-subgroup is ignored when --input-mp4 is set (audio is not published)"
        );
    }
    Ok(())
}

/// `--input-mp4-reencode` の検証と、無視されるオプションの警告を行う
fn validate_input_mp4_reencode(args: &noargs::RawArgs, options: &CliOptions) -> noargs::Result<()> {
    let Some(path) = options.input.input_mp4_reencode.as_deref() else {
        return Ok(());
    };
    if path.is_empty() {
        return Err(noargs::Error::other(
            args,
            "--input-mp4-reencode must not be empty",
        ));
    }
    if options.video_capture.width_explicit
        || options.video_capture.height_explicit
        || options.video_capture.fps_explicit
    {
        return Err(noargs::Error::other(
            args,
            "--input-mp4-reencode cannot be used with --width / --height / --fps (they are detected from the MP4)",
        ));
    }
    // 無視するオプションは黙って捨てずに警告する
    if options.video_capture.device_id.is_some() {
        tracing::warn!("--device-id is ignored when --input-mp4-reencode is set");
    }
    if options.track.fake_capture_device {
        tracing::warn!("--fake-capture-device is ignored when --input-mp4-reencode is set");
    }
    if options.audio.audio_device_id.is_some() {
        tracing::warn!(
            "--audio-device-id is ignored when --input-mp4-reencode is set (audio is decoded from the MP4)"
        );
    }
    Ok(())
}

/// `--input-cmaf` の検証と、無視されるオプションの警告を行う
fn validate_input_cmaf(
    args: &noargs::RawArgs,
    options: &CliOptions,
    state: &DerivedState,
) -> noargs::Result<()> {
    let Some(path) = options.input.input_cmaf.as_deref() else {
        return Ok(());
    };
    if path.is_empty() {
        return Err(noargs::Error::other(args, "--input-cmaf must not be empty"));
    }
    if options.input.input_mp4.is_some() || options.input.input_mp4_reencode.is_some() {
        return Err(noargs::Error::other(
            args,
            "--input-cmaf and --input-mp4 / --input-mp4-reencode cannot be used together",
        ));
    }
    if !state.video_enabled {
        return Err(noargs::Error::other(
            args,
            "--input-cmaf cannot be used with --no-video (the CMAF video track is the publishing source)",
        ));
    }
    if options.video.video_codec_explicit {
        return Err(noargs::Error::other(
            args,
            "--input-cmaf cannot be used with --video-codec (the codec is detected from the CMAF Header)",
        ));
    }
    if options.video_capture.width_explicit
        || options.video_capture.height_explicit
        || options.video_capture.fps_explicit
    {
        return Err(noargs::Error::other(
            args,
            "--input-cmaf cannot be used with --width / --height / --fps (they are detected from the CMAF Header)",
        ));
    }
    // LOCMAF は streamMapping を定義しない (draft-einarsson-moq-locmaf-02 §5)
    if options.packaging.stream_mapping_explicit {
        return Err(noargs::Error::other(
            args,
            "--input-cmaf cannot be used with --stream-mapping (LOCMAF does not define streamMapping)",
        ));
    }
    // 無視するオプションは黙って捨てずに警告する
    if options.video_capture.device_id.is_some() {
        tracing::warn!("--device-id is ignored when --input-cmaf is set");
    }
    if options.track.fake_capture_device {
        tracing::warn!("--fake-capture-device is ignored when --input-cmaf is set");
    }
    if options.video_capture.bitrate_explicit {
        tracing::warn!(
            "--bitrate is ignored when --input-cmaf is set (the catalog bitrate is computed from the CMAF)"
        );
    }
    if options.video_capture.gop_duration_explicit {
        tracing::warn!(
            "--gop-duration is ignored when --input-cmaf is set (groups start at the CMAF segments)"
        );
    }
    // 音声関係の警告は --input-cmaf-audio を併用したときには適用しない。音声は
    // その入力から配信し、個別の規則で扱うためである
    if !state.cmaf_audio {
        if options.audio.audio_device_id.is_some() {
            tracing::warn!(
                "--audio-device-id is ignored when --input-cmaf is set (audio is not published)"
            );
        }
        if options.audio.audio_bitrate_explicit {
            tracing::warn!(
                "--audio-bitrate is ignored when --input-cmaf is set (audio is not published)"
            );
        }
        if options.audio.audio_subgroup {
            tracing::warn!(
                "--audio-subgroup is ignored when --input-cmaf is set (audio is not published)"
            );
        }
        if options.audio.datagram_max_size_explicit {
            tracing::warn!(
                "--datagram-max-size is ignored when --input-cmaf is set (audio is not published)"
            );
        }
        if options.audio.audio_redundancy_explicit {
            tracing::warn!(
                "--audio-redundancy is ignored when --input-cmaf is set (audio is not published)"
            );
        }
    }
    Ok(())
}

/// `--input-cmaf-audio` の検証と、無視されるオプションの警告を行う
fn validate_input_cmaf_audio(args: &noargs::RawArgs, options: &CliOptions) -> noargs::Result<()> {
    let Some(path) = options.input.input_cmaf_audio.as_deref() else {
        return Ok(());
    };
    if path.is_empty() {
        return Err(noargs::Error::other(
            args,
            "--input-cmaf-audio must not be empty",
        ));
    }
    if options.input.input_mp4.is_some() || options.input.input_mp4_reencode.is_some() {
        return Err(noargs::Error::other(
            args,
            "--input-cmaf-audio and --input-mp4 / --input-mp4-reencode cannot be used together",
        ));
    }
    if options.publish_flags.no_audio {
        return Err(noargs::Error::other(
            args,
            "--input-cmaf-audio cannot be used with --no-audio (the CMAF audio track is the publishing source)",
        ));
    }
    // codec は CMAF Header の sample entry から決まる
    if options.audio.audio_codec_explicit {
        return Err(noargs::Error::other(
            args,
            "--input-cmaf-audio cannot be used with --audio-codec (the codec is detected from the CMAF Header)",
        ));
    }
    // LOCMAF は streamMapping を定義しない (draft-einarsson-moq-locmaf-02 §5)
    if options.packaging.stream_mapping_explicit {
        return Err(noargs::Error::other(
            args,
            "--input-cmaf-audio cannot be used with --stream-mapping (LOCMAF does not define streamMapping)",
        ));
    }
    // 音声は常に subgroup 配送であり、--audio-subgroup は受理するが何もしない
    if options.audio.audio_bitrate_explicit {
        tracing::warn!(
            "--audio-bitrate is ignored when --input-cmaf-audio is set (the catalog bitrate is computed from the CMAF)"
        );
    }
    if options.audio.audio_device_id.is_some() {
        tracing::warn!(
            "--audio-device-id is ignored when --input-cmaf-audio is set (audio is read from the CMAF file)"
        );
    }
    if options.audio.audio_redundancy_explicit {
        tracing::warn!(
            "--audio-redundancy is ignored when --input-cmaf-audio is set (LOCMAF audio is always sent as subgroup streams)"
        );
    }
    if options.audio.datagram_max_size_explicit {
        tracing::warn!(
            "--datagram-max-size is ignored when --input-cmaf-audio is set (LOCMAF audio is always sent as subgroup streams)"
        );
    }
    // --input-cmaf を併用したときは、その警告と重ならないようここでは出さない
    if options.input.input_cmaf.is_none() {
        if options.video_capture.device_id.is_some() {
            tracing::warn!("--device-id is ignored when --input-cmaf-audio is set");
        }
        if options.track.fake_capture_device {
            tracing::warn!("--fake-capture-device is ignored when --input-cmaf-audio is set");
        }
    }
    // 音声だけを配信するときは映像キャプチャも映像エンコーダも開かないため、
    // 映像エンコーダ向けのオプションは無視される
    if options.input.input_cmaf.is_none() {
        if options.video.video_codec_explicit {
            tracing::warn!(
                "--video-codec is ignored when only --input-cmaf-audio is set (video is not published)"
            );
        }
        if options.video_capture.width_explicit
            || options.video_capture.height_explicit
            || options.video_capture.fps_explicit
        {
            tracing::warn!(
                "--width / --height / --fps are ignored when only --input-cmaf-audio is set (video is not published)"
            );
        }
        if options.video_capture.bitrate_explicit {
            tracing::warn!(
                "--bitrate is ignored when only --input-cmaf-audio is set (video is not published)"
            );
        }
        if options.video_capture.gop_duration_explicit {
            tracing::warn!(
                "--gop-duration is ignored when only --input-cmaf-audio is set (video is not published)"
            );
        }
    }
    Ok(())
}

/// 映像と音声の少なくとも一方が有効であることを検証する
fn validate_at_least_one_track(args: &noargs::RawArgs, state: &DerivedState) -> noargs::Result<()> {
    if !state.video_enabled && !state.audio_enabled {
        return Err(noargs::Error::other(
            args,
            "at least one of audio or video must be enabled (do not pass both --no-video and --no-audio)",
        ));
    }
    Ok(())
}

/// 解析結果から [`Config`] を組み立てる
fn build_config(
    connection: tokio_moq::cli::ConnectionOptions,
    options: CliOptions,
    state: DerivedState,
) -> Config {
    Config {
        url: connection.url,
        transport: connection.transport,
        cert: connection.cert,
        insecure: connection.insecure,
        multipath: connection.multipath,
        device_id: options.video_capture.device_id,
        width: options.video_capture.width,
        height: options.video_capture.height,
        fps: options.video_capture.fps,
        bitrate: options.video_capture.bitrate,
        gop_duration_ms: options.video_capture.gop_duration_ms,
        namespace: options.track.namespace,
        announce_namespace: !options.publish_flags.no_announce_namespace,
        track_name: options.track.track_name,
        fake_capture_device: options.track.fake_capture_device,
        video_codec: options.video.video_codec,
        video_enabled: state.video_enabled,
        audio_enabled: state.audio_enabled,
        audio_device_id: options.audio.audio_device_id,
        audio_codec: options.audio.audio_codec,
        audio_bitrate: options.audio.audio_bitrate,
        audio_datagram: state.audio_datagram,
        audio_redundancy: options.audio.audio_redundancy,
        datagram_max_size: options.audio.datagram_max_size,
        target_latency_ms: options.catalog.target_latency_ms,
        cache_duration_ms: options.catalog.cache_duration_ms,
        input_mp4: options.input.input_mp4,
        input_mp4_reencode: options.input.input_mp4_reencode,
        input_cmaf: options.input.input_cmaf,
        input_cmaf_audio: options.input.input_cmaf_audio,
        drm_system: options.drm.drm_system,
        drm_la_url: options.drm.drm_la_url,
        drm_cert_url: options.drm_cert_url,
        clear_key: options.drm.clear_key,
        emsg_scheme_uri: options.emsg.emsg_scheme_uri,
        emsg_value: options.emsg.emsg_value,
        emsg_data: options.emsg.emsg_data,
        sap_timeline: options.publish_flags.sap_timeline,
        stream_mapping: options.packaging.stream_mapping,
        packaging: options.packaging.packaging,
    }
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

    let connection = tokio_moq::cli::parse_connection_options(&mut args)?;
    let options = parse_cli_options(&mut args, &connection.url)?;
    let state = derive_state(&options);
    validate_options(&args, &options, &state)?;

    if let Some(help) = args.finish()? {
        print!("{help}");
        return Ok(None);
    }

    Ok(Some(build_config(connection, options, state)))
}

#[cfg(test)]
mod tests;
