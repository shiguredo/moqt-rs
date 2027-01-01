//! 起動時の入力・エンコーダ・接続・ループ状態の構築

use super::*;

/// 映像キャプチャの寿命管理
///
/// フィールドは読み出さないが、この値が drop されるまでキャプチャを保持する。
#[expect(dead_code, reason = "キャプチャを drop まで保持するため")]
pub(super) enum VideoCaptureGuard {
    Real(shiguredo_video_device::VideoCapture),
    Fake(fake_capture::FakeCapture),
}

/// セットアップ済みの入力ソース
pub(super) struct PreparedInputs {
    /// MP4 パススルー配信のリーダー (`--input-mp4` の指定が無い場合は `None`)
    pub(super) mp4_reader: Option<mp4::Mp4VideoReader>,
    /// MP4 再エンコード配信のリーダー (`--input-mp4-reencode` の指定が無い場合は `None`)
    pub(super) reencode_reader: Option<mp4::reencode::Mp4ReencodeReader>,
    /// CMAF 映像入力のリーダー (`--input-cmaf` の指定が無い場合は `None`)
    pub(super) cmaf_reader: Option<CmafVideoReader>,
    /// CMAF 音声入力のリーダー (`--input-cmaf-audio` の指定が無い場合は `None`)
    pub(super) cmaf_audio_reader: Option<CmafAudioReader>,
}

/// 入力ソース (MP4 / 再エンコード / CMAF / CMAF 音声) を開いて検証する
///
/// 読み込みと検証はここで完了させ、後段はリーダーからサンプルを取り出すだけにする。
pub(super) fn prepare_inputs(config: &mut Config) -> Result<PreparedInputs> {
    let mp4_reader: Option<mp4::Mp4VideoReader> = match config.input_mp4.as_deref() {
        // cmaf では sample entry を 1 つだけ載せられるため、2 種類以上ある MP4 は開いた
        // 時点で拒否する
        Some(path) if is_deferred_packaging(config.packaging) => {
            Some(mp4::Mp4VideoReader::open_for_cmaf(path)?)
        }
        Some(path) => Some(mp4::Mp4VideoReader::open(path)?),
        None => None,
    };
    // CMAF 入力も接続前にファイルを読み込んで走査する。DRM のオプションは保護された
    // 映像 / 音声 track の Content Protection entry に使い、GOAWAY 移行後のカタログ再構築
    // でも同じ値を使えるよう CatalogContext へ渡す。
    // --drm-cert-url は FairPlay の entry を作る。FairPlay の signaling は映像 track にだけ
    // 載せるため、音声の走査には渡さない (音声の certURL は扱わない)
    let video_drm = DrmOptions {
        system: config.drm_system,
        la_url: config.drm_la_url.as_deref(),
        cert_url: config.drm_cert_url.as_deref(),
    };
    let audio_drm = DrmOptions {
        cert_url: None,
        ..video_drm
    };
    let cmaf_reader: Option<CmafVideoReader> = match config.input_cmaf.as_deref() {
        Some(path) => Some(CmafVideoReader::open(path, video_drm)?),
        None => None,
    };
    // CMAF 音声入力も接続前にファイルを読み込んで走査する
    let cmaf_audio_reader: Option<CmafAudioReader> = match config.input_cmaf_audio.as_deref() {
        Some(path) => Some(CmafAudioReader::open(path, audio_drm)?),
        None => None,
    };
    // MP4 再エンコードも接続前にファイルを読み込んで検証する
    let reencode_reader: Option<mp4::reencode::Mp4ReencodeReader> =
        match config.input_mp4_reencode.as_deref() {
            Some(path) => Some(mp4::reencode::Mp4ReencodeReader::open(
                path,
                config.video_enabled,
                config.audio_enabled,
            )?),
            None => None,
        };
    // CMAF 入力は映像トラックだけを配信する。CLI でも同じ値を設定するが、手組みの
    // Config から音声を有効にされても audio_input が無い状態でループが止まらないよう、
    // ここでも無効にする。音声は `--input-cmaf-audio` の入力だけを配信する。
    if config.input_cmaf.is_some() {
        // 音声を有効にされても audio_input が無い状態でループが止まらないよう、手組みの
        // Config でも無効にする。音声は `--input-cmaf-audio` の入力だけを配信する
        if config.input_cmaf_audio.is_none() {
            config.audio_enabled = false;
        }
        // 映像を無効にするとカタログだけ映像 track を広告して Object を配信しない状態に
        // なるため拒否する (CLI の --no-video と同じ扱い)
        if !config.video_enabled {
            return Err(Error::Other(
                "--input-cmaf requires video to be enabled (the CMAF video track is the publishing source)"
                    .to_string(),
            ));
        }
        // LOCMAF は streamMapping を定義しないため、手組みの Config でも group 固定にする
        config.stream_mapping = shiguredo_moqt::msf::StreamMapping::Group;
    }
    if config.input_cmaf_audio.is_some() {
        // CMAF 音声を配信するときは、カタログの音声 track を広告するために音声を有効にする。
        // datagram 配送は使わず、group 単位の subgroup で送る
        config.audio_enabled = true;
        config.audio_datagram = false;
        // LOCMAF は streamMapping を定義しないため、手組みの Config でも group 固定にする
        config.stream_mapping = shiguredo_moqt::msf::StreamMapping::Group;
        // 音声だけを配信するときは映像キャプチャと映像エンコーダを開かない。`--input-cmaf`
        // を併用したときは映像トラックを配信するため有効のままにする
        if config.input_cmaf.is_none() {
            config.video_enabled = false;
        }
    }
    // DRM オプションは保護された track にだけ意味を持つ。映像と音声の両方を開いた後に
    // 1 回だけ警告する (track ごとに警告すると、保護された映像 + 平文の音声という構成で
    // 実際には使われているオプションを「無視した」と誤って伝える)。どちらかの track が
    // 保護されていれば、オプションはその track に使われているため警告しない
    let drm_ignored = cmaf_reader
        .as_ref()
        .is_some_and(|reader| reader.drm_options_were_ignored())
        || cmaf_audio_reader
            .as_ref()
            .is_some_and(|reader| reader.drm_options_were_ignored());
    let any_protected = cmaf_reader
        .as_ref()
        .is_some_and(|reader| !reader.content_protections().is_empty())
        || cmaf_audio_reader
            .as_ref()
            .is_some_and(|reader| !reader.content_protections().is_empty());
    if drm_ignored && !any_protected {
        tracing::warn!(
            "Ignoring the DRM options (--drm-system, --drm-la-url, --drm-cert-url) because the input tracks are not protected"
        );
    } else if config.drm_cert_url.is_some()
        && cmaf_reader
            .as_ref()
            .is_some_and(|reader| reader.drm_options_were_ignored())
    {
        // --drm-cert-url は映像 track にだけ適用する。映像が保護されていない場合は、
        // 音声 track が保護されていても証明書 URL を使う先が無い
        tracing::warn!(
            "Ignoring --drm-cert-url because the video track is not protected; the certificate URL applies only to a protected video track"
        );
    }
    // 映像と音声で DRM システムが異なる入力に `--drm-la-url` を指定した場合は、接続前に
    // ここで検出する (入力だけで決まる不正を relay の接続可否に依存せず報告するため)。
    // カタログの組み立てでも同じ関数を通すが、値は同じなので二重の検査にはならない
    drm::concatenate_content_protections(
        cmaf_reader
            .as_ref()
            .map(|reader| reader.content_protections())
            .unwrap_or_default(),
        cmaf_audio_reader
            .as_ref()
            .map(|reader| reader.content_protections())
            .unwrap_or_default(),
        video_drm,
    )?;

    // 再エンコードで映像を配信しない場合、配信できるトラックが無ければエラーにする
    if config.input_mp4_reencode.is_some()
        && let Some(reader) = reencode_reader.as_ref()
        && reader.audio_info().is_none()
    {
        if !config.video_enabled {
            return Err(Error::Other(
                "MP4 file has no publishable track (video is disabled and no supported audio track)"
                    .to_string(),
            ));
        }
        // Opus 以外の音声トラックは警告済みのため、catalog に audio を載せない
        config.audio_enabled = false;
    }
    // 映像と音声を別ファイルで受け取るときは、2 つの時間原点が揃っていることを前提にする。
    // 先頭 tfdt の差が 1 秒以上ある入力は A/V 同期を保証できないため、1 回だけ警告する
    if let (Some(video), Some(audio)) = (cmaf_reader.as_ref(), cmaf_audio_reader.as_ref()) {
        warn_on_cmaf_audio_video_origin_mismatch(video, audio);
    }
    Ok(PreparedInputs {
        mp4_reader,
        reencode_reader,
        cmaf_reader,
        cmaf_audio_reader,
    })
}

