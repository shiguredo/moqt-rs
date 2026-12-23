//! CMAF / LOCMAF 入力の保持・暗号化・配信

use super::*;
use moq_codec::emsg::{EventMessage, EventMessagePresentationTime};

/// cmaf / locmaf のカタログ確定までの保持量の上限 (sample 数)
///
/// 映像の最初のキーフレームと音声の最初の sample が揃わないまま入力を読み続けないための
/// 期限である。設定値から一意に導けないため定数にする。目安は 30 fps で 20 秒分である。
pub(super) const CMAF_MAX_BUFFERED_SAMPLES: usize = 600;

/// cmaf / locmaf のカタログ確定までの保持量の上限 (エンコード済み payload の合計バイト数)
///
/// metadata (Timestamp / sample entry / 組み立て後の moof + mdat) は含めない。
pub(super) const CMAF_MAX_BUFFERED_BYTES: usize = 64 * 1024 * 1024;

/// cmaf / locmaf のカタログ確定の契機と保持量の上限を判定する状態 (I/O を持たない)
///
/// 疑似キャプチャの入力とイベントの到着順は `run_publisher_loop` の `select!` で決まらず、
/// モックも使えないため、判断だけを型に切り出して単体テストで固定する。
pub(super) struct CmafCatalogGate {
    /// 映像 track を配信するか (最初のキーフレームを待つ)
    pub(super) video_required: bool,
    /// 音声 track を配信するか (最初の sample を待つ)
    pub(super) audio_required: bool,
    /// 映像の最初のキーフレームを保持したか
    pub(super) video_sample_recorded: bool,
    /// 音声の最初の sample を保持したか
    pub(super) audio_sample_recorded: bool,
    /// 保持している sample 数 (全 track の合計)
    pub(super) buffered_samples: usize,
    /// 保持しているエンコード済み payload の合計バイト数
    pub(super) buffered_bytes: usize,
}

impl CmafCatalogGate {
    /// 配信する track からゲートを作る
    pub(super) fn new(video_required: bool, audio_required: bool) -> Self {
        Self {
            video_required,
            audio_required,
            video_sample_recorded: false,
            audio_sample_recorded: false,
            buffered_samples: 0,
            buffered_bytes: 0,
        }
    }

    /// 映像 sample を保持するかを決め、保持する場合は保持量へ加算する
    ///
    /// 最初のキーフレームより前の sample は捨て、契機にも保持量にも数えない。戻り値が
    /// `false` の sample は buffer へ積まない。
    pub(super) fn record_video_sample(&mut self, keyframe: bool, size: usize) -> Result<bool> {
        if !self.video_sample_recorded {
            if !keyframe {
                // 先頭の映像 sample がキーフレームでない場合は捨てる。キーフレームが届かない
                // まま入力が尽きた場合は確定できないため、呼び出し側がエラーにする
                return Ok(false);
            }
            self.video_sample_recorded = true;
        }
        self.add_sample(size)?;
        Ok(true)
    }

    /// 音声 sample を保持量へ加算する
    pub(super) fn record_audio_sample(&mut self, size: usize) -> Result<()> {
        self.audio_sample_recorded = true;
        self.add_sample(size)
    }

    /// 保持量を加算し、上限を超えていれば英語のエラーを返す
    pub(super) fn add_sample(&mut self, size: usize) -> Result<()> {
        self.buffered_samples = self
            .buffered_samples
            .checked_add(1)
            .ok_or_else(|| Error::Other("the CMAF sample buffer count overflowed".to_string()))?;
        self.buffered_bytes = self
            .buffered_bytes
            .checked_add(size)
            .ok_or_else(|| Error::Other("the CMAF sample buffer size overflowed".to_string()))?;
        if self.buffered_samples > CMAF_MAX_BUFFERED_SAMPLES {
            return Err(Error::Other(format!(
                "cannot finalize the CMAF catalog: more than {CMAF_MAX_BUFFERED_SAMPLES} samples were buffered before the required initialization samples arrived"
            )));
        }
        if self.buffered_bytes > CMAF_MAX_BUFFERED_BYTES {
            return Err(Error::Other(format!(
                "cannot finalize the CMAF catalog: more than {CMAF_MAX_BUFFERED_BYTES} bytes of samples were buffered before the required initialization samples arrived"
            )));
        }
        Ok(())
    }

    /// 有効な track の最初の保持 sample が揃ったか
    pub(super) fn is_ready(&self) -> bool {
        (!self.video_required || self.video_sample_recorded)
            && (!self.audio_required || self.audio_sample_recorded)
    }

    /// 保持量を 0 に戻す (カタログ公開後に buffer を送り終えたとき)
    pub(super) fn clear_buffered(&mut self) {
        self.buffered_samples = 0;
        self.buffered_bytes = 0;
    }
}

/// cmaf のカタログ確定まで保持する 1 sample
pub(super) struct BufferedCmafSample {
    /// エンコード済み payload
    pub(super) data: Vec<u8>,
    /// キーフレームの Video Config (音声と非キーフレームでは `None`)
    ///
    /// カタログ公開後に保持 sample を送るとき、映像のキーフレームごとに sample entry を
    /// 組み直して配信中の変化を検出する。保持した時点の Video Config を捨てると、
    /// 組み直しが「Video Config が無い」エラーになり、AV1 / H.264 / H.265 の保持 sample を
    /// 送出できなくなるため、値をそのまま保持する。
    pub(super) video_config: Option<Vec<u8>>,
    /// LOC 経路で Timestamp として送る値 (tfdt の元になる)
    pub(super) timestamp: u64,
    /// キーフレームかどうか
    pub(super) keyframe: bool,
    /// 音声の 1 sample 分の尺 (マイクロ秒)。映像では 0
    ///
    /// カタログ公開後に音声の送出統計 (`AudioPublishCatchUp`) を記録するために使う。
    pub(super) duration_us: u64,
}

