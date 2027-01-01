//! subscriber の CLI 引数定義とパース
//!
//! noargs でオプションを定義し、[`Config`] にまとめる。

use moq_cenc::key::ClearKey;
use shiguredo_moqt::message::common::TrackNamespace;
use shiguredo_moqt::moqt_uri::ServerUrl;
use tokio_moq::Transport;
use tokio_moq::multipath::MultipathOptions;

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
    /// Track Namespace (draft-ietf-moq-transport-23 §8.8 表現をパースしたもの)
    pub namespace: TrackNamespace,
    /// 映像トラックを受信するかどうか
    pub video_enabled: bool,
    /// 音声トラックを受信するかどうか
    pub audio_enabled: bool,
    /// 音声の出力先
    pub audio_output_device: AudioOutputDevice,
    /// 音声の待ち時間の下限 (ミリ秒。0〜100)
    ///
    /// 到着の揺らぎと実出力の先行量から決まる自動予算の下限である。moqt-js の
    /// `audio.minDelayMs` に対応する。
    pub audio_min_delay_ms: i64,
    /// 受信した映像 / 音声を保存する MP4 ファイルのパス
    pub mp4: Option<String>,
    /// CENC で保護された LOCMAF / cmaf の track を復号する ClearKey の一覧
    ///
    /// `--clear-key KID:KEY` を繰り返し指定した分だけ並ぶ。`KID` は保護された track の
    /// `tenc.default_KID` と照合する。鍵は argv に残るため、開発と試験の用途に限る。
    pub clear_keys: Vec<ClearKey>,
    /// 再生を行わないかどうか
    pub no_play: bool,
    /// SUBSCRIBE_TRACKS を送るかどうか
    ///
    /// 有効にすると、catalog を SUBSCRIBE で取得したあと、選択した映像 / 音声の
    /// SUBSCRIBE を送らずに namespace prefix の SUBSCRIBE_TRACKS を送る。選択した
    /// Full Track Name の PUBLISH を PUBLISH_OK で受理し、その Object を再生・録画へ
    /// 流す。SAP Type timeline は従来どおり SUBSCRIBE で取得する。
    pub subscribe_tracks: bool,
    /// SUBSCRIBE に載せる RENDEZVOUS_TIMEOUT (ミリ秒)
    ///
    /// publisher がまだ居ない Track への購読を relay が保持する時間である
    /// (draft-ietf-moq-transport-23 §9.19.6 (RENDEZVOUS TIMEOUT Parameter))。0 は
    /// 「待たない」であり、relay は publisher が居なければ即座に DOES_NOT_EXIST を返す。
    /// この example は既定で 10 秒待ち、publisher の起動が購読より遅れても購読を失わない。
    pub rendezvous_timeout_ms: u64,
}

/// SUBSCRIBE に載せる RENDEZVOUS_TIMEOUT の上限 (ミリ秒)
///
/// 制御メッセージの応答待ち (30 秒) と競合しないよう、上限を 25 秒にする。
const MAX_RENDEZVOUS_TIMEOUT_MS: u64 = 25_000;

/// 音声の出力先
///
/// 音声トラックの受信とデコードは指定にかかわらず行い、出力だけを切り替える。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioOutputDevice {
    /// SDL のデフォルト出力デバイスへ出力する
    Default,
    /// 出力しない (スピーカーへ音を出さずに受信とデコードだけを続ける)
    None,
}