/// 映像と音声の fMP4 の先頭 tfdt の差が 1 秒以上なら警告する
///
/// `--input-cmaf` と `--input-cmaf-audio` は別ファイルであり、同じ時間原点 (先頭 tfdt) と
/// 同じ timescale を持ち、同じ周回長で先頭へ戻ることを前提にする。満たさない入力の A/V
/// 同期は保証しないため、入力の責任で揃えることを促す警告を 1 回出す。
pub(super) fn warn_on_cmaf_audio_video_origin_mismatch(
    video: &CmafVideoReader,
    audio: &CmafAudioReader,
) {
    let video_us = cmaf_media_time_to_micros(video.first_timestamp(), video.timescale());
    let audio_us = cmaf_media_time_to_micros(audio.first_timestamp(), audio.timescale());
    let difference_us = video_us.abs_diff(audio_us);
    if difference_us >= 1_000_000 {
        tracing::warn!(
            "The first tfdt of --input-cmaf and --input-cmaf-audio differ by {}ms; A/V sync is not guaranteed unless both files share the same time origin, timescale, and loop length",
            difference_us / 1_000
        );
    }
}

/// CMAF の track の timescale 単位の時刻をマイクロ秒へ換算する
pub(super) fn cmaf_media_time_to_micros(timestamp: u64, timescale: u32) -> u64 {
    if timescale == 0 {
        return 0;
    }
    u64::try_from(u128::from(timestamp) * 1_000_000 / u128::from(timescale)).unwrap_or(u64::MAX)
}

/// セットアップ済みの映像エンコーダと、カタログ・送信に使う映像情報
pub(super) struct PreparedVideoEncoder {
    /// 映像エンコーダ (MP4 パススルー配信または映像無効時は `None`)
    pub(super) encoder: Option<encoder::VideoEncoder>,
    /// PROP_TIMESCALE に載せるタイムスケール (live capture は `None`)
    pub(super) timescale: Option<u64>,
    /// 再エンコード入力の映像トラックのタイムスケール (再エンコード以外は `None`)
    pub(super) reencode_timescale: Option<u64>,
    /// エンコーダとカタログに使う映像幅
    pub(super) encode_width: u32,
    /// エンコーダとカタログに使う映像高さ
    pub(super) encode_height: u32,
    /// エンコーダとカタログに使うフレームレート
    pub(super) encode_fps: u32,
}

/// 映像エンコーダとカタログ用の映像情報を準備する
///
/// `--input-mp4` の場合はエンコーダを使わず、MP4 の映像トラック情報を catalog に使う。
/// `--input-mp4-reencode` の場合は解像度とフレームレートを MP4 から自動検出する。
/// `--input-cmaf` の場合は CMAF Header から映像トラック情報を取るため、エンコーダを作らない。
pub(super) fn prepare_video_encoder(
    config: &Config,
    inputs: &PreparedInputs,
) -> Result<PreparedVideoEncoder> {
    // CMAF 入力はエンコーダを使わない。解像度は CMAF Header の sample entry から取るが、
    // カタログの組み立ては `prepare_catalog_tracks` がリーダーの情報を直接使うため、
    // ここではエンコーダを作らないことだけを決める
    if let Some(reader) = inputs.cmaf_reader.as_ref() {
        let info = reader.info();
        return Ok(PreparedVideoEncoder {
            encoder: None,
            timescale: None,
            reencode_timescale: None,
            encode_width: info.width,
            encode_height: info.height,
            encode_fps: 0,
        });
    }
    let reencode_video_info = inputs.reencode_reader.as_ref().and_then(|r| r.video_info());
    let (encode_width, encode_height, encode_fps) = match &reencode_video_info {
        Some(info) => (info.width, info.height, info.fps),
        None => (config.width, config.height, config.fps),
    };
    let encoder = if config.video_enabled && inputs.mp4_reader.is_none() {
        // エンコーダへ渡すキーフレーム間隔は、時間ベースの要求が効かない場合の安全弁として
        // `--gop-duration` から逆算する
        let keyframe_interval_frames = keyframe_interval_frames(encode_fps, config.gop_duration_ms);
        let enc = match config.video_codec {
            VideoCodec::Av1 => encoder::VideoEncoder::Av1(Box::new(encoder::av1::Av1Encoder::new(
                encode_width,
                encode_height,
                encode_fps,
                config.bitrate,
                keyframe_interval_frames,
            )?)),
            #[cfg(target_os = "macos")]
            VideoCodec::H264 => encoder::VideoEncoder::H264(encoder::h264::H264Encoder::new(
                encode_width,
                encode_height,
                encode_fps,
                config.bitrate,
                keyframe_interval_frames,
            )?),
            #[cfg(target_os = "macos")]
            VideoCodec::H265 => encoder::VideoEncoder::H265(encoder::h265::H265Encoder::new(
                encode_width,
                encode_height,
                encode_fps,
                config.bitrate,
                keyframe_interval_frames,
            )?),
            #[cfg(not(target_os = "macos"))]
            VideoCodec::H264 => {
                return Err(unsupported_macos_encoder("H.264"));
            }
            #[cfg(not(target_os = "macos"))]
            VideoCodec::H265 => {
                return Err(unsupported_macos_encoder("H.265"));
            }
            VideoCodec::Vp8 => encoder::VideoEncoder::Vp8(encoder::vpx::VpxEncoder::new(
                encoder::vpx::VpxCodec::Vp8,
                encode_width,
                encode_height,
                encode_fps,
                config.bitrate,
                keyframe_interval_frames,
            )?),
            VideoCodec::Vp9 => encoder::VideoEncoder::Vp9(encoder::vpx::VpxEncoder::new(
                encoder::vpx::VpxCodec::Vp9,
                encode_width,
                encode_height,
                encode_fps,
                config.bitrate,
                keyframe_interval_frames,
            )?),
        };
        Some(enc)
    } else {
        None
    };
    // PROP_TIMESCALE を載せる場合の値。MP4 パススルーでは MP4 のタイムスケールを、
    // 再エンコードでは入力映像トラックのタイムスケールを使う。live capture は
    // Unix epoch マイクロ秒 (LOC の既定) を送るため載せない (`None`)。
    let timescale = match (&inputs.mp4_reader, &reencode_video_info) {
        (Some(reader), _) => Some(reader.info().timescale),
        (None, Some(info)) => Some(info.timescale),
        (None, None) => None,
    };
    // 再エンコードの入力映像トラックのタイムスケール。デコード済みフレームの PTS を
    // マイクロ秒へ換算するために使う。
    let reencode_timescale = reencode_video_info.as_ref().map(|info| info.timescale);

    Ok(PreparedVideoEncoder {
        encoder,
        timescale,
        reencode_timescale,
        encode_width,
        encode_height,
        encode_fps,
    })
}