/// cmaf でカタログ確定まで保持する sample
#[derive(Default)]
pub(super) struct CmafMediaBuffer {
    /// 映像の保持 sample (元の順序)
    pub(super) video: VecDeque<BufferedCmafSample>,
    /// 音声の保持 sample (元の順序)
    pub(super) audio: VecDeque<BufferedCmafSample>,
}

impl CmafMediaBuffer {
    /// 保持している sample が 1 つも無いか
    pub(super) fn is_empty(&self) -> bool {
        self.video.is_empty() && self.audio.is_empty()
    }
}

/// cmaf / locmaf の chunk 組み立て
pub(super) enum DeferredTrackWriter {
    /// cmaf の moof + mdat
    Cmaf(ChunkWriter),
    /// locmaf の locmafHeader + mdat
    Locmaf(LocmafWriter),
}

/// ライブ LOCMAF / cmaf の暗号化に使う値
pub(super) struct LiveEncryption {
    /// ClearKey の KID と鍵
    pub(super) key: ClearKey,
    /// tenc に写す値
    pub(super) track: TrackEncryption,
    /// LOCMAF の track 既定値とカタログの Content Protection に写す tenc
    pub(super) tenc: LocmafTencDefaults,
    /// init segment とカタログに載せる pssh
    pub(super) pssh: PsshBox,
}

/// ライブ LOCMAF / cmaf の per-sample IV の長さ (bytes)
///
/// `tenc.default_Per_Sample_IV_Size` と、実際に暗号化で使う IV の長さを揃える。
pub(super) const LIVE_CLEARKEY_PER_SAMPLE_IV_SIZE: u8 = 8;

/// ライブ LOCMAF / cmaf の `schm.scheme_type`
///
/// ライブ LOCMAF / cmaf の暗号化は `cenc` だけを使う。
pub(super) const LIVE_CLEARKEY_SCHEME_TYPE: [u8; 4] = *b"cenc";

/// `TrackEncryption` から LOCMAF の track 既定値を導出する
///
/// `tenc` と重複する値は、暗号化の設定と食い違わないよう [`TrackEncryption`] から導く。
/// `default_is_protected` が真なのは、暗号化する track の sample entry を必ず保護するためで
/// ある。`scheme_type` は対応する保護方式が `cenc` だけであるため
/// [`LIVE_CLEARKEY_SCHEME_TYPE`] で固定する。
pub(super) fn live_tenc_defaults(track: &TrackEncryption) -> LocmafTencDefaults {
    LocmafTencDefaults {
        default_is_protected: true,
        default_per_sample_iv_size: track.per_sample_iv_size,
        default_constant_iv: Vec::new(),
        default_kid: track.kid,
        scheme_type: LIVE_CLEARKEY_SCHEME_TYPE,
        default_crypt_byte_block: 0,
        default_skip_byte_block: 0,
    }
}

/// cmaf 映像の Event Message box を生成する状態
///
/// draft-ietf-moq-cmsf-02 §3.7.5 (Event messages): `--emsg-scheme-uri` が指定されたとき、
/// cmaf 映像のキーフレーム Object (Group 先頭 Object) の chunk の先頭に Event Message box
/// を 1 つ載せる。`id` は track 内で 0 から単調増加し、`presentation_time` はその Object の
/// `timestamp` を track の timescale で表した絶対時刻 (version 1) にする。
pub(super) struct CmafEmsgState {
    /// Event Message box の `scheme_id_uri`
    pub(super) scheme_id_uri: String,
    /// Event Message box の `value` (省略時は空文字列)
    pub(super) value: Option<String>,
    /// Event Message box の `message_data`
    pub(super) message_data: Vec<u8>,
    /// 次に使う Event Message の `id`
    pub(super) next_id: u32,
}

impl CmafEmsgState {
    /// 次のキーフレーム用の Event Message box を 1 つ組み立てる
    ///
    /// `id` を払い出してから box を encode する。返す bytes は box header を含む完全な
    /// `emsg` box であり、[`ChunkWriter`] が chunk の先頭に置く。
    pub(super) fn encode_next(&mut self, timestamp: u64, timescale: u32) -> Result<Vec<u8>> {
        let id = self.next_id;
        self.next_id = self
            .next_id
            .checked_add(1)
            .ok_or_else(|| Error::Other("the Event Message id is exhausted".to_string()))?;
        let event = EventMessage {
            flags: 0,
            scheme_id_uri: self.scheme_id_uri.clone(),
            value: self.value.clone().unwrap_or_default(),
            timescale,
            presentation_time: EventMessagePresentationTime::Absolute(timestamp),
            event_duration: 0,
            id,
            message_data: self.message_data.clone(),
        };
        event
            .encode_box()
            .map_err(|e| Error::Other(format!("failed to encode the Event Message box: {e}")))
    }
}