impl AudioOutputDevice {
    /// CLI の値から音声の出力先を解決する
    ///
    /// 現在のプレイヤー (raw_player) はデフォルト出力デバイスしか開けないため、
    /// デバイス名の指定は受け付けず `default` と `none` だけを受理する。
    fn parse(value: &str) -> Result<Self, String> {
        match value {
            "default" => Ok(Self::Default),
            "none" => Ok(Self::None),
            other => Err(format!(
                "unsupported audio output device: {other} (supported values: default, none)"
            )),
        }
    }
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

/// [`noargs::RawArgs`] を解釈して [`Config`] を返す
fn parse_from(mut args: noargs::RawArgs) -> noargs::Result<Option<Config>> {
    args.metadata_mut().app_name = env!("CARGO_PKG_NAME");
    args.metadata_mut().app_description = "MOQT subscriber client";

    if noargs::VERSION_FLAG.take(&mut args).is_present() {
        println!("{} {}", env!("CARGO_PKG_NAME"), env!("CARGO_PKG_VERSION"));
        return Ok(None);
    }
    noargs::HELP_FLAG.take_help(&mut args);

    let tokio_moq::cli::ConnectionOptions {
        url,
        transport,
        cert,
        insecure,
        multipath,
    } = tokio_moq::cli::parse_connection_options(&mut args)?;

    let namespace: TrackNamespace = tokio_moq::cli::parse_namespace(&mut args, &url)?;

    let no_video: bool = noargs::flag("no-video")
        .doc("Disable video track subscription")
        .take(&mut args)
        .is_present();

    let no_audio: bool = noargs::flag("no-audio")
        .doc("Disable audio track subscription")
        .take(&mut args)
        .is_present();

    let audio_output_device: AudioOutputDevice = noargs::opt("audio-output-device")
        .ty("DEVICE")
        .doc("Audio output device (\"none\" decodes audio without playing it; supported values: default, none)")
        .default("default")
        .take(&mut args)
        .then(|o| AudioOutputDevice::parse(o.value()))?;

    // 音声の待ち時間の下限。0〜100 ms の範囲だけを受け付ける
    let audio_min_delay_ms: i64 = noargs::opt("audio-min-delay-ms")
        .ty("MS")
        .doc("Minimum audio playout delay in milliseconds (0-100, default 50)")
        .default("50")
        .take(&mut args)
        .then(|o| {
            let value: i64 = o
                .value()
                .parse()
                .map_err(|_| format!("--audio-min-delay-ms must be an integer: {}", o.value()))?;
            if !(0..=100).contains(&value) {
                return Err("--audio-min-delay-ms must be between 0 and 100".to_string());
            }
            Ok(value)
        })?;

    // CENC で保護された LOCMAF / cmaf の track を復号する鍵。繰り返し指定できる。
    //
    // noargs の `take` は 1 回につき 1 つだけ取り出すため、見つからなくなるまで繰り返す。
    // `--help` では例を与えていないため `Opt::None` のまま終わり、Usage に必須として
    // 表示されない。検証には `then` を使わない。`then` が返す `InvalidOpt` はオプションの
    // 生値をメッセージへ載せるため、鍵が標準エラーへ反射する。`Error::other` で固定の
    // メッセージを返し、鍵の値をエラーへ出さない。
    let mut clear_keys: Vec<ClearKey> = Vec::new();
    loop {
        let opt = noargs::opt("clear-key")
            .ty("KID:KEY")
            .doc(
                "ClearKey for decrypting protected LOCMAF and cmaf tracks (KID:KEY; repeatable; KID is 32 hexadecimal digits or a hyphenated UUID, KEY is 32 hexadecimal digits; the KID is matched against tenc.defaultKID; cbcs tracks are not decrypted; the key remains in argv and the shell history, so this option is for development and testing only)",
            )
            .take(&mut args);
        if !opt.is_present() {
            break;
        }
        let value = opt.value().to_string();
        let key = ClearKey::parse(&value)
            .map_err(|e| noargs::Error::other(&args, format!("--clear-key: {e}")))?;
        // 同じ KID の鍵は 1 つだけ受け付ける。後から指定した鍵で黙って上書きしない
        if clear_keys
            .iter()
            .any(|existing| existing.kid() == key.kid())
        {
            return Err(noargs::Error::other(
                &args,
                "--clear-key: the same KID is specified more than once",
            ));
        }
        clear_keys.push(key);
    }

    let mp4: Option<String> = noargs::opt("mp4")
        .ty("PATH")
        .doc("Save received video and audio to an MP4 file (overwritten if it exists)")
        .take(&mut args)
        .present_and_then(|o| Ok::<_, std::convert::Infallible>(o.value().to_string()))?;
    if mp4.as_deref() == Some("") {
        return Err(noargs::Error::other(&args, "--mp4 must not be empty"));
    }

    let no_play: bool = noargs::flag("no-play")
        .doc("Disable playback (do not initialize SDL and do not decode media)")
        .take(&mut args)
        .is_present();

    // SUBSCRIBE_TRACKS は catalog から選択した video / audio を PUBLISH で受ける
    // モードである。既定では送らず、指定したときだけ送る。SAP Type timeline と catalog は
    // 従来どおり SUBSCRIBE で取得する。
    let subscribe_tracks: bool = noargs::flag("subscribe-tracks")
        .doc("Send SUBSCRIBE_TRACKS for the namespace prefix and play selected video/audio tracks received via PUBLISH (catalog is still subscribed; SAP timeline stays on SUBSCRIBE; fall back to SUBSCRIBE when a track cannot be received via PUBLISH)")
        .take(&mut args)
        .is_present();

    // publisher がまだ居ない場合に relay へ購読を保持してもらう時間。0 は待たない。
    // 制御メッセージの応答待ち (30 秒) より短い上限にし、制御タイムアウトと競合させない
    let rendezvous_timeout_ms: u64 = noargs::opt("rendezvous-timeout-ms")
        .ty("MS")
        .doc("Rendezvous timeout in milliseconds for SUBSCRIBE (0-25000, default 10000): how long the relay holds a subscription while no publisher is available (draft-ietf-moq-transport-23 Section 9.19.6)")
        .default("10000")
        .take(&mut args)
        .then(|o| {
            let value: u64 = o.value().parse().map_err(|_| {
                format!(
                    "--rendezvous-timeout-ms must be an integer: {}",
                    o.value()
                )
            })?;
            if value > MAX_RENDEZVOUS_TIMEOUT_MS {
                return Err(format!(
                    "--rendezvous-timeout-ms must be between 0 and {MAX_RENDEZVOUS_TIMEOUT_MS}"
                ));
            }
            Ok(value)
        })?;

    let video_enabled = !no_video;
    let audio_enabled = !no_audio;
    if !args.metadata().help_mode && !video_enabled && !audio_enabled {
        return Err(noargs::Error::other(
            &args,
            "at least one of audio or video must be enabled (do not pass both --no-video and --no-audio)",
        ));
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
        namespace,
        video_enabled,
        audio_enabled,
        audio_output_device,
        audio_min_delay_ms,
        mp4,
        clear_keys,
        no_play,
        subscribe_tracks,
        rendezvous_timeout_ms,
    }))
}

#[cfg(test)]
mod tests;