/// セットアップ済みの音声エンコーダと、カタログ・送信に使う音声情報
pub(super) struct PreparedAudioEncoder {
    /// 音声エンコーダ (音声無効時は `None`)
    pub(super) encoder: Option<AudioEncoder>,
    /// 1 フレームあたりのサンプル数
    pub(super) samples_per_frame: Option<usize>,
    /// PROP_TIMESCALE に載せるタイムスケール (live capture は `None`)
    pub(super) timescale: Option<u64>,
    /// codec 固有の configuration bytes
    pub(super) config_bytes: Option<Vec<u8>>,
}

/// 音声エンコーダとカタログ・送信に使う音声情報を準備する
///
/// `--input-cmaf-audio` の入力は LOCMAF の Object としてそのまま送るため、音声エンコーダを
/// 作らない。カタログに載せる値は CMAF Header の sample entry から取る
/// ([`prepare_catalog_tracks`])。
pub(super) fn prepare_audio_encoder(
    config: &Config,
    inputs: &PreparedInputs,
) -> Result<PreparedAudioEncoder> {
    if inputs.cmaf_audio_reader.is_some() {
        return Ok(PreparedAudioEncoder {
            encoder: None,
            samples_per_frame: None,
            timescale: None,
            config_bytes: None,
        });
    }
    let encoder: Option<AudioEncoder> = if config.audio_enabled {
        Some(AudioEncoder::new(
            config.audio_codec,
            AUDIO_SAMPLE_RATE,
            AUDIO_CHANNELS,
            config.audio_bitrate,
        )?)
    } else {
        None
    };
    let samples_per_frame = encoder.as_ref().map(|e| e.samples_per_frame());
    // PROP_TIMESCALE は再エンコードでは入力音声トラックのタイムスケールを使う。
    // live capture は Unix epoch マイクロ秒 (LOC の既定) を送るため載せない (`None`)。
    let timescale = if config.audio_enabled {
        inputs
            .reencode_reader
            .as_ref()
            .and_then(|r| r.audio_info())
            .map(|info| info.timescale)
    } else {
        None
    };
    // codec 固有の configuration bytes (Opus は OpusHead、AAC-LC は AudioSpecificConfig) を
    // 事前に構築する。Audio Config プロパティとして最初の audio object にだけ付与する
    let config_bytes = encoder
        .as_ref()
        .map(|e| e.audio_config(AUDIO_SAMPLE_RATE, AUDIO_CHANNELS))
        .transpose()?;

    Ok(PreparedAudioEncoder {
        encoder,
        samples_per_frame,
        timescale,
        config_bytes,
    })
}

/// 起動済みの入力タスク
pub(super) struct StartedInputTasks {
    /// 映像キャプチャの寿命管理 (読み出さないが drop されるまで保持する)
    pub(super) _video_capture: Option<VideoCaptureGuard>,
    /// 疑似音声キャプチャの寿命管理 (読み出さないが drop されるまで保持する)
    pub(super) _fake_audio_capture: Option<fake_audio_capture::FakeAudioCapture>,
    /// 映像入力の受信側
    pub(super) video_input_rx: mpsc::Receiver<VideoInput>,
    /// 音声入力の受信側
    pub(super) audio_input_rx: mpsc::Receiver<AudioInput>,
    /// MP4 パススルー入力のリーダー
    pub(super) mp4_source: Option<mp4::ReaderGuard>,
    /// MP4 再エンコード入力のリーダー
    pub(super) reencode_source: Option<mp4::ReaderGuard>,
    /// CMAF 映像入力のリーダー
    pub(super) cmaf_source: Option<mp4::ReaderGuard>,
    /// CMAF 音声入力のリーダー
    pub(super) cmaf_audio_source: Option<mp4::ReaderGuard>,
}