/// 設定から cmaf 映像の Event Message の状態を作る
///
/// `--emsg-scheme-uri` が無ければ `None` を返す。Event Message は cmaf の映像 track に
/// だけ載せるため、packaging が cmaf でない、または映像を配信しない設定ではエラーにする。
fn new_cmaf_emsg_state(config: &Config) -> Result<Option<CmafEmsgState>> {
    let Some(scheme_id_uri) = config.emsg_scheme_uri.as_ref() else {
        return Ok(None);
    };
    if config.packaging != Packaging::Cmaf || !config.video_enabled {
        return Err(Error::Other(
            "--emsg-scheme-uri requires --packaging cmaf and an enabled video track".to_string(),
        ));
    }
    if scheme_id_uri.as_bytes().contains(&0)
        || config
            .emsg_value
            .as_deref()
            .is_some_and(|value| value.as_bytes().contains(&0))
    {
        return Err(Error::Other(
            "the Event Message scheme_id_uri and value must not contain a NUL byte".to_string(),
        ));
    }
    Ok(Some(CmafEmsgState {
        scheme_id_uri: scheme_id_uri.clone(),
        value: config.emsg_value.clone(),
        message_data: config.emsg_data.clone(),
        next_id: 0,
    }))
}

/// cmaf / locmaf の映像 track の組み立て状態
pub(super) struct CmafVideoTrack {
    /// エンコーダの出力から sample entry を組み立てるか
    ///
    /// `--input-mp4` のパススルーは元の MP4 の sample entry を使うため `false` になる。
    pub(super) from_encoder: bool,
    /// 使用する sample entry
    ///
    /// エンコーダ経路では最初のキーフレームが届くまで `None` である。暗号化する場合は
    /// `encv` に置き換えた entry を保持する。
    pub(super) sample_entry: Option<SampleEntry>,
    /// エンコーダ経路の codec
    pub(super) codec: VideoCodec,
    /// tfdt / duration の timescale
    pub(super) timescale: u32,
    /// trun に書く 1 sample 分の名目 duration
    pub(super) duration: u32,
    /// chunk の組み立てと sequence_number / tfdt の追跡
    pub(super) writer: DeferredTrackWriter,
    /// 暗号化する映像の subsample の組み立て状態
    ///
    /// エンコーダ経路では最初のキーフレームが届くまで `None` である
    /// ([`record_cmaf_video_sample_entry`] が sample entry を確定させた時点で入る)。
    /// subsample 暗号化に対応しない sample entry (VP8 など) でも `None` になるが、起動時の
    /// gate ([`validate_clear_key_config`]) が暗号化するコーデックを限定しているため、
    /// 暗号化の経路で `None` になることはない。
    pub(super) subsample: Option<VideoSubsampleState>,
    /// キーフレーム Object に載せる Event Message box の状態 (`--emsg-scheme-uri` 指定時のみ)
    pub(super) emsg: Option<CmafEmsgState>,
}

/// 映像コーデックごとの subsample 組み立て状態
///
/// AV1 と VP9 は参照フレームの状態をサンプルをまたいで保持する必要があるため、track ごとに
/// 1 つ持つ。H.264 / H.265 は状態を持たない。
pub(super) enum VideoSubsampleState {
    /// H.264 / H.265。長さプレフィックスのサイズと NAL の種類を持つ
    Nal {
        /// `avcC` / `hvcC` の `lengthSizeMinusOne + 1`
        length_size: u8,
        /// NAL の種類
        codec: NalCodec,
    },
    /// AV1
    ///
    /// `Av1SubsampleContext` は参照フレームの状態と Sequence Header を抱えて大きいため、
    /// enum 全体が大きくなって `clippy::large_enum_variant` に触れないよう `Box` に包む。
    /// VP9 の状態は小さいので包まない。
    Av1(Box<moq_cenc::av1::Av1SubsampleContext>),
    /// VP9
    Vp9(moq_cenc::vp9::Vp9SubsampleContext),
}

impl VideoSubsampleState {
    /// 1 サンプル分の subsample map を組み立てる
    ///
    /// AV1 と VP9 は参照フレームの状態を更新するため `&mut self` を取る。
    pub(super) fn subsamples(
        &mut self,
        data: &[u8],
    ) -> Result<Vec<shiguredo_mp4::boxes::Subsample>> {
        match self {
            Self::Nal { length_size, codec } => nal::subsamples(data, *length_size, *codec)
                .map_err(|e| Error::Other(format!("failed to build the NAL subsamples: {e}"))),
            Self::Av1(context) => context
                .subsamples(data)
                .map_err(|e| Error::Other(format!("failed to build the AV1 subsamples: {e}"))),
            Self::Vp9(context) => context
                .subsamples(data)
                .map_err(|e| Error::Other(format!("failed to build the VP9 subsamples: {e}"))),
        }
    }
}

/// cmaf / locmaf の音声 track の組み立て状態
pub(super) struct CmafAudioTrack {
    /// 使用する sample entry (エンコーダの設定から起動時に決まる)
    ///
    /// 暗号化する場合は `enca` に置き換えた entry を保持する。
    pub(super) sample_entry: SampleEntry,
    /// tfdt / duration の timescale
    pub(super) timescale: u32,
    /// trun に書く 1 sample 分の名目 duration
    pub(super) duration: u32,
    /// chunk の組み立てと sequence_number / tfdt の追跡
    pub(super) writer: DeferredTrackWriter,
    /// 直前に組み立てた LOCMAF の chunk の BMDT と尺 (live の音声だけが使う)
    ///
    /// live capture の TIMESTAMP は capture の時計の補正で数百マイクロ秒揺れる。
    /// draft-einarsson-moq-locmaf-02 §12.2 は delta header の BMDT を直前の chunk の尺から
    /// 導出し、CMAF は decode timeline の連続性を要求するため、揺れを吸収して直前の chunk の
    /// 終端に揃える。`--input-cmaf-audio` の BMDT は入力の moof から取るため使わない。
    pub(super) decode_timeline: Option<AudioDecodeTimeline>,
}

