//! デコーダの Enum 抽象化
//!
//! codec ごとの実装を `VideoDecoder` / `AudioDecoder` の variant に持ち、`match` で分岐する。
//! AV1 / H.264 / H.265 / Opus の実装は共有 crate (`moq-codec`) にあり、subscriber 固有の
//! VP8 / VP9 / AAC は codec 別サブモジュールに持つ。

use moq_codec::av1::Av1Decoder;
#[cfg(target_os = "macos")]
use moq_codec::h264::H264Decoder;
#[cfg(target_os = "macos")]
use moq_codec::h265::H265Decoder;
use moq_codec::opus::OpusDecoder;

use bytes::Bytes;

use crate::error::{Error, Result};

#[cfg(target_os = "macos")]
pub(crate) mod aac;
pub(crate) mod vpx;

use shiguredo_moqt::loc::TimestampKind;
use shiguredo_moqt::message::common::Location;

/// デコード済みビデオフレーム (I420)
///
/// 各プレーンは stride を詰めたバッファを保持する。
pub struct DecodedVideoFrame {
    /// Y プレーン (width x height バイト)
    pub y: Vec<u8>,
    /// U プレーン (width / 2 x height / 2 バイト)
    pub u: Vec<u8>,
    /// V プレーン (width / 2 x height / 2 バイト)
    pub v: Vec<u8>,
    /// 映像の幅 (ピクセル)
    pub width: i32,
    /// 映像の高さ (ピクセル)
    pub height: i32,
    /// LOC の Timestamp から求めた時刻 (マイクロ秒)。無いときは None
    ///
    /// LOC の TIMESCALE が無ければ Unix epoch からのマイクロ秒、あれば publisher の
    /// メディア時刻をマイクロ秒に換算した値である。
    /// None のときは、表示時刻を時間軸から決められないため到着順に表示する。
    pub timestamp_us: Option<i64>,
    /// TIMESTAMP の種類 ([`TimestampKind`])
    ///
    /// 表示時刻を時間軸から決められるのは [`TimestampKind::WallClock`] のときだけである。
    /// 復号器はこの値を知らないため、受信側が Properties から求めて載せる。
    pub timestamp_kind: TimestampKind,
    /// 復号の出力が揃った時刻 (受信側の壁時計、Unix epoch マイクロ秒)
    ///
    /// 受信側の時間軸へ観測する時刻であり、表示待ちキューで待った時間は含めない。
    pub decoded_us: i64,
}

/// デコード済み音声フレーム (S16 interleaved PCM)
pub struct DecodedAudioFrame {
    /// S16 のインターリーブ PCM
    pub pcm: Vec<i16>,
    /// サンプルレート (Hz)
    pub sample_rate: u32,
    /// チャンネル数
    pub channels: u8,
    /// 音声 Object の位置。分からなければ `None`
    ///
    /// 配送順の逆転と TIMESTAMP の段差を区別できるよう、受信側が復号前の位置を載せる。
    pub location: Option<Location>,
    /// Presentation timestamp (マイクロ秒)
    pub pts_us: i64,
    /// 復号へ渡す直前の到着時刻 (受信側の壁時計、Unix epoch マイクロ秒)
    ///
    /// 受信の入口で測った到着時刻をそのまま載せる。復号は入力と 1 対 1 で対応するため
    /// (Opus は同期、AAC は専用スレッドの完了待ち)、復号の出力の観測と対応する。
    /// 時間軸への観測には復号の完了時刻 ([`Self::decoded_us`]) を使う。
    pub arrival_us: i64,
    /// 復号の出力が揃った時刻 (受信側の壁時計、Unix epoch マイクロ秒)
    ///
    /// 受信側のプレイヤーが時間軸を観測するときの基準にする。プレイヤースレッドが
    /// キューから取り出した時刻で観測すると、復号と無関係なスレッドの揺れが遅延学習へ
    /// 入るため、復号の出力が揃った時点の時刻を復号側で測って載せる。
    pub decoded_us: i64,
    /// TIMESTAMP の種類 ([`TimestampKind`])
    ///
    /// 時間軸へ観測して表示時刻を決められるのは [`TimestampKind::WallClock`] のときだけである。
    /// 復号器はこの値を知らないため、受信側が Properties から求めて載せる。
    pub timestamp_kind: TimestampKind,
}