/// 映像 / 音声の入力タスクを起動する
///
/// 入力リーダーの停止は Drop で行う。Drop は宣言と逆順に実行されるため、受信側
/// (`video_input_rx` / `audio_input_rx`) を先に閉じてから join できるよう、リーダーの
/// 生存管理を先に宣言する。
///
/// 実マイクのキャプチャは、実行中のセッションを表すガードが
/// [`shiguredo_audio_device::AudioCapture`] を借用する。`AudioCapture` は `audio_capture`
/// に、そのガードは戻り値に分けて返し、`run` が宣言順に保持することで guard の drop が
/// `AudioCapture` の drop より先に起きるようにする。
pub(super) fn start_input_tasks<'a>(
    config: &Config,
    inputs: PreparedInputs,
    audio_capture: &'a mut Option<shiguredo_audio_device::AudioCapture>,
) -> Result<(
    StartedInputTasks,
    Option<shiguredo_audio_device::AudioCaptureSession<'a>>,
)> {
    let PreparedInputs {
        mp4_reader,
        reencode_reader,
        cmaf_reader,
        cmaf_audio_reader,
    } = inputs;
    let mut mp4_source: Option<mp4::ReaderGuard> = None;
    let mut reencode_source: Option<mp4::ReaderGuard> = None;
    let mut cmaf_source: Option<mp4::ReaderGuard> = None;
    let mut cmaf_audio_source: Option<mp4::ReaderGuard> = None;
    let (video_input_tx, video_input_rx) = mpsc::channel::<VideoInput>(4);
    let (audio_input_tx, audio_input_rx) = mpsc::channel::<AudioInput>(8);
    let mut audio_capture_session = None;
    // CMAF 入力は track ごとに別ファイルであり、映像と音声のリーダーを独立に起動する。
    // 片方だけを指定したときは、もう片方の送信側を drop して受信側を閉じる (select の
    // 分岐は cfg gate でスキップされる)
    if cmaf_reader.is_some() || cmaf_audio_reader.is_some() {
        match cmaf_reader {
            Some(reader) => cmaf_source = Some(reader.start(video_input_tx)?),
            None => drop(video_input_tx),
        }
        match cmaf_audio_reader {
            Some(reader) => cmaf_audio_source = Some(reader.start(audio_input_tx)?),
            None => drop(audio_input_tx),
        }
        return Ok((
            StartedInputTasks {
                _video_capture: None,
                _fake_audio_capture: None,
                video_input_rx,
                audio_input_rx,
                mp4_source,
                reencode_source,
                cmaf_source,
                cmaf_audio_source,
            },
            audio_capture_session,
        ));
    }
    if let Some(reader) = reencode_reader {
        // MP4 再エンコード: リーダーが映像と音声の両方を供給する
        let video_input_tx = config.video_enabled.then_some(video_input_tx);
        let audio_input_tx = config.audio_enabled.then_some(audio_input_tx);
        reencode_source = Some(reader.start(video_input_tx, audio_input_tx)?);
        return Ok((
            StartedInputTasks {
                _video_capture: None,
                _fake_audio_capture: None,
                video_input_rx,
                audio_input_rx,
                mp4_source,
                reencode_source,
                cmaf_source,
                cmaf_audio_source,
            },
            audio_capture_session,
        ));
    }

    let video_capture = if config.video_enabled {
        match mp4_reader {
            Some(reader) => {
                mp4_source = Some(reader.start(video_input_tx)?);
                None
            }
            None => Some(if config.fake_capture_device {
                VideoCaptureGuard::Fake(fake_capture::start_capture(config, video_input_tx)?)
            } else {
                VideoCaptureGuard::Real(capture::start_capture(config, video_input_tx)?)
            }),
        }
    } else {
        // 送信側を drop して受信側を閉じておく (select の分岐は cfg gate でスキップ)
        drop(video_input_tx);
        None
    };

    let fake_audio_capture = if config.audio_enabled {
        if config.fake_capture_device {
            Some(fake_audio_capture::start_capture(audio_input_tx)?)
        } else {
            *audio_capture = Some(audio_capture::new_capture(config, audio_input_tx)?);
            let capture = audio_capture
                .as_mut()
                .expect("audio capture is set just above");
            audio_capture_session = Some(capture.start()?);
            tracing::info!("Audio capture started (48000 Hz, 1ch)");
            None
        }
    } else {
        drop(audio_input_tx);
        None
    };

    Ok((
        StartedInputTasks {
            _video_capture: video_capture,
            _fake_audio_capture: fake_audio_capture,
            video_input_rx,
            audio_input_rx,
            mp4_source,
            reencode_source,
            cmaf_source,
            cmaf_audio_source,
        },
        audio_capture_session,
    ))
}

/// セットアップ済みのエンコーダ一式
pub(super) struct PreparedEncoders {
    /// 映像エンコーダと映像情報
    pub(super) video: PreparedVideoEncoder,
    /// 音声エンコーダと音声情報
    pub(super) audio: PreparedAudioEncoder,
}