/// cmaf / locmaf の配信状態 (LOC では `None`)
pub(super) struct CmafPublishState {
    /// 配信する packaging
    pub(super) packaging: Packaging,
    /// カタログ確定の契機と保持量の上限
    pub(super) gate: CmafCatalogGate,
    /// カタログ確定まで保持する sample
    pub(super) buffer: CmafMediaBuffer,
    /// 映像 track (映像を配信しない場合は `None`)
    pub(super) video: Option<CmafVideoTrack>,
    /// 音声 track (音声を配信しない場合は `None`)
    pub(super) audio: Option<CmafAudioTrack>,
    /// ClearKey の暗号化設定 (平文の配信では `None`)
    pub(super) encryption: Option<LiveEncryption>,
}

/// ClearKey の暗号化設定を組み立てる
///
/// `--clear-key` で暗号化するのはライブ入力から組み立てる LOCMAF と cmaf である。
/// packaging が LOCMAF / cmaf でなければ `None` を返す。この判定は、カタログの Content
/// Protection の付与と sample entry の保護の両方が同じ条件になるようにするためのものである。
pub(super) fn live_encryption(config: &Config) -> Result<Option<LiveEncryption>> {
    if !matches!(config.packaging, Packaging::Locmaf | Packaging::Cmaf) {
        return Ok(None);
    }
    let Some(key) = config.clear_key.as_ref() else {
        return Ok(None);
    };
    let kid = key.kid();
    let track = TrackEncryption::cenc(kid, LIVE_CLEARKEY_PER_SAMPLE_IV_SIZE)
        .map_err(|e| Error::Other(format!("failed to configure CENC: {e}")))?;
    let tenc = live_tenc_defaults(&track);
    Ok(Some(LiveEncryption {
        key: key.clone(),
        track,
        tenc,
        pssh: moq_cenc::mp4::clear_key_pssh(kid),
    }))
}

/// 平文の sample entry を CENC の保護された sample entry に置き換える
pub(super) fn protect_entry(
    entry: &SampleEntry,
    encryption: &LiveEncryption,
) -> Result<SampleEntry> {
    moq_cenc::mp4::protect_sample_entry(entry, &encryption.track)
        .map_err(|e| Error::Other(format!("failed to protect the sample entry: {e}")))
}

/// cmaf の 1 sample を ClearKey で暗号化し、CENC の SAI を返す
///
/// `subsamples` が空なら full-sample 暗号化、空でなければ subsample 暗号化になる。映像は
/// [`VideoSubsampleState::subsamples`] が組み立てた並びを渡し、音声は空を渡す。
/// `senc` に載せる SAI をそのまま [`SampleEncryptionInfo`] として返す。
pub(super) fn encrypt_cmaf_sample(
    encryption: &LiveEncryption,
    data: &[u8],
    subsamples: Vec<Subsample>,
) -> Result<(Vec<u8>, SampleEncryptionInfo)> {
    let iv = cenc::random_iv(usize::from(LIVE_CLEARKEY_PER_SAMPLE_IV_SIZE))
        .map_err(|e| Error::Other(format!("failed to generate an IV: {e}")))?;
    let sample = SampleEncryption {
        iv: iv.clone(),
        subsamples: subsamples.clone(),
    };
    let encrypted = cenc::encrypt_sample(&encryption.key, &encryption.track, &sample, data)
        .map_err(|e| Error::Other(format!("failed to encrypt the cmaf sample: {e}")))?;
    Ok((
        encrypted,
        SampleEncryptionInfo {
            iv,
            subsamples,
            kid: None,
            constant_iv: None,
        },
    ))
}

/// 平文の映像 sample entry から subsample の組み立て状態を作る
///
/// subsample 暗号化に対応しない sample entry (VP8 など) では `None` を返す。VP8 は VP9
/// binding が clear 範囲を定めておらず、参照実装も full-sample 暗号化のままであるため、
/// 映像の subsample 暗号化を行わない。
///
/// 暗号化する track が対応した sample entry になることは、起動時の gate
/// ([`validate_clear_key_config`]) と MP4 の読み込み (`mp4` モジュールが AV1 / H.264 / H.265
/// だけを受け付ける) が保証する。
pub(super) fn video_subsample_state(entry: &SampleEntry) -> Option<VideoSubsampleState> {
    if let Some((length_size, codec)) = nal_track_info(entry) {
        return Some(VideoSubsampleState::Nal { length_size, codec });
    }
    match entry {
        SampleEntry::Av01(_) => Some(VideoSubsampleState::Av1(Box::new(
            moq_cenc::av1::Av1SubsampleContext::new(),
        ))),
        SampleEntry::Vp09(_) => Some(VideoSubsampleState::Vp9(
            moq_cenc::vp9::Vp9SubsampleContext::new(),
        )),
        _ => None,
    }
}