/// 共有 crate のフレームを subscriber のフレームへ変換する
///
/// 共有 crate のフレームは I420 プレーンだけを持つ。表示時刻と復号の完了時刻は配送時に
/// 載せるため、ここでは初期値にする。
fn into_decoded_video_frame(frame: moq_codec::DecodedVideoFrame) -> DecodedVideoFrame {
    DecodedVideoFrame {
        y: frame.y,
        u: frame.u,
        v: frame.v,
        width: frame.width,
        height: frame.height,
        timestamp_us: None,
        timestamp_kind: TimestampKind::None,
        decoded_us: 0,
    }
}

/// 共有 crate のフレーム列を subscriber のフレーム列へ変換する
fn into_decoded_video_frames(frames: Vec<moq_codec::DecodedVideoFrame>) -> Vec<DecodedVideoFrame> {
    frames.into_iter().map(into_decoded_video_frame).collect()
}

/// サンプル subscriber が扱うビデオデコーダ
///
/// codec ごとの実装を variant に持つ Enum とし、呼び出し側は本型のメソッド経由で
/// 利用する。macOS 限定の codec は variant 単位で `cfg` を付ける。
pub(crate) enum VideoDecoder {
    /// AV1 デコーダ (dav1d)
    Av1(Av1Decoder),
    /// H.264 デコーダ (Apple Video Toolbox、macOS 限定)
    #[cfg(target_os = "macos")]
    H264(H264Decoder),
    /// H.265 デコーダ (Apple Video Toolbox、macOS 限定)
    #[cfg(target_os = "macos")]
    H265(H265Decoder),
    /// VP8 デコーダ (libvpx)
    Vp8(vpx::VpxDecoder),
    /// VP9 デコーダ (libvpx)
    Vp9(vpx::VpxDecoder),
}

impl VideoDecoder {
    /// 1 オブジェクト分のエンコード済みペイロードをデコードする
    ///
    /// - `payload`: 1 オブジェクト分の圧縮ビットストリーム
    /// - `video_config`: PROP_VIDEO_CONFIG 由来の codec 固有設定 (avcC / hvcC / Sequence Header 等)
    ///   - H.264 / H.265 ではキーフレーム到達時に与えられる想定
    ///   - AV1 では payload 内に Sequence Header OBU が含まれるため無視される
    ///   - VP8 / VP9 では codec 固有の設定データが無いため無視される
    pub fn decode(
        &mut self,
        payload: &[u8],
        video_config: Option<&[u8]>,
    ) -> Result<Vec<DecodedVideoFrame>> {
        match self {
            VideoDecoder::Av1(d) => Ok(into_decoded_video_frames(d.decode(payload, video_config)?)),
            #[cfg(target_os = "macos")]
            VideoDecoder::H264(d) => match d.decode(payload, video_config) {
                Ok(frames) => Ok(into_decoded_video_frames(frames)),
                Err(moq_codec::error::Error::NotInitialized { .. }) => {
                    // avcC 未到達: キーフレーム前の受信なので破棄して次を待つ
                    tracing::warn!("H.264 decoder not initialized yet (waiting for avcC)");
                    Ok(Vec::new())
                }
                Err(e) => Err(e.into()),
            },
            #[cfg(target_os = "macos")]
            VideoDecoder::H265(d) => match d.decode(payload, video_config) {
                Ok(frames) => Ok(into_decoded_video_frames(frames)),
                Err(moq_codec::error::Error::NotInitialized { .. }) => {
                    // hvcC 未到達: キーフレーム前の受信なので破棄して次を待つ
                    tracing::warn!("H.265 decoder not initialized yet (waiting for hvcC)");
                    Ok(Vec::new())
                }
                Err(e) => Err(e.into()),
            },
            VideoDecoder::Vp8(d) => d.decode(payload, video_config),
            VideoDecoder::Vp9(d) => d.decode(payload, video_config),
        }
    }
}