/// データループが書き換える状態
///
/// `run` はこの値を [`PublisherSetup`] に保持し、ループと終了処理へ引き回す。
pub(super) struct PublisherLoopState {
    /// 現在の session のストリーム開設用ハンドル
    ///
    /// cmaf ではカタログの確定前からメディアの送信に使うため、カタログではなくループが
    /// 保持する。session を移行したときに差し替える
    pub(super) handle: StreamHandle,
    /// データループを開始した時刻
    pub(super) start: Instant,
    /// 映像トラックの Group ID
    ///
    /// draft-ietf-moq-msf-02 §6.1 (Group numbering): Group ID を 0 に固定してはならない。
    /// 再起動時に以前の Group ID を下回らないよう、カタログと同じ規則で払い出す。
    pub(super) video_group_id: u64,
    /// 直前に開始した映像 Group の ID
    ///
    /// NEW_GROUP_REQUEST (§9.19.19) の値が未来の Group を指しているかの判定に使う。
    pub(super) started_video_group_id: Option<u64>,
    /// 音声トラックの Group ID ([`PublisherLoopState::video_group_id`] と同じ規則で払い出す)
    pub(super) audio_group_id: u64,
    /// 送信した音声フレームの数
    pub(super) audio_frame_count: u64,
    /// 開いている映像の Subgroup writer
    pub(super) current_video_writer: Option<SubgroupWriter>,
    /// LOCMAF の in-group 参照状態 (CMAF 入力を配信しない場合は `None`)
    ///
    /// 1 group = 1 CMAF segment であり、segment の先頭で作り直す。full / delta の選択と
    /// `ChunkMismatch` のときの full への切り替えはループ側が行う
    /// (draft-einarsson-moq-locmaf-02 §7.1 / §12.2)。
    pub(super) locmaf_group_state: Option<LocmafGroupState>,
    /// 開いている音声の Subgroup writer
    ///
    /// LOCMAF の音声は 1 group の全 Object を単一の Subgroup に載せる MUST があるため
    /// (draft-einarsson-moq-locmaf-02 §3)、group の境界で開き直す。LOC packaging の音声は
    /// Object ごとに開いて閉じるため、この値を使わない。
    pub(super) current_audio_writer: Option<SubgroupWriter>,
    /// 開いている SAP Type timeline の Subgroup writer
    ///
    /// timeline は 1 Group の全 Object を単一の Subgroup (Subgroup ID 0) に載せるため、
    /// Group の間は開いたままにする。
    pub(super) current_sap_timeline_writer: Option<SubgroupWriter>,
    /// SAP Type timeline の record 履歴
    ///
    /// Group 先頭 Object の independent timeline にアクセス可能な全 record を載せるため、
    /// track ごとに保持する (draft-ietf-moq-cmsf-02 §3.8.3)。
    pub(super) sap_timeline_records: SapTimelineRecords,
    /// LOCMAF の音声 track の in-group 参照状態 (`--input-cmaf-audio` を使わない場合は `None`)
    pub(super) locmaf_audio_group_state: Option<LocmafGroupState>,
    /// LOCMAF の音声 Group の境界を決める状態
    ///
    /// ライブ入力の音声は映像のキーフレーム境界 (映像を配信しないときは `--gop-duration`
    /// の時間窓) で Group を区切る。`--input-cmaf-audio` の音声は CMAF segment で区切る
    /// ため、この状態を使わない。
    pub(super) locmaf_audio_grouping: LocmafAudioGrouping,
    /// object モードで次に送る Object の Group 内の Object ID
    ///
    /// draft-ietf-moq-msf-02 §6.2 (Object Numbering): Group 内で 0 から 1 ずつ増やす。
    pub(super) video_object_id: u64,
    /// 受信 SUBSCRIBE と SUBSCRIBE_TRACKS 由来の派生 PUBLISH で確立した購読の送出状態
    /// (draft-ietf-moq-transport-23 §3.1)
    ///
    /// Track Alias は PUBLISH の固定値 (0 / 1 / 2 / 3) の次から採番する。
    pub(super) peer_subscriptions: Vec<PeerSubscription>,
    /// 受理した SUBSCRIBE_TRACKS の状態
    pub(super) subscribe_tracks_state: SubscribeTracksState,
    /// 動的 Track と受信 SUBSCRIBE と SUBSCRIBE_TRACKS 由来の派生 PUBLISH で共有する
    /// Track Alias の allocator
    pub(super) track_aliases: TrackAliasAllocator,
    /// 映像 Group の開始時刻を追跡するトラッカー
    ///
    /// キーフレームの要求はエンコーダを使う経路 (live capture / MP4 再エンコード) でだけ
    /// 行い、MP4 パススルーでは Group 長の観測 (debug ログ) にだけ使う。
    pub(super) gop_tracker: GopTracker,
    /// セッション終了を観測してループを抜けたかどうか
    ///
    /// 後始末の失敗をセッション終了に伴う失敗として扱うために使う。セッション終了後の
    /// `close` は CONNECT stream の送信失敗として
    /// `Error::Transport(TransportErrorKind::WebTransport(..))` に写される経路が
    /// あり、エラーの variant だけでは判別できない。
    pub(super) session_ended: bool,
    /// 符号化前の音声 PCM のバッファ
    pub(super) audio_pcm_buf: Vec<i16>,
    /// フェードで繋ぐために保持しているチャンク (PCM と TIMESTAMP)
    ///
    /// 棄却で飛んだ境目をフェードで繋ぐために保持している。捨てるかどうかは次のチャンクの
    /// 判定を見るまで分からないため、符号化へ渡すチャンクを 1 つ保持する (先読みの分だけ
    /// 符号化が 1 フレーム遅れる)。
    pub(super) audio_fade_pending: Option<(Vec<i16>, u64)>,
    /// 直前にチャンクを捨てたかどうか (捨てた直後のチャンクの先頭を落とす)
    pub(super) audio_fade_next_head: bool,
    /// live capture の映像時刻を epoch マイクロ秒へ換算する
    ///
    /// capture の時刻の起源は音声と映像 (さらにデバイスと OS) で異なるため、音声とは別に
    /// 持つ。映像は対応を小さくする向きにだけ動かす [`WallClockMapper`] を使う。
    pub(super) video_clock: WallClockMapper,
    /// live capture の音声時刻を epoch マイクロ秒へ換算する
    ///
    /// 音声はドリフトへ窓を滑らせて追従し、段差では取り直す [`AudioTimestampClock`] を使う。
    pub(super) audio_clock: AudioTimestampClock,
    /// 換算の残差 (受信時刻 − 換算した TIMESTAMP) をトラックごとに溜めたもの
    pub(super) capture_residuals: CaptureClockResiduals,
    /// live capture の音声バッファ先頭の時刻
    ///
    /// 1 つの capture フレームから複数の Opus フレームを切り出すため、切り出し位置の時刻を
    /// サンプル数から進める。
    pub(super) audio_timeline: AudioCaptureTimeline,
    /// 再エンコードで入力サンプルの PTS を出力フレームへ対応付ける待ち行列
    pub(super) pending_video_timestamps: VecDeque<u64>,
    /// Audio Config を送信済みかどうか
    ///
    /// Opus は全フレームが独立してデコード可能なため、最初の audio object だけでよい。
    pub(super) audio_config_sent: bool,
    /// 直近に音声の配信の遅れの内訳を出した時刻 (開始からのミリ秒)
    pub(super) audio_stats_logged_ms: u64,
    /// 音声の追いつきの判定 (配信ごとに 1 つ)
    ///
    /// 符号化が実時間に追いつかなくなるとキューが溜まり、遅れが受信側の基準を押し上げる
    /// ため、遅れたチャンクは符号化へ渡さずに捨てる。
    pub(super) audio_publish_catch_up: AudioPublishCatchUp,
    /// 直近にログへ出した、捨てたチャンクの数 (状態が変わったときだけログに出す)
    pub(super) audio_catch_up_logged_dropped_frames: u64,
    /// publish したメディアの保持
    ///
    /// subscriber の FETCH に配る Object と End of Unknown Range を決めるために使う
    /// (draft-ietf-moq-transport-23 §3.2 (Fetch))。GOAWAY で session を移行しても保持は
    /// 続ける (移行先の購読者も直近の Object を FETCH で取得できる)。
    pub(super) media_cache: MediaCache,
    /// ループの tick
    pub(super) tick_interval: tokio::time::Interval,
    /// カタログの送り直しの tick
    pub(super) catalog_republish_interval: tokio::time::Interval,
    /// バックグラウンド移行の受信口
    ///
    /// 移行していないときは `None` であり、select の分岐は [`wait_migration_result`] が
    /// 永久 pending にして実質無効にする。
    pub(super) migration_rx: Option<oneshot::Receiver<MigrationTaskResult>>,
    /// 進行中の移行タスク (run の終了時に打ち切る)
    pub(super) migration_task: Option<tokio::task::JoinHandle<()>>,
    /// request 単位移行のイベント送信側
    pub(super) request_migration_tx: mpsc::Sender<RequestMigrationEvent>,
    /// request 単位移行のイベント受信側
    pub(super) request_migration_rx: mpsc::Receiver<RequestMigrationEvent>,
    /// 進行中の request 単位移行の side session のタスク (run の終了時に打ち切る)
    pub(super) request_migration_tasks: Vec<tokio::task::JoinHandle<()>>,
    /// 移行先 URL ごとの side session
    ///
    /// 同じ移行先 URL を指す複数の PUBLISH は 1 本の side session を共有し、2 本目以降は
    /// slot が持つチャネルへ PUBLISH の再発行を依頼する。
    pub(super) request_migration_sessions: HashMap<String, SideSessionSlot>,
    /// 確立処理中の track (同じ track の移行を二重に開始しないために持つ)
    pub(super) migrating_tracks: Vec<PublishTrack>,
    /// request 単位移行で side session へ PUBLISH を移した映像 track の送出先
    ///
    /// 移行していない track は `None` であり、main ループが持つ現在の session の handle /
    /// data plane を使う。
    pub(super) video_publish_target: Option<PublishTarget>,
    /// request 単位移行で side session へ PUBLISH を移した音声 track の送出先
    pub(super) audio_publish_target: Option<PublishTarget>,
    /// request 単位移行で side session へ PUBLISH を移した SAP Type timeline track の送出先
    pub(super) sap_timeline_publish_target: Option<PublishTarget>,
    /// request 単位移行で side session へ PUBLISH を移した catalog track の送出先
    pub(super) catalog_publish_target: Option<PublishTarget>,
    /// 移行後に旧 session を終了するタスク (run の終了時に打ち切る)
    pub(super) old_session_closers: Vec<tokio::task::JoinHandle<()>>,
    /// 短期間に連続する GOAWAY 移行を制限する
    ///
    /// 移行先がまた GOAWAY を返す構成での再接続ストームを防ぐ。
    pub(super) migration_limiter: MigrationLimiter,
    /// WebTransport セッションの drain 状態の購読 (QUIC 直接接続と QMux では `None`)
    pub(super) wt_session_state_rx: Option<watch::Receiver<WtSessionState>>,
    /// 接続中の Track 追加・終了コマンドの受信口
    pub(super) track_commands: mpsc::Receiver<TrackCommand>,
    /// 接続中に追加した Track の registry
    pub(super) dynamic_tracks: Vec<DynamicTrack>,
    /// 動的 Track の Object を 1 本のチャネルへ集約する送信側
    pub(super) track_objects_tx: mpsc::Sender<(Vec<u8>, u64, TrackObject)>,
    /// 動的 Track の Object を集約する受信側
    pub(super) track_objects_rx: mpsc::Receiver<(Vec<u8>, u64, TrackObject)>,
    /// 動的 Track に割り当てる世代 ID
    pub(super) next_dynamic_generation: u64,
}