/// NAL の長さプレフィックスのサイズと種類を返す
pub(super) fn nal_track_info(entry: &SampleEntry) -> Option<(u8, NalCodec)> {
    match entry {
        SampleEntry::Avc1(entry) => Some((
            entry.avcc_box.length_size_minus_one.get() + 1,
            NalCodec::H264,
        )),
        SampleEntry::Hvc1(entry) => Some((
            entry.hvcc_box.length_size_minus_one.get() + 1,
            NalCodec::H265,
        )),
        SampleEntry::Hev1(entry) => Some((
            entry.hvcc_box.length_size_minus_one.get() + 1,
            NalCodec::H265,
        )),
        _ => None,
    }
}

impl CmafPublishState {
    /// cmaf / locmaf の配信状態を組み立てる (packaging が loc の場合は `None`)
    ///
    /// sample entry と timescale は、入力 MP4 のパススルーでは元の MP4 から、それ以外は
    /// エンコーダの設定から決める。映像のエンコーダ経路の sample entry は最初のキーフレームが
    /// 届くまで決まらないため、`None` のまま保持する。
    pub(super) fn new(
        config: &Config,
        inputs: &PreparedInputs,
        video: &PreparedVideoEncoder,
        audio: &PreparedAudioEncoder,
    ) -> Result<Option<Self>> {
        // Event Message の設定は packaging に関係なく検証する。loc の設定や映像を配信しない
        // 設定で `--emsg-scheme-uri` が指定されたまま進まないようにする
        let _ = new_cmaf_emsg_state(config)?;
        if !is_deferred_packaging(config.packaging) {
            return Ok(None);
        }
        let encryption = live_encryption(config)?;
        let video_track = if config.video_enabled {
            Some(new_cmaf_video_track(
                config,
                inputs,
                video,
                encryption.as_ref(),
            )?)
        } else {
            None
        };
        let audio_track = if config.audio_enabled {
            Some(new_cmaf_audio_track(config, audio, encryption.as_ref())?)
        } else {
            None
        };
        Ok(Some(Self {
            packaging: config.packaging,
            gate: CmafCatalogGate::new(config.video_enabled, config.audio_enabled),
            buffer: CmafMediaBuffer::default(),
            video: video_track,
            audio: audio_track,
            encryption,
        }))
    }
}

/// cmaf の映像 track の組み立て状態を作る
pub(super) fn new_cmaf_video_track(
    config: &Config,
    inputs: &PreparedInputs,
    video: &PreparedVideoEncoder,
    encryption: Option<&LiveEncryption>,
) -> Result<CmafVideoTrack> {
    let emsg = new_cmaf_emsg_state(config)?;
    if let Some(reader) = inputs.mp4_reader.as_ref() {
        // `--input-mp4` のパススルーは元の MP4 の sample entry をそのまま使う
        let info = reader.info();
        let timescale = u32::try_from(info.timescale).map_err(|_| {
            Error::Other(format!(
                "the MP4 video timescale does not fit in the CMAF mdhd: {}",
                info.timescale
            ))
        })?;
        let clear_entry = reader.sample_entry().clone();
        let subsample = video_subsample_state(&clear_entry);
        let sample_entry = match encryption {
            Some(encryption) => protect_entry(&clear_entry, encryption)?,
            None => clear_entry,
        };
        return Ok(CmafVideoTrack {
            from_encoder: false,
            sample_entry: Some(sample_entry),
            codec: config.video_codec,
            timescale,
            duration: cmaf_packaging::video_sample_duration(timescale, info.fps),
            writer: match config.packaging {
                Packaging::Locmaf => DeferredTrackWriter::Locmaf(LocmafWriter::new()),
                // 入力 MP4 のメディア時刻は壁時計ではないため prft を付けない
                _ => DeferredTrackWriter::Cmaf(ChunkWriter::new(CMAF_TRACK_ID, false)),
            },
            subsample,
            emsg,
        });
    }
    if video.encoder.is_none() {
        return Err(Error::Other(
            "CMAF packaging requires a video encoder or an MP4 passthrough input".to_string(),
        ));
    }
    // live capture は Unix epoch マイクロ秒を送るため timescale を 1,000,000 にする。
    // 再エンコードは入力映像トラックの timescale を使う
    let timescale = match video.reencode_timescale {
        Some(timescale) => u32::try_from(timescale).map_err(|_| {
            Error::Other(format!(
                "the re-encode video timescale does not fit in the CMAF mdhd: {timescale}"
            ))
        })?,
        None => 1_000_000,
    };
    Ok(CmafVideoTrack {
        from_encoder: true,
        sample_entry: None,
        codec: config.video_codec,
        timescale,
        duration: cmaf_packaging::video_sample_duration(timescale, video.encode_fps),
        writer: match config.packaging {
            Packaging::Locmaf => DeferredTrackWriter::Locmaf(LocmafWriter::new()),
            // live capture の tfdt だけが Unix epoch マイクロ秒であり、prft で壁時計を伝える。
            // 再エンコードの入力トラックの時刻は壁時計ではないため prft を付けない
            _ => DeferredTrackWriter::Cmaf(ChunkWriter::new(
                CMAF_TRACK_ID,
                video.timescale.is_none(),
            )),
        },
        // エンコーダ経路の sample entry は最初のキーフレームが届くまで決まらない
        // ([`record_cmaf_video_sample_entry`] が設定する)
        subsample: None,
        emsg,
    })
}