/// catalog の RFC 6381 codec 文字列からビデオデコーダを生成する
pub(crate) fn build_video_decoder(codec: &str) -> Result<VideoDecoder> {
    if codec.starts_with("av01") {
        Ok(VideoDecoder::Av1(Av1Decoder::new()?))
    } else if codec.starts_with("avc1") {
        #[cfg(target_os = "macos")]
        {
            Ok(VideoDecoder::H264(H264Decoder::new()?))
        }
        #[cfg(not(target_os = "macos"))]
        {
            Err(Error::Other(format!(
                "H.264 decoder is only supported on macOS (catalog codec: {codec})"
            )))
        }
    } else if codec.starts_with("hvc1") || codec.starts_with("hev1") {
        #[cfg(target_os = "macos")]
        {
            Ok(VideoDecoder::H265(H265Decoder::new()?))
        }
        #[cfg(not(target_os = "macos"))]
        {
            Err(Error::Other(format!(
                "H.265 decoder is only supported on macOS (catalog codec: {codec})"
            )))
        }
    } else if codec == "vp8" || codec == "vp08" || codec.starts_with("vp08.") {
        // VP8 は登録名 (`vp8`、パラメーター無し) と、ISO BMFF の sample entry から
        // 導いた `vp08.*` の両方で表される (RFC 6381 §3.3)
        Ok(VideoDecoder::Vp8(vpx::VpxDecoder::new(vpx::VpxCodec::Vp8)?))
    } else if codec == "vp09" || codec.starts_with("vp09.") {
        // VP9 は `vp09.<profile>.<level>.<bit depth>` を取る
        Ok(VideoDecoder::Vp9(vpx::VpxDecoder::new(vpx::VpxCodec::Vp9)?))
    } else {
        Err(Error::Other(format!("unsupported video codec: {codec}")))
    }
}

/// サンプル subscriber が扱う音声デコーダ
///
/// codec ごとの実装を variant に持つ Enum とし、呼び出し側は本型のメソッド経由で
/// 利用する。macOS 限定の codec は variant 単位で `cfg` を付ける。
pub(crate) enum AudioDecoder {
    /// Opus デコーダ
    Opus(OpusDecoder),
    /// AAC-LC デコーダ (Apple Audio Toolbox、macOS 限定)
    #[cfg(target_os = "macos")]
    Aac(aac::AacDecoder),
}

impl AudioDecoder {
    /// catalog の RFC 6381 codec 文字列から音声デコーダを生成する
    ///
    /// `sample_rate` と `channels` は catalog の audio track が宣言した入力の値である。
    /// AAC は Apple Audio Toolbox を使うため macOS でのみ生成できる。
    pub(crate) fn build(codec: &str, sample_rate: u32, channels: u8) -> Result<Self> {
        if is_aac_codec(codec) {
            #[cfg(target_os = "macos")]
            {
                Ok(AudioDecoder::Aac(aac::AacDecoder::new(
                    sample_rate,
                    channels,
                )?))
            }
            #[cfg(not(target_os = "macos"))]
            {
                Err(Error::Other(format!(
                    "AAC decoder is only supported on macOS (catalog codec: {codec})"
                )))
            }
        } else if is_opus_codec(codec) {
            Ok(AudioDecoder::Opus(OpusDecoder::new(sample_rate, channels)?))
        } else {
            Err(Error::Other(format!("unsupported audio codec: {codec}")))
        }
    }

    /// 1 パケットをデコードして PCM (S16 interleaved) を返す
    ///
    /// AAC は入力を `Bytes` へ写してから専用スレッドへ渡し、完了を待って返す。
    pub(crate) async fn decode(&mut self, data: &[u8]) -> Result<Vec<i16>> {
        match self {
            AudioDecoder::Opus(d) => Ok(d.decode(data)?),
            #[cfg(target_os = "macos")]
            AudioDecoder::Aac(d) => {
                let payload = Bytes::copy_from_slice(data);
                d.decode(&payload).await
            }
        }
    }