/// 100 ms 周期のループ tick を作る
pub(super) fn new_tick_interval() -> tokio::time::Interval {
    let mut interval = tokio::time::interval(std::time::Duration::from_millis(100));
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    interval
}

/// カタログの送り直しの interval を作る
///
/// 開始直後の 1 回は送信済みなので、1 間隔ぶん待ってから始める。
pub(super) fn new_catalog_republish_interval() -> tokio::time::Interval {
    let mut interval = tokio::time::interval_at(
        tokio::time::Instant::now() + CATALOG_REPUBLISH_INTERVAL,
        CATALOG_REPUBLISH_INTERVAL,
    );
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    interval
}

impl PublisherLoopState {
    /// データループが書き換える状態を初期化する
    ///
    /// `locmaf_track_defaults` / `locmaf_audio_track_defaults` は CMAF 入力を配信するときの
    /// 再構成既定値である。`--input-cmaf` / `--input-cmaf-audio` を使わない場合は `None` に
    /// なり、それぞれの LOCMAF の状態を持たない。
    /// `sap_timeline` が真のとき、受信 SUBSCRIBE の Track Alias の採番で SAP Type timeline の
    /// PUBLISH 用の固定値を避ける。
    pub(super) fn new(
        client: &MoqtClient,
        gop_duration_ms: u32,
        cache_duration_ms: u64,
        sap_timeline: bool,
        locmaf_track_defaults: Option<LocmafTrackDefaults>,
        locmaf_audio_track_defaults: Option<LocmafTrackDefaults>,
        track_commands: mpsc::Receiver<TrackCommand>,
    ) -> Result<Self> {
        // request stream の GOAWAY で別 URL の session へ PUBLISH を移す side session から
        // イベントを受け取るチャネル。送信側 (`request_migration_tx`) は main ループが保持し
        // 続けるため、受信は常に待てる
        let (request_migration_tx, request_migration_rx) =
            mpsc::channel::<RequestMigrationEvent>(REQUEST_MIGRATION_EVENT_CHANNEL_SIZE);
        let (track_objects_tx, track_objects_rx) = mpsc::channel::<(Vec<u8>, u64, TrackObject)>(64);

        Ok(Self {
            handle: client.handle(),
            start: Instant::now(),
            video_group_id: group_id::allocate_initial_group_id()?,
            started_video_group_id: None,
            audio_group_id: group_id::allocate_initial_group_id()?,
            audio_frame_count: 0,
            current_video_writer: None,
            locmaf_group_state: locmaf_track_defaults.map(LocmafGroupState::new),
            current_audio_writer: None,
            current_sap_timeline_writer: None,
            sap_timeline_records: SapTimelineRecords::new(),
            locmaf_audio_group_state: locmaf_audio_track_defaults.map(LocmafGroupState::new),
            locmaf_audio_grouping: LocmafAudioGrouping::new(),
            video_object_id: 0,
            peer_subscriptions: Vec::new(),
            subscribe_tracks_state: SubscribeTracksState::default(),
            track_aliases: TrackAliasAllocator::new(if sap_timeline {
                SAP_TIMELINE_TRACK_ALIAS + 1
            } else {
                AUDIO_TRACK_ALIAS + 1
            }),
            gop_tracker: GopTracker::new(gop_duration_ms),
            session_ended: false,
            audio_pcm_buf: Vec::new(),
            audio_fade_pending: None,
            audio_fade_next_head: false,
            video_clock: WallClockMapper::new(),
            audio_clock: AudioTimestampClock::new(),
            capture_residuals: CaptureClockResiduals::new(),
            audio_timeline: AudioCaptureTimeline::new(),
            pending_video_timestamps: VecDeque::new(),
            audio_config_sent: false,
            audio_stats_logged_ms: 0,
            audio_publish_catch_up: AudioPublishCatchUp::new(),
            audio_catch_up_logged_dropped_frames: 0,
            media_cache: MediaCache::new(cache_duration_ms),
            tick_interval: new_tick_interval(),
            catalog_republish_interval: new_catalog_republish_interval(),
            migration_rx: None,
            migration_task: None,
            request_migration_tx,
            request_migration_rx,
            request_migration_tasks: Vec::new(),
            request_migration_sessions: HashMap::new(),
            migrating_tracks: Vec::new(),
            video_publish_target: None,
            audio_publish_target: None,
            sap_timeline_publish_target: None,
            catalog_publish_target: None,
            old_session_closers: Vec::new(),
            migration_limiter: MigrationLimiter::new(
                MIGRATION_LIMIT_WINDOW,
                MAX_MIGRATIONS_PER_WINDOW,
            ),
            wt_session_state_rx: client.wt_session_state(),
            track_commands,
            dynamic_tracks: Vec::new(),
            track_objects_tx,
            track_objects_rx,
            next_dynamic_generation: 1,
        })
    }
}