/// cmaf の音声 track の組み立て状態を作る
pub(super) fn new_cmaf_audio_track(
    config: &Config,
    audio: &PreparedAudioEncoder,
    encryption: Option<&LiveEncryption>,
) -> Result<CmafAudioTrack> {
    let samples_per_frame = audio.samples_per_frame.ok_or_else(|| {
        Error::Other(
            "CMAF packaging requires an audio encoder with a known samples-per-frame value"
                .to_string(),
        )
    })?;
    let audio_config = audio.config_bytes.as_deref().ok_or_else(|| {
        Error::Other(
            "the audio encoder did not provide its configuration for the CMAF sample entry"
                .to_string(),
        )
    })?;
    let sample_entry = cmaf_packaging::audio_sample_entry(
        config.audio_codec,
        audio_config,
        AUDIO_SAMPLE_RATE,
        AUDIO_CHANNELS,
        config.audio_bitrate,
    )?;
    let sample_entry = match encryption {
        Some(encryption) => protect_entry(&sample_entry, encryption)?,
        None => sample_entry,
    };
    // live capture は 1,000,000、再エンコードは入力音声トラックの timescale を使う
    let timescale = match audio.timescale {
        Some(timescale) => u32::try_from(timescale).map_err(|_| {
            Error::Other(format!(
                "the audio timescale does not fit in the CMAF mdhd: {timescale}"
            ))
        })?,
        None => 1_000_000,
    };
    Ok(CmafAudioTrack {
        sample_entry,
        timescale,
        duration: cmaf_packaging::audio_sample_duration(
            timescale,
            AUDIO_SAMPLE_RATE,
            samples_per_frame,
        ),
        writer: match config.packaging {
            Packaging::Locmaf => DeferredTrackWriter::Locmaf(LocmafWriter::new()),
            // live capture の tfdt だけが Unix epoch マイクロ秒であり、prft で壁時計を伝える。
            // 再エンコードの入力トラックの時刻は壁時計ではないため prft を付けない
            _ => DeferredTrackWriter::Cmaf(ChunkWriter::new(
                CMAF_TRACK_ID,
                audio.timescale.is_none(),
            )),
        },
        decode_timeline: None,
    })
}

/// cmaf で新しいメディア入力を読み出してよいか
///
/// カタログの確定前は、確定に必要な最初の sample を揃えるために読み出す。確定後は完全
/// カタログの初回送出が完了するまで読み出さず、完了したら保持した sample を送ってから
/// 再開する。`--input-mp4-reencode` は 1 つのリーダーが映像と音声を供給するため、両方の
/// 分岐が同じ条件で止まる。
pub(super) fn cmaf_accepts_media_input(state: &PublisherPipelineState<'_>) -> bool {
    state.cmaf.is_none()
        || !state.catalog.publication.can_republish()
        || state.catalog.publication.can_publish_media()
}

/// cmaf のカタログ確定と、保持した sample の送出を進める
///
/// ループの先頭で呼ぶ。カタログを確定できる sample が揃っていれば確定して送信し、初回送出が
/// 完了していれば保持した sample を track ごとに元の順序で送る。
pub(super) async fn process_cmaf_pipeline(
    state: &mut PublisherPipelineState<'_>,
) -> Result<LoopFlow> {
    if state.cmaf.is_none() {
        return Ok(LoopFlow::Continue);
    }
    if !state.catalog.publication.can_republish()
        && state.cmaf.as_ref().is_some_and(|cmaf| cmaf.gate.is_ready())
        && let LoopFlow::Break = finalize_cmaf_catalog(state).await?
    {
        return Ok(LoopFlow::Break);
    }
    if state.catalog.publication.can_publish_media()
        && state
            .cmaf
            .as_ref()
            .is_some_and(|cmaf| !cmaf.buffer.is_empty())
    {
        return flush_cmaf_samples(state).await;
    }
    Ok(LoopFlow::Continue)
}

/// LOCMAF の track 既定値を組み立てる
pub(super) fn locmaf_track_defaults(
    timescale: u32,
    handler_type: [u8; 4],
    tenc: Option<LocmafTencDefaults>,
) -> LocmafTrackDefaults {
    LocmafTrackDefaults {
        track_id: CMAF_TRACK_ID,
        timescale,
        handler_type,
        has_edit_list: false,
        trex: LocmafTrexDefaults {
            default_sample_description_index: 1,
            default_sample_duration: 0,
            default_sample_size: 0,
            default_sample_flags: 0,
        },
        tenc,
    }
}

/// init segment の `moov` に載せる pssh を返す
///
/// `encryption` はライブ LOCMAF / cmaf を暗号化するときだけ `Some` になる
/// ([`live_encryption`])。暗号化しない cmaf / LOCMAF は pssh を載せない。
pub(super) fn live_encryption_pssh_boxes(encryption: Option<&LiveEncryption>) -> Vec<PsshBox> {
    encryption
        .map(|encryption| vec![encryption.pssh.clone()])
        .unwrap_or_default()
}

/// LOCMAF の track の in-group 参照状態を作る
///
/// 暗号化する track は `tenc` を再構成の既定値に載せる。delta header の復号に必要な
/// 情報を Object へ載せないため、track の既定値として受け渡す。
pub(super) fn new_locmaf_group_state(
    encryption: Option<&LiveEncryption>,
    timescale: u32,
    handler_type: [u8; 4],
) -> LocmafGroupState {
    let tenc = encryption.map(|encryption| encryption.tenc.clone());
    LocmafGroupState::new(locmaf_track_defaults(timescale, handler_type, tenc))
}