    /// `Bytes` を受け取って 1 パケットをデコードして PCM (S16 interleaved) を返す
    ///
    /// AAC は専用スレッドへ `Bytes` を clone して渡す。受信チャンクの範囲を共有した
    /// `Bytes` を渡すと、復号が終わるまで入力チャンク全体の割り当てが残る。
    pub(crate) async fn decode_bytes(&mut self, data: &Bytes) -> Result<Vec<i16>> {
        match self {
            AudioDecoder::Opus(d) => Ok(d.decode(data)?),
            #[cfg(target_os = "macos")]
            AudioDecoder::Aac(d) => d.decode(data).await,
        }
    }

    /// 復号器を作り直す
    ///
    /// 中に溜まった未処理の入力を捨てて live へ戻す。受信側の追いつきで、遅れが固定された
    /// ときに使う ([`crate::pipeline`] を参照)。
    pub(crate) fn reset(&mut self) -> Result<()> {
        match self {
            AudioDecoder::Opus(d) => Ok(d.reset()?),
            #[cfg(target_os = "macos")]
            AudioDecoder::Aac(d) => d.reset(),
        }
    }

    /// デコード後の出力チャンネル数を返す
    ///
    /// AAC は AudioToolbox の出力がステレオ固定であるため常に 2 になる。
    pub(crate) fn channels(&self) -> u8 {
        match self {
            AudioDecoder::Opus(d) => d.channels(),
            #[cfg(target_os = "macos")]
            AudioDecoder::Aac(d) => d.channels(),
        }
    }

    /// デコード後の出力サンプルレート (Hz) を返す
    ///
    /// Opus と AAC のどちらも、出力は catalog が宣言した入力のサンプルレートと同じになる。
    pub(crate) fn sample_rate(&self) -> u32 {
        match self {
            AudioDecoder::Opus(d) => d.sample_rate(),
            #[cfg(target_os = "macos")]
            AudioDecoder::Aac(d) => d.sample_rate(),
        }
    }
}

/// catalog の RFC 6381 codec 文字列が Opus かを判定する
///
/// `src/msf.rs` の `is_audio_codec` は登録名 `opus` の完全一致のみを audio とみなすが、
/// 本 example は従来どおり `opus` 始まりを Opus として扱う。
pub(crate) fn is_opus_codec(codec: &str) -> bool {
    codec.starts_with("opus")
}

/// catalog の RFC 6381 codec 文字列が AAC (MPEG-4 Audio) かを判定する
///
/// WEBCODECS-CODEC-REGISTRY (Registry Draft, 2026-02-12) §3 の登録表記 `mp4a.*` は
/// `mp4a` 単独と `mp4a.` 始まりを表す (`mp4a.40.2` は AAC-LC)。
pub(crate) fn is_aac_codec(codec: &str) -> bool {
    codec == "mp4a" || codec.starts_with("mp4a.")
}

/// catalog の RFC 6381 codec 文字列が本 example でデコードできるビデオ codec かを判定する
///
/// library の [`shiguredo_moqt::msf::is_video_codec`] は登録名全体を判定するが、
/// この example のデコーダは AV1 / H.264 / H.265 / VP8 / VP9 だけを扱う。
pub(crate) fn is_supported_video_codec(codec: &str) -> bool {
    codec.starts_with("av01")
        || codec.starts_with("avc1")
        || codec.starts_with("hvc1")
        || codec.starts_with("hev1")
        // VP8 は登録名 `vp8` と ISO BMFF の `vp08.*`、VP9 は `vp09.<profile>.<level>.<bit depth>`
        || codec == "vp8"
        || codec == "vp08"
        || codec.starts_with("vp08.")
        || codec == "vp09"
        || codec.starts_with("vp09.")
}