/// `run` がセットアップ結果を保持し、データループと終了処理へ引き回す状態
///
/// 各セットアップ関数が返した値をまとめて所有する。参照だけを要求する
/// [`PublisherPipelineState`] は [`PublisherSetup::pipeline_state`] が組み立てる。
pub(super) struct PublisherSetup {
    /// データループが書き換える状態
    pub(super) loop_state: PublisherLoopState,
    /// 起動済みの入力タスク
    pub(super) input_tasks: StartedInputTasks,
    /// カタログの公開状態と組み立て入力
    pub(super) catalog: CatalogState,
    /// cmaf の配信状態 (LOC / LOCMAF では `None`)
    pub(super) cmaf: Option<CmafPublishState>,
    /// 準備済みのエンコーダ
    pub(super) encoders: PreparedEncoders,
    /// 接続済みの session と namespace
    pub(super) connected: ConnectedPublisher,
    /// 実行設定
    pub(super) config: Config,
    /// タスクメトリクスの監視
    pub(super) task_monitor: tokio_metrics::TaskMonitor,
    /// シャットダウンの監視
    pub(super) shutdown_monitor: tokio_utils::ShutdownMonitor,
}

impl PublisherSetup {
    /// セットアップ結果をまとめ、データループの初期状態を用意する
    #[expect(
        clippy::too_many_arguments,
        reason = "起動時に準備した入力・エンコーダ・カタログ・接続を 1 箇所へ引き渡すため"
    )]
    pub(super) fn new(
        config: Config,
        task_monitor: tokio_metrics::TaskMonitor,
        shutdown_monitor: tokio_utils::ShutdownMonitor,
        connected: ConnectedPublisher,
        encoders: PreparedEncoders,
        catalog: CatalogState,
        cmaf: Option<CmafPublishState>,
        input_tasks: StartedInputTasks,
        locmaf_track_defaults: Option<LocmafTrackDefaults>,
        locmaf_audio_track_defaults: Option<LocmafTrackDefaults>,
        track_commands: mpsc::Receiver<TrackCommand>,
    ) -> Result<Self> {
        let loop_state = PublisherLoopState::new(
            &connected.session.client,
            config.gop_duration_ms,
            config.cache_duration_ms,
            config.sap_timeline,
            locmaf_track_defaults,
            locmaf_audio_track_defaults,
            track_commands,
        )?;
        // フィールドの宣言順は drop 順でもある。元のローカル変数と同じく、データループの
        // 状態、入力タスク、session の順に後始末される並びにしている
        let setup = Self {
            loop_state,
            input_tasks,
            catalog,
            cmaf,
            encoders,
            connected,
            config,
            task_monitor,
            shutdown_monitor,
        };
        tracing::info!(
            "Starting publish loop (video={}, audio={}, video_delivery=subgroup, audio_delivery={}, cache_duration={}ms)",
            setup.config.video_enabled,
            setup.config.audio_enabled,
            if setup.config.audio_datagram {
                "datagram"
            } else {
                "subgroup"
            },
            setup.loop_state.media_cache.duration_ms(),
        );
        Ok(setup)
    }

    /// データループへ渡す参照だけの状態を組み立てる
    pub(super) fn pipeline_state(&mut self) -> PublisherPipelineState<'_> {
        PublisherPipelineState {
            task_monitor: &mut self.task_monitor,
            shutdown_monitor: &mut self.shutdown_monitor,
            config: &mut self.config,
            namespace: &mut self.connected.namespace,
            video_encoder: &mut self.encoders.video.encoder,
            video_timescale: &mut self.encoders.video.timescale,
            reencode_video_timescale: &mut self.encoders.video.reencode_timescale,
            audio_encoder: &mut self.encoders.audio.encoder,
            audio_publish_catch_up: &mut self.loop_state.audio_publish_catch_up,
            audio_catch_up_logged_dropped_frames: &mut self
                .loop_state
                .audio_catch_up_logged_dropped_frames,
            audio_samples_per_frame: &mut self.encoders.audio.samples_per_frame,
            audio_timescale: &mut self.encoders.audio.timescale,
            audio_config: &mut self.encoders.audio.config_bytes,
            handle: &mut self.loop_state.handle,
            catalog: &mut self.catalog,
            cmaf: &mut self.cmaf,
            video_input_rx: &mut self.input_tasks.video_input_rx,
            audio_input_rx: &mut self.input_tasks.audio_input_rx,
            start: &mut self.loop_state.start,
            video_group_id: &mut self.loop_state.video_group_id,
            started_video_group_id: &mut self.loop_state.started_video_group_id,
            audio_group_id: &mut self.loop_state.audio_group_id,
            audio_frame_count: &mut self.loop_state.audio_frame_count,
            current_video_writer: &mut self.loop_state.current_video_writer,
            locmaf_group_state: &mut self.loop_state.locmaf_group_state,
            current_audio_writer: &mut self.loop_state.current_audio_writer,
            current_sap_timeline_writer: &mut self.loop_state.current_sap_timeline_writer,
            sap_timeline_records: &mut self.loop_state.sap_timeline_records,
            locmaf_audio_group_state: &mut self.loop_state.locmaf_audio_group_state,
            locmaf_audio_grouping: &mut self.loop_state.locmaf_audio_grouping,
            video_object_id: &mut self.loop_state.video_object_id,
            peer_subscriptions: &mut self.loop_state.peer_subscriptions,
            subscribe_tracks_state: &mut self.loop_state.subscribe_tracks_state,
            track_aliases: &mut self.loop_state.track_aliases,
            gop_tracker: &mut self.loop_state.gop_tracker,
            session_ended: &mut self.loop_state.session_ended,
            audio_pcm_buf: &mut self.loop_state.audio_pcm_buf,
            audio_fade_pending: &mut self.loop_state.audio_fade_pending,
            audio_fade_next_head: &mut self.loop_state.audio_fade_next_head,
            video_clock: &mut self.loop_state.video_clock,
            audio_clock: &mut self.loop_state.audio_clock,
            capture_residuals: &mut self.loop_state.capture_residuals,
            audio_timeline: &mut self.loop_state.audio_timeline,
            pending_video_timestamps: &mut self.loop_state.pending_video_timestamps,
            audio_config_sent: &mut self.loop_state.audio_config_sent,
            audio_stats_logged_ms: &mut self.loop_state.audio_stats_logged_ms,
            media_cache: &mut self.loop_state.media_cache,
            tick_interval: &mut self.loop_state.tick_interval,
            catalog_republish_interval: &mut self.loop_state.catalog_republish_interval,
            migration_rx: &mut self.loop_state.migration_rx,
            migration_task: &mut self.loop_state.migration_task,
            request_migration_tx: &mut self.loop_state.request_migration_tx,
            request_migration_rx: &mut self.loop_state.request_migration_rx,
            request_migration_tasks: &mut self.loop_state.request_migration_tasks,
            request_migration_sessions: &mut self.loop_state.request_migration_sessions,
            migrating_tracks: &mut self.loop_state.migrating_tracks,
            video_publish_target: &mut self.loop_state.video_publish_target,
            audio_publish_target: &mut self.loop_state.audio_publish_target,
            sap_timeline_publish_target: &mut self.loop_state.sap_timeline_publish_target,
            catalog_publish_target: &mut self.loop_state.catalog_publish_target,
            old_session_closers: &mut self.loop_state.old_session_closers,
            migration_limiter: &mut self.loop_state.migration_limiter,
            wt_session_state_rx: &mut self.loop_state.wt_session_state_rx,
            client: &mut self.connected.session.client,
            data_plane: &mut self.connected.session.data_plane,
            video_request_id: &mut self.connected.session.video_request_id,
            audio_request_id: &mut self.connected.session.audio_request_id,
            sap_timeline_request_id: &mut self.connected.session.sap_timeline_request_id,
            catalog_request_id: &mut self.connected.session.catalog_request_id,
            namespace_request_id: &mut self.connected.session.namespace_request_id,
            track_commands: &mut self.loop_state.track_commands,
            dynamic_tracks: &mut self.loop_state.dynamic_tracks,
            track_objects_tx: &mut self.loop_state.track_objects_tx,
            track_objects_rx: &mut self.loop_state.track_objects_rx,
            next_dynamic_generation: &mut self.loop_state.next_dynamic_generation,
        }
    }

    /// 終了処理へ渡す参照だけの状態を組み立てる
    pub(super) fn finish_context(&mut self) -> PublishFinishContext<'_> {
        PublishFinishContext {
            migration_task: &mut self.loop_state.migration_task,
            old_session_closers: &mut self.loop_state.old_session_closers,
            mp4_source: &mut self.input_tasks.mp4_source,
            reencode_source: &mut self.input_tasks.reencode_source,
            cmaf_source: &mut self.input_tasks.cmaf_source,
            cmaf_audio_source: &mut self.input_tasks.cmaf_audio_source,
            current_video_writer: &mut self.loop_state.current_video_writer,
            current_audio_writer: &mut self.loop_state.current_audio_writer,
            current_sap_timeline_writer: &mut self.loop_state.current_sap_timeline_writer,
            video_request_id: self.connected.session.video_request_id,
            client: &mut self.connected.session.client,
            video_publish_target: &self.loop_state.video_publish_target,
            session_ended: self.loop_state.session_ended,
            audio_request_id: self.connected.session.audio_request_id,
            audio_publish_target: &self.loop_state.audio_publish_target,
            sap_timeline_request_id: self.connected.session.sap_timeline_request_id,
            sap_timeline_publish_target: &self.loop_state.sap_timeline_publish_target,
            catalog_publish_target: &self.loop_state.catalog_publish_target,
            catalog_request_id: self.connected.session.catalog_request_id,
            namespace_request_id: self.connected.session.namespace_request_id,
            peer_subscriptions: &mut self.loop_state.peer_subscriptions,
            subscribe_tracks_state: &mut self.loop_state.subscribe_tracks_state,
            request_migration_tasks: &mut self.loop_state.request_migration_tasks,
            request_migration_sessions: &mut self.loop_state.request_migration_sessions,
            dynamic_tracks: &mut self.loop_state.dynamic_tracks,
        }
    }
}