/// cmaf のカタログを確定して送信する
///
/// 手順は次のとおりである。
/// 1. 最初の sample entry と timescale から track ごとの init segment を作り、
///    [`CatalogContext`] の track へ設定する
/// 2. [`CatalogContext::json`] でカタログ JSON を組み立てる
/// 3. 起動時と同じく Group ID を払い出す
/// 4. 現在の送り先 (`catalog_publish_target` / `catalog_request_id`) へカタログを送る
///
/// 1〜3 の失敗はカタログを組めないまま続けても購読者が起動できないため、英語のエラーで
/// 終了する。4 の送出エラーは [`handle_catalog_publish_error`] と同じ 3 分類で扱う。
pub(super) async fn finalize_cmaf_catalog(
    state: &mut PublisherPipelineState<'_>,
) -> Result<LoopFlow> {
    // 1. init segment を作り、カタログの track へ設定する
    {
        let cmaf = state.cmaf.as_ref().ok_or_else(|| {
            Error::Other("deferred publishing state is not initialized".to_string())
        })?;
        let packaging = cmaf.packaging;
        if let Some(track) = cmaf.video.as_ref() {
            // 映像は最初のキーフレームを保持した時点で sample entry が決まっている
            let entry = track.sample_entry.as_ref().ok_or_else(|| {
                Error::Other(
                    "the video sample entry is not available; the first keyframe is missing"
                        .to_string(),
                )
            })?;
            let init_segment = cmaf_packaging::init_segment_with_pssh(
                entry,
                track.timescale,
                live_encryption_pssh_boxes(cmaf.encryption.as_ref()),
            )?;
            let video = state
                .catalog
                .context
                .video
                .as_mut()
                .ok_or_else(|| Error::Other("the catalog has no video track".to_string()))?;
            video.init_segment = Some(init_segment);
            if packaging == Packaging::Locmaf {
                *state.locmaf_group_state = Some(new_locmaf_group_state(
                    cmaf.encryption.as_ref(),
                    track.timescale,
                    *b"vide",
                ));
            }
        }
        if let Some(track) = cmaf.audio.as_ref() {
            let init_segment = cmaf_packaging::init_segment_with_pssh(
                &track.sample_entry,
                track.timescale,
                live_encryption_pssh_boxes(cmaf.encryption.as_ref()),
            )?;
            let audio = state
                .catalog
                .context
                .audio
                .as_mut()
                .ok_or_else(|| Error::Other("the catalog has no audio track".to_string()))?;
            audio.init_segment = Some(init_segment);
            if packaging == Packaging::Locmaf {
                *state.locmaf_audio_group_state = Some(new_locmaf_group_state(
                    cmaf.encryption.as_ref(),
                    track.timescale,
                    *b"soun",
                ));
            }
        }
    }
    // 2. その時点の cat_tokens と Event Message の設定でカタログ JSON を組み立てる
    let catalog_json = state.catalog.json_with_emsg_and_sap_timeline(
        &state.config.url.cat_tokens,
        catalog_emsg_params(state.config),
        state.config.sap_timeline,
    )?;
    // 3. 起動時と同じ規則で最初の Group ID を払い出す
    let catalog_group_id = group_id::allocate_initial_group_id()?;
    state
        .catalog
        .publication
        .confirm(catalog_group_id, catalog_json);
    tracing::info!(
        "Finalized the deferred catalog at group {catalog_group_id} (video_init={}, audio_init={})",
        state
            .catalog
            .context
            .video
            .as_ref()
            .is_some_and(|video| video.init_segment.is_some()),
        state
            .catalog
            .context
            .audio
            .as_ref()
            .is_some_and(|audio| audio.init_segment.is_some()),
    );
    // 4. その時点の送り先へ送る。確定前に request 単位移行で side session へ移っていても、
    // `catalog_sink` が現在の送り先を選ぶ
    let catalog_json = state
        .catalog
        .json()
        .ok_or_else(|| Error::Other("the CMAF catalog is not confirmed".to_string()))?;
    let result = republish_catalog_at_group(
        state.client,
        catalog_sink(
            state.client,
            state.catalog_publish_target.as_ref(),
            state.handle,
            state.data_plane,
            *state.catalog_request_id,
        ),
        state.handle,
        state.data_plane,
        *state.catalog_request_id,
        catalog_group_id,
        catalog_json,
        state.peer_subscriptions,
    )
    .await;
    let packaging = state
        .cmaf
        .as_ref()
        .map(|cmaf| cmaf.packaging)
        .unwrap_or(Packaging::Cmaf);
    state
        .catalog
        .publication
        .record_publish_result(packaging, catalog_group_id, &result);
    if result.delivered() {
        tracing::info!("The initial CMAF catalog was delivered");
    } else {
        // 全購読で Skip した場合は location を更新しない。Skip はエラーにせず、定期再送や
        // catalog の SUBSCRIBE 受理時の送り直しで初回送出の完了を待つ
        tracing::debug!(
            "The initial CMAF catalog was not delivered; waiting for a republish or a catalog subscription"
        );
    }
    handle_catalog_publish_error(state.client, state.session_ended, result.publish_error).await
}