/// catalog の RFC 6381 codec 文字列が本 example でデコードできる音声 codec かを判定する
///
/// 購読する audio track の選択に使う。デコードできない codec を選ぶと、録画中でも
/// 再生時にデコーダを生成できずに失敗するため、対応する codec だけを対象にする。
pub(crate) fn is_supported_audio_codec(codec: &str) -> bool {
    is_opus_codec(codec) || is_aac_codec(codec)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// catalog の codec 文字列から対応するデコーダを生成できること
    ///
    /// `src/msf.rs` の `is_video_codec` が video と判定する codec 文字列は、すべて
    /// デコーダを生成できる必要がある (`vp8` は登録名、`vp08` は ISO BMFF の sample entry
    /// 由来の表記、`vp09` は登録名単独と `vp09.` 始まりを受け付ける)。
    #[test]
    fn video_codec_strings_select_a_decoder() {
        assert!(matches!(
            build_video_decoder("av01.0.08M.08").expect("AV1 のデコーダを生成できること"),
            VideoDecoder::Av1(_)
        ));
        for codec in ["vp8", "vp08", "vp08.00.00.08"] {
            assert!(
                matches!(
                    build_video_decoder(codec).expect("VP8 のデコーダを生成できること"),
                    VideoDecoder::Vp8(_)
                ),
                "VP8 の codec 文字列で VP8 デコーダが選ばれること: {codec}"
            );
        }
        for codec in ["vp09", "vp09.00.40.08", "vp09.0.10.08"] {
            assert!(
                matches!(
                    build_video_decoder(codec).expect("VP9 のデコーダを生成できること"),
                    VideoDecoder::Vp9(_)
                ),
                "VP9 の codec 文字列で VP9 デコーダが選ばれること: {codec}"
            );
        }
    }

    /// 登録外の codec 文字列はエラーになること
    #[test]
    fn unknown_video_codec_string_is_rejected() {
        for codec in ["vp8x", "vp09x", "mp4v.20.9", "unknown"] {
            let result = build_video_decoder(codec);
            assert!(
                result.is_err(),
                "登録外の codec 文字列はエラーになること: {codec}"
            );
            assert!(
                result
                    .err()
                    .is_some_and(|e| e.to_string().contains("unsupported video codec")),
                "未対応であることが分かるエラーになること: {codec}"
            );
        }
    }

    /// catalog の codec 文字列から対応する音声デコーダを生成できること
    ///
    /// Opus は全プラットフォーム、AAC (`mp4a.*`) は Apple Audio Toolbox を使うため
    /// macOS のみで生成できる。
    #[test]
    fn audio_codec_strings_select_a_decoder() {
        assert!(matches!(
            AudioDecoder::build("opus", 48_000, 2).expect("Opus のデコーダを生成できること"),
            AudioDecoder::Opus(_)
        ));
        assert!(
            is_supported_audio_codec("opus") && is_supported_audio_codec("mp4a.40.2"),
            "opus と mp4a.* は購読対象の音声 codec であること"
        );
        #[cfg(target_os = "macos")]
        for codec in ["mp4a", "mp4a.40.2"] {
            assert!(
                matches!(
                    AudioDecoder::build(codec, 48_000, 2).expect("AAC のデコーダを生成できること"),
                    AudioDecoder::Aac(_)
                ),
                "AAC の codec 文字列で AAC デコーダが選ばれること: {codec}"
            );
        }
    }

    /// 登録外の音声 codec 文字列はエラーになること
    #[test]
    fn unknown_audio_codec_string_is_rejected() {
        let result = AudioDecoder::build("unknown", 48_000, 2);
        assert!(result.is_err(), "登録外の codec 文字列はエラーになること");
        assert!(
            result
                .err()
                .is_some_and(|e| e.to_string().contains("unsupported audio codec")),
            "未対応であることが分かるエラーになること"
        );
        assert!(
            !is_supported_audio_codec("unknown"),
            "未対応の codec は購読対象にならないこと"
        );
    }

    /// macOS 以外では AAC のデコーダを生成できないこと
    #[cfg(not(target_os = "macos"))]
    #[test]
    fn aac_audio_codec_is_rejected_on_non_macos() {
        let result = AudioDecoder::build("mp4a.40.2", 48_000, 2);
        assert!(
            result
                .err()
                .is_some_and(|e| e.to_string().contains("only supported on macOS")),
            "macOS 限定であることが分かるエラーになること"
        );
    }
}