/// `--clear-key` と他の設定の整合を検査する
///
/// `--clear-key` はライブ入力から組み立てる LOCMAF と cmaf を暗号化する。CLI でも同じ検査を
/// するが、[`Config`] を直接組み立てる利用者もいるため、パイプラインでも検査する。
///
/// 映像の subsample 暗号化に対応するコーデックの gate はここに集約する。
/// `--input-mp4` のパススルーは入力ファイルの sample entry でコーデックが決まるが、MP4 の
/// 読み込みが AV1 / H.264 / H.265 以外を拒否するため、ここでは扱わない。
///
/// # Errors
///
/// packaging が LOCMAF / cmaf でない、またはエンコーダ経路で映像の subsample 暗号化に対応しない
/// コーデックを選んだ場合にエラーになる。
pub(super) fn validate_clear_key_config(config: &Config) -> Result<()> {
    if config.clear_key.is_none() {
        return Ok(());
    }
    if !matches!(config.packaging, Packaging::Locmaf | Packaging::Cmaf) {
        // `--input-cmaf` / `--input-cmaf-audio` は入力の暗号化をそのまま配信するため、
        // packaging を足しても `--clear-key` とは併用できない。追加の指定で解決できると
        // 誤解させないよう、メッセージで示す
        return Err(Error::Other(
            "--clear-key encrypts the live LOCMAF or CMAF output and requires locmaf or cmaf packaging; it cannot be used with --input-cmaf or --input-cmaf-audio, which pass the input encryption through"
                .to_string(),
        ));
    }
    // 映像の subsample 暗号化に対応しないコーデックで暗号化を始めると、sample entry と
    // カタログだけが保護を宣言してサンプルは平文のままになる。エンコーダ経路のコーデックは
    // 起動時に決まるため、ここで拒否する
    if config.video_enabled
        && config.input_mp4.is_none()
        && matches!(config.video_codec, VideoCodec::Vp8)
    {
        return Err(Error::Other(
            "--clear-key does not support VP8 video; specify --video-codec av1, h264, h265, or vp9, or use --no-video"
                .to_string(),
        ));
    }
    Ok(())
}

/// `--sap-timeline` と他の設定の整合を検査する
///
/// CLI でも同じ検査をするが、[`Config`] を直接組み立てる利用者もいるためパイプラインでも
/// 検査する。SAP Type timeline は cmaf 映像の Group / Object 境界に対応する track として
/// 組み立てるため、既にパッケージされた入力や cmaf 以外の packaging、映像を配信しない
/// 設定では作らない。
///
/// # Errors
///
/// `--input-cmaf` / `--input-cmaf-audio` との併用、cmaf 以外の packaging、映像無効、
/// 映像 track 名との衝突のいずれかに該当する場合にエラーになる。
pub(super) fn validate_sap_timeline_config(config: &Config) -> Result<()> {
    if !config.sap_timeline {
        return Ok(());
    }
    if config.input_cmaf.is_some() || config.input_cmaf_audio.is_some() {
        return Err(Error::Other(
            "--sap-timeline cannot be used with --input-cmaf or --input-cmaf-audio (the input is already packaged)"
                .to_string(),
        ));
    }
    if config.packaging != Packaging::Cmaf {
        return Err(Error::Other(
            "--sap-timeline requires --packaging cmaf".to_string(),
        ));
    }
    if !config.video_enabled {
        return Err(Error::Other(
            "--sap-timeline cannot be used with --no-video".to_string(),
        ));
    }
    if config.track_name == SAP_TIMELINE_TRACK_NAME {
        return Err(Error::Other(format!(
            "--track-name must not be {SAP_TIMELINE_TRACK_NAME} while --sap-timeline is enabled"
        )));
    }
    Ok(())
}