/// カタログ公開後に、保持した cmaf の sample を track ごとに元の順序で送る
///
/// 映像は最初の sample がキーフレームなので、最初に公開する Group もキーフレームから始まる。
pub(super) async fn flush_cmaf_samples(state: &mut PublisherPipelineState<'_>) -> Result<LoopFlow> {
    let (video_samples, audio_samples) = {
        let cmaf = state
            .cmaf
            .as_mut()
            .ok_or_else(|| Error::Other("CMAF publishing state is not initialized".to_string()))?;
        (
            std::mem::take(&mut cmaf.buffer.video),
            std::mem::take(&mut cmaf.buffer.audio),
        )
    };

    if !video_samples.is_empty() {
        let frames: Vec<EncodedFrame> = video_samples
            .into_iter()
            .map(|sample| EncodedFrame {
                data: sample.data,
                is_keyframe: sample.keyframe,
                timestamp: sample.timestamp,
                video_config: sample.video_config,
            })
            .collect();
        let mut context = VideoInputContext {
            config: &mut *state.config,
            namespace: &mut *state.namespace,
            catalog: &mut *state.catalog,
            cmaf: &mut *state.cmaf,
            video_encoder: &mut *state.video_encoder,
            video_timescale: &mut *state.video_timescale,
            reencode_video_timescale: &mut *state.reencode_video_timescale,
            handle: &mut *state.handle,
            video_group_id: &mut *state.video_group_id,
            started_video_group_id: &mut *state.started_video_group_id,
            current_video_writer: &mut *state.current_video_writer,
            locmaf_group_state: &mut *state.locmaf_group_state,
            video_object_id: &mut *state.video_object_id,
            peer_subscriptions: &mut *state.peer_subscriptions,
            gop_tracker: &mut *state.gop_tracker,
            session_ended: &mut *state.session_ended,
            video_clock: &mut *state.video_clock,
            capture_residuals: &mut *state.capture_residuals,
            pending_video_timestamps: &mut *state.pending_video_timestamps,
            media_cache: &mut *state.media_cache,
            video_publish_target: &mut *state.video_publish_target,
            video_request_id: &mut *state.video_request_id,
            current_sap_timeline_writer: &mut *state.current_sap_timeline_writer,
            sap_timeline_publish_target: &mut *state.sap_timeline_publish_target,
            sap_timeline_request_id: &mut *state.sap_timeline_request_id,
            data_plane: &mut *state.data_plane,
            client: &mut *state.client,
        };
        let outcome = send_encoded_video_frames(&mut context, frames, Vec::new().into_iter()).await;
        if let LoopFlow::Break = handle_video_input_outcome(&mut context, outcome).await? {
            return Ok(LoopFlow::Break);
        }
    }

    for sample in audio_samples {
        let context = AudioDeliverContext {
            config: &mut *state.config,
            namespace: &mut *state.namespace,
            cmaf: &mut *state.cmaf,
            audio_config_sent: &mut *state.audio_config_sent,
            media_cache: &mut *state.media_cache,
            audio_publish_catch_up: &mut *state.audio_publish_catch_up,
            audio_publish_target: &mut *state.audio_publish_target,
            audio_request_id: &mut *state.audio_request_id,
            audio_group_id: &mut *state.audio_group_id,
            audio_frame_count: &mut *state.audio_frame_count,
            handle: &mut *state.handle,
            data_plane: &mut *state.data_plane,
            client: &mut *state.client,
            peer_subscriptions: &mut *state.peer_subscriptions,
            audio_timescale: &mut *state.audio_timescale,
            audio_config: &mut *state.audio_config,
            current_audio_writer: &mut *state.current_audio_writer,
            locmaf_audio_group_state: &mut *state.locmaf_audio_group_state,
            started_video_group_id: &mut *state.started_video_group_id,
            locmaf_audio_grouping: &mut *state.locmaf_audio_grouping,
            session_ended: &mut *state.session_ended,
        };
        let timestamp = sample.timestamp;
        let duration_us = sample.duration_us;
        let send_timestamp_us = i64::try_from(timestamp).unwrap_or(i64::MAX);
        let send_duration_us = i64::try_from(duration_us).unwrap_or(i64::MAX);
        let outcome = deliver_audio_chunk(
            context,
            sample.data,
            timestamp,
            send_timestamp_us,
            send_duration_us,
            false,
        )
        .await;
        match outcome {
            Ok(()) => {}
            Err(e) if is_transport_session_end(&e) => {
                tracing::info!("Session closed by transport");
                *state.session_ended = true;
                return Ok(LoopFlow::Break);
            }
            Err(e) if is_peer_stream_reset(&e) => {
                // 該当の音声 stream だけを捨て、次の Group から再開する。保持していた残りの
                // sample は同じ Group の途中になるため送らない
                *state.audio_group_id = group_id::next_group_id(*state.audio_group_id)?;
                *state.current_audio_writer = None;
                tracing::info!(
                    "Audio subgroup stream was reset by peer while flushing buffered CMAF samples; dropping the rest of the buffer"
                );
                break;
            }
            Err(e) => {
                close_on_message_error(state.client, &e).await;
                return Err(e);
            }
        }
    }

    if let Some(cmaf) = state.cmaf.as_mut() {
        cmaf.gate.clear_buffered();
    }
    tracing::info!("Flushed the buffered CMAF samples");
    Ok(LoopFlow::Continue)
}
