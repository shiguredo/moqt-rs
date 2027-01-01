//! 復号状態と映像 / 音声 track の設定

use super::*;

/// track の authInfo から解決した認可トークンの状態
///
/// draft-ietf-moq-msf-02 §5.2.42 (Authorization Info) / §11.5.1 (Discovering Authorization
/// Requirements) に従い、track ごとの認可要件と提示するトークンを表す。§11.5.3
/// (Presenting Authorization) は track に紐づくトークンを SUBSCRIBE / FETCH /
/// REQUEST_UPDATE へ MUST で付与することを定める。draft 由来であり将来の改版で変わる
/// 可能性がある。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum TrackAuthTokens {
    /// 通常の per-track 購読経路で明示するトークン (authInfo が無い場合は空)
    Explicit(Vec<AuthorizationToken>),
    /// authInfo はあるが、利用可能なトークンが無い
    Unavailable,
}

impl TrackAuthTokens {
    /// 要求で提示する認可トークンの指定へ変換する
    ///
    /// `--subscribe-tracks` モードでは既存 API の挙動 (URL 由来の `cat_tokens`) を維持する
    /// ため [`SubscribeAuthTokens::UrlTokens`] を返す。通常の per-track 購読経路では
    /// 明示トークンを使い、利用可能なトークンが無い場合は `None` を返す。
    pub(super) fn to_subscribe_auth(&self, subscribe_tracks: bool) -> Option<SubscribeAuthTokens> {
        if subscribe_tracks {
            Some(SubscribeAuthTokens::UrlTokens)
        } else {
            match self {
                Self::Explicit(tokens) => Some(SubscribeAuthTokens::Explicit(tokens.clone())),
                Self::Unavailable => None,
            }
        }
    }
}

/// CENC で保護された LOCMAF の track を復号する状態
///
/// `--clear-key` で渡された鍵と、CMAF Header の `tenc` の既定値を保持する。鍵は
/// [`ClearKey`] の `Debug` が伏せるため、この構造体の `Debug` にも鍵の値は現れない。
///
/// 復号に失敗した track は `failed` を立て、以後は録画だけを続ける。ログは最初の失敗の
/// 1 回だけ出し、同じ track の sample が届くたびに繰り返さない。状態は track ごとに 1 つ
/// 作り、同じ track を読むすべての受信経路 (subgroup stream、FETCH 応答) で共有する。
/// LOCMAF の Object は datagram では受け付けず破棄するため、datagram 経路とは共有しない。
#[derive(Debug)]
pub(super) struct CencDecryption {
    /// サンプルの復号に使う鍵
    pub(super) key: ClearKey,
    /// `tenc` の既定値 (scheme は `cenc`)
    pub(super) track: TrackEncryption,
    /// 復号に失敗したか
    pub(super) failed: std::sync::atomic::AtomicBool,
}

impl CencDecryption {
    /// 鍵と `tenc` の既定値から復号の状態を作る
    pub(super) fn new(key: ClearKey, track: TrackEncryption) -> Self {
        Self {
            key,
            track,
            failed: std::sync::atomic::AtomicBool::new(false),
        }
    }

    /// 復号に失敗したことを記録し、最初の呼び出しだけ `true` を返す
    pub(super) fn mark_failed(&self) -> bool {
        !self.failed.swap(true, Ordering::AcqRel)
    }

    /// 復号に失敗した track か
    pub(super) fn is_failed(&self) -> bool {
        self.failed.load(Ordering::Acquire)
    }

    /// 1 sample を復号してデコーダへ渡すデータを返す
    ///
    /// 録画には暗号化された sample をそのまま渡すため、復号したデータは新しい `Vec<u8>`
    /// として返し、[`LocmafSample`] は書き換えない。
    pub(super) fn decrypt(&self, sample: &LocmafSample) -> std::result::Result<Vec<u8>, String> {
        let info = sample.encryption_info.as_ref().ok_or_else(|| {
            "the protected sample does not carry the CENC per-sample encryption info".to_string()
        })?;
        let encryption = cenc_sample_encryption(info, &self.track)?;
        decrypt_sample(&self.key, &self.track, &encryption, &sample.data).map_err(|e| e.to_string())
    }
}

/// per-sample の暗号化情報を `moq-cenc` の型へ写す
///
/// `cenc` は per-sample IV を必須とし、sample ごとの KID は `tenc.default_KID` と同じで
/// なければならない。IV の長さは [`decrypt_sample`] が `tenc.default_per_sample_IV_size`
/// と照合するため、ここでは検査しない。
pub(super) fn cenc_sample_encryption(
    info: &SampleEncryptionInfo,
    track: &TrackEncryption,
) -> std::result::Result<CencSampleEncryption, String> {
    if info.kid.is_some_and(|kid| kid != track.kid) {
        return Err(
            "the sample uses a per-sample KID which differs from tenc.default_KID".to_string(),
        );
    }
    Ok(CencSampleEncryption {
        iv: info.iv.clone(),
        subsamples: info.subsamples.clone(),
    })
}

/// デコーダへ渡す sample のデータを返す
///
/// 保護されていない track (`decryption` が `None`) は `Ok(None)` を返し、呼び出し側は
/// sample のデータをそのままデコーダへ渡す。保護された sample は復号したデータを返す。
pub(super) fn decrypt_sample_for_decoder(
    decryption: Option<&CencDecryption>,
    sample: &LocmafSample,
) -> std::result::Result<Option<Vec<u8>>, String> {
    let Some(decryption) = decryption else {
        return Ok(None);
    };
    decryption.decrypt(sample).map(Some)
}

/// 復号に失敗した track を記録し、最初の失敗だけログに残す
///
/// 失敗した track は以後の sample を復号せず、録画だけを続ける。同じ track の sample が
/// 届くたびに警告するとログが埋まるため、[`CencDecryption::mark_failed`] で 1 回に絞る。
pub(super) fn log_decryption_failure(
    decryption: Option<&CencDecryption>,
    kind: &str,
    reason: &str,
) {
    if let Some(decryption) = decryption
        && decryption.mark_failed()
    {
        tracing::warn!(
            "Failed to decrypt a protected {kind} sample; recording without playback: {reason}"
        );
    }
}

/// 保護された track を復号して再生できるかを返す
///
/// 保護されていない track はそのまま再生する。保護された track は鍵があり `cenc` で
/// 復号できるときだけ再生する。復号に失敗した track は以後の sample を復号しないため
/// 再生しない ([`CencDecryption::is_failed`] を参照)。
pub(super) fn decryption_enabled(protected: bool, decryption: Option<&CencDecryption>) -> bool {
    !protected || decryption.is_some_and(|decryption| !decryption.is_failed())
}

/// SUBSCRIBE_OK の Track Property から取得する cmaf の初期化データ
///
/// draft-ietf-moq-cmsf-02 §3.1 (Initialization data): cmaf の track は `initRef` で
/// `track-property` を指すことができ、video role は VIDEO_CONFIG (0x0D)、audio role は
/// AUDIO_CONFIG (0x0F) の Track Property の値として CMAF Header (ftyp + moov) が届く。
/// カタログの時点では CMAF Header が無いため、購読の確立後に解決する。
#[derive(Clone)]
pub(super) struct DeferredCmafInit {
    /// 取得する Track Property の type
    pub(super) property_type: u64,
    /// 保護の判定に使うカタログの元 track
    pub(super) track: MsfTrack,
}

/// カタログから取得したビデオトラック情報
#[derive(Clone)]
pub(super) struct VideoTrackInfo {
    /// 購読に使う namespace
    ///
    /// draft-ietf-moq-msf-02 §5.2.2 (Track namespace) は track が宣言した namespace が
    /// catalog track の namespace を上書きすると定めるため、宣言があればそれを使う。
    pub(super) namespace: TrackNamespace,
    pub(super) track_name: String,
    /// track の authInfo から解決した認可トークンの状態
    ///
    /// 通常の per-track 購読経路では [`TrackAuthTokens::Explicit`] のトークン集合を明示し、
    /// 空の集合なら URL 由来の `cat_tokens` をこの track の要求へ自動付与させない。
    /// `--subscribe-tracks` モードはこの値を認可判定に使わず、既存 API の挙動を維持する。
    pub(super) auth_tokens: TrackAuthTokens,
    pub(super) codec: String,
    pub(super) width: u32,
    pub(super) height: u32,
    pub(super) fps: f64,
    /// loc / cmaf packaging の Object を MOQT Stream へ割り当てるモード
    ///
    /// draft-ietf-moq-msf-02 §4.1.1 (LOC to MOQT Stream mapping) / §5.2.5 (Packaging
    /// metadata): `packagingMetadata` の `streamMapping` で通知される。キーが無い場合は
    /// `group` である。
    pub(super) stream_mapping: StreamMapping,
    /// 購読する track の packaging
    pub(super) packaging: MsfPackaging,
    /// CMAF Header (ftyp + moov) から作った track の情報 (loc packaging の track は `None`)
    ///
    /// locmaf は Object payload の再構成に、cmaf は Object payload の分割と検査に使う。
    ///
    /// 保護された track は復号できる場合だけ再生するが、CENC の per-sample 情報を保持した
    /// まま録画するためここに残る。
    pub(super) init: Option<Arc<CmafTrack>>,
    /// CENC で保護された track か
    ///
    /// カタログの `contentProtectionRefIDs` と CMAF Header の `tenc` の両方が保護を示す
    /// 場合だけ `true` になる (draft-ietf-moq-cmsf-02 §5.2.2 / §5.3)。録画の形式
    /// (fragmented MP4) の決定と、復号して再生するかの判定に使う。
    pub(super) protected: bool,
    /// 保護された track を復号して再生する設定
    ///
    /// 鍵があり、`cenc` で、`tenc.default_KID` に対応する鍵が渡されている場合だけ `Some`
    /// になる。`None` の保護された track は購読と録画だけを行う。
    pub(super) decryption: Option<Arc<CencDecryption>>,
    /// Track Property から CMAF Header を取得する予定 (track-property の cmaf だけ `Some`)
    ///
    /// `Some` の間は `init` / `protected` / `decryption` が未確定であり、購読の確定後に
    /// Track Property から解決してこの field を `None` にする。未解決の値を平文として
    /// 扱わないこと。
    pub(super) deferred_init: Option<DeferredCmafInit>,
    /// handoff で Track Properties が変わったときに CMAF Header を解決し直すための予定
    ///
    /// `deferred_init` は最初の解決で `None` になるため、引き継ぎ後の Track Properties から
    /// 新しい CMAF Header を解決するには元の予定を保持しておく必要がある。catalog の
    /// track-property を指す track だけ `Some` になる。
    pub(super) reinit_deferred_init: Option<DeferredCmafInit>,
}

impl VideoTrackInfo {
    /// 復号して再生できるか
    pub(super) fn decodable(&self) -> bool {
        self.deferred_init.is_none()
            && decryption_enabled(self.protected, self.decryption.as_deref())
    }
}

/// カタログから取得した音声トラック情報
#[derive(Clone)]
pub(super) struct AudioTrackInfo {
    /// 購読に使う namespace (解決の規則は [`VideoTrackInfo::namespace`] と同じ)
    pub(super) namespace: TrackNamespace,
    pub(super) track_name: String,
    /// track の authInfo から解決した認可トークンの状態
    ///
    /// 通常の per-track 購読経路では [`TrackAuthTokens::Explicit`] のトークン集合を明示し、
    /// 空の集合なら URL 由来の `cat_tokens` をこの track の要求へ自動付与させない。
    /// `--subscribe-tracks` モードはこの値を認可判定に使わず、既存 API の挙動を維持する。
    pub(super) auth_tokens: TrackAuthTokens,
    pub(super) codec: String,
    pub(super) samplerate: u32,
    pub(super) channel_config: String,
    /// 購読する track の packaging
    pub(super) packaging: MsfPackaging,
    /// 音声トラックの stream mapping
    ///
    /// draft-ietf-moq-cmsf-02 §3.5 (Stream mapping): cmaf の音声 track は `group` / `object`
    /// を取る。キーが無い場合は `group` である。`object` では 1 Object が Object ID と等しい
    /// Subgroup ID の独立した Subgroup で届くため、購読で 1 つの並べ替え状態へ流す。
    pub(super) stream_mapping: StreamMapping,
    /// CMAF Header (ftyp + moov) から作った track の情報 (loc packaging の track は `None`)
    pub(super) init: Option<Arc<CmafTrack>>,
    /// CENC で保護された track か (規則は [`VideoTrackInfo::protected`] と同じ)
    pub(super) protected: bool,
    /// 保護された track を復号して再生する設定 (規則は [`VideoTrackInfo::decryption`] と同じ)
    pub(super) decryption: Option<Arc<CencDecryption>>,
    /// Track Property から CMAF Header を取得する予定 (track-property の cmaf だけ `Some`)
    pub(super) deferred_init: Option<DeferredCmafInit>,
    /// handoff で Track Properties が変わったときに CMAF Header を解決し直すための予定
    ///
    /// `deferred_init` は最初の解決で `None` になるため、引き継ぎ後の Track Properties から
    /// 新しい CMAF Header を解決するには元の予定を保持しておく必要がある。catalog の
    /// track-property を指す track だけ `Some` になる。
    pub(super) reinit_deferred_init: Option<DeferredCmafInit>,
}

impl AudioTrackInfo {
    /// 復号して再生できるか
    pub(super) fn decodable(&self) -> bool {
        self.deferred_init.is_none()
            && decryption_enabled(self.protected, self.decryption.as_deref())
    }
}

/// カタログから選んだ SAP Type timeline track の情報
///
/// draft-ietf-moq-cmsf-02 §3.8 (Event Timelines) / §3.8.1 (SAP Type timeline): SAP Type
/// timeline は `packaging` が `eventtimeline`、`eventType` が
/// [`CMSF_SAP_TYPE_EVENT_TYPE`] の Event Timeline track であり、`depends` に対象の media
/// track 名をちょうど 1 要素持つ。選んだ映像 track に対応する timeline がある場合だけ購読する。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct SapTimelineInfo {
    /// 購読に使う namespace (解決の規則は [`VideoTrackInfo::namespace`] と同じ)
    pub(super) namespace: TrackNamespace,
    /// track 名
    pub(super) track_name: String,
    /// track の authInfo から解決した認可トークンの状態
    ///
    /// 通常の per-track 購読経路では [`TrackAuthTokens::Explicit`] のトークン集合を明示し、
    /// 空の集合なら URL 由来の `cat_tokens` をこの track の要求へ自動付与させない。
    /// `--subscribe-tracks` モードはこの値を認可判定に使わず、既存 API の挙動を維持する。
    pub(super) auth_tokens: TrackAuthTokens,
}

/// SAP Type timeline track の受信状態
///
/// Event Timeline Object の payload を `MSF_COMPRESSION` Track / Object Property に従って decode し、
/// [`CmsfSapTypeTimeline::apply_object`] で record を適用する。timeline Object 自身の
/// Location (購読している timeline track の Group ID / Object ID) を使うため、複数の
/// Subgroup stream が並行に届いても重複・逆順を判定できる。共有状態として
/// `Arc<Mutex<...>>` で stream task と main ループへ配る。
///
/// 適用は await をまたがない短い同期処理であり、stream task ごとに別の状態を持つと
/// timeline Object の到着順と適用順がずれるため、チャネルではなく `std::sync::Mutex` で
/// 保護する。ロックは decode と record の適用の間だけ保持する。
///
/// 現在は record の保持とログまでを行い、再生には使わない。
#[derive(Debug, Default)]
pub(super) struct SapTimelineState {
    /// SAP timeline track の `MSF_COMPRESSION` (Track Property が無い場合は非圧縮)
    compression: Option<MsfCompression>,
    /// 受信して適用した SAP Type timeline の状態
    timeline: CmsfSapTypeTimeline,
}

impl SapTimelineState {
    /// 空の受信状態を作る
    pub(super) fn new() -> Self {
        Self::default()
    }

    /// Track Property から解決した圧縮方式を設定する
    ///
    /// 移行先で張り直した購読の Track Property が変わった場合に更新する。未設定 (`None`) は
    /// `MSF_COMPRESSION` が無いことを表し、非圧縮として扱う。
    pub(super) fn set_compression(&mut self, compression: Option<MsfCompression>) {
        self.compression = compression;
    }

    /// 1 つの timeline Object を decode して現在の状態へ適用する
    ///
    /// `location` は timeline track 自身の Group ID / Object ID である。Object の payload を
    /// Track Property と Object Property の `MSF_COMPRESSION` から解決した圧縮方式で decode し、
    /// [`CmsfSapTypeTimeline::apply_object`] へ渡す。
    /// draft-ietf-moq-msf-02 §12.1.2 (MSF_COMPRESSION Object Property): 購読側は Object ごとに
    /// この property を確認し、未サポート値ならその Object の payload を処理してはならない。
    /// Track と Object の両方に property がある場合は §12.1 の MUST NOT に反するため
    /// `MalformedTrack` を返す。
    /// Object ID 0 は independent timeline、1 以上は incremental update として扱われる。
    /// 古い Group、重複、逆順の Object は `Ignored` として返る。
    /// 最初の Object が Object ID 0 でない場合 (Group の途中参加など) は、既存の record が
    /// 無ければ library の `apply_object` が incremental update として適用する。
    pub(super) fn apply_object(
        &mut self,
        location: Location,
        payload: &[u8],
        properties_bytes: Option<&[u8]>,
    ) -> Result<CmsfSapTypeTimelineOutcome> {
        // draft-ietf-moq-msf-02 §12.1.2 (MSF_COMPRESSION Object Property): Object Property の
        // 値は Object ごとに変わり得るため、Track Property と合わせて毎回解決する。
        let object_compression = match properties_bytes {
            Some(bytes) => {
                let (properties, _) =
                    shiguredo_moqt::object_properties::ObjectProperties::decode(bytes)?;
                properties
                    .msf_compression()
                    .map(MsfCompression::try_from)
                    .transpose()?
            }
            None => None,
        };
        let compression =
            shiguredo_moqt::msf::compression::resolve(self.compression, object_compression)?;
        let timeline = decode_event_timeline(payload, compression)?;
        Ok(self.timeline.apply_object(location, &timeline)?)
    }

    /// 現在保持している SAP record 列を Location 順で返す
    pub(super) fn records(&self) -> &[CmsfSapTypeRecord] {
        self.timeline.records()
    }
}

/// 購読した media track の packaging と CMAF Header の情報
///
/// LOC packaging の track は Properties から時刻と codec 設定を得る。locmaf / cmaf の
/// track は CMAF Header から得た track の情報と、対応外になったことを共有する状態を持つ。
/// stream task、FETCH 応答、datagram 受信タスク、side session へ同じ値を clone して配る。
#[derive(Debug, Clone)]
pub(super) struct MediaTrackSetup {
    /// 購読する track の packaging
    pub(super) packaging: MsfPackaging,
    /// CMAF Header (ftyp + moov) から作った track の情報 (loc packaging の track は `None`)
    pub(super) init: Option<Arc<CmafTrack>>,
    /// track が対応外になったことを共有する状態
    ///
    /// locmaf / cmaf の track だけが持つ。0 でない composition time offset (B フレーム) を
    /// 検出した track を対応外にし、英語のエラーと録画器への通知を 1 回に絞る。
    pub(super) unsupported: Option<Arc<crate::locmaf::LocmafUnsupportedTrack>>,
    /// cmaf の prft が伝える media time と壁時計の対応を track ごとに共有する状態
    ///
    /// cmaf packaging の track だけが持つ。映像は Group ごとに別の stream task が並行に
    /// 動き、音声は subgroup stream と datagram の両方から届くため、同じインスタンスを
    /// すべての受信経路へ配る。
    pub(super) prft: Option<Arc<CmafPrftState>>,
    /// 保護された track を復号する状態 (復号して再生できるときだけ `Some`)
    ///
    /// 映像は Group ごとに別の stream task が並行に動き、音声は subgroup stream と
    /// datagram の両方から届くため、同じインスタンスをすべての受信経路へ配る。復号に
    /// 失敗したことはこの状態が共有する。
    pub(super) decryption: Option<Arc<CencDecryption>>,
    /// SUBSCRIBE_OK の Track Property 0x0D で運ばれた LOC の Video Config
    ///
    /// Object Property に Video Config が無い場合のフォールバックに使う。Shaka Player は
    /// Object Property と Track Property の両方を読み、Object Property を優先する
    /// (draft-ietf-moq-msf-02 §12.2 (Initialization Data))。
    pub(super) track_video_config: Option<Vec<u8>>,
    /// cmaf 音声の `streamMapping=object` の並べ替え状態 (購読で 1 つ共有する)
    ///
    /// `object` の音声 Object は複数の Subgroup stream で届くため、Group 内の到着順を
    /// Object ID 順に並べ替える状態を購読で 1 つ持つ。`group` モードでは `None`。
    pub(super) audio_object_mode: Option<Arc<AudioObjectMode>>,
}

impl MediaTrackSetup {
    /// 購読する track の情報から作る
    ///
    /// 対応外の状態は locmaf / cmaf の track にだけ作る。loc packaging の track は
    /// composition time offset を Object の Properties から読まないため、対応外にならない。
    pub(super) fn new(
        packaging: MsfPackaging,
        init: Option<Arc<CmafTrack>>,
        decryption: Option<Arc<CencDecryption>>,
    ) -> Self {
        let unsupported = matches!(packaging, MsfPackaging::Locmaf | MsfPackaging::Cmaf)
            .then(|| Arc::new(crate::locmaf::LocmafUnsupportedTrack::new()));
        // prft を持つのは cmaf の Object だけである。LOCMAF の sample はメディア時刻であり、
        // 入力由来の prft を壁時計として解釈しない
        let prft = matches!(packaging, MsfPackaging::Cmaf).then(|| Arc::new(CmafPrftState::new()));
        Self {
            packaging,
            init,
            unsupported,
            prft,
            decryption,
            track_video_config: None,
            audio_object_mode: None,
        }
    }

    /// cmaf 音声の object モードを有効にする
    pub(super) fn with_audio_object_mode(mut self, enabled: bool) -> Self {
        self.audio_object_mode = enabled.then(|| Arc::new(AudioObjectMode::new()));
        self
    }

    /// cmaf 音声の object モードか
    pub(super) fn is_audio_object_mode(&self) -> bool {
        self.audio_object_mode.is_some()
    }

    /// cmaf 音声の object モードの並べ替え状態 (object モードのときだけ `Some`)
    pub(super) fn audio_object_mode(&self) -> Option<&Arc<AudioObjectMode>> {
        self.audio_object_mode.as_ref()
    }

    /// LOCMAF packaging か
    pub(super) fn is_locmaf(&self) -> bool {
        matches!(self.packaging, MsfPackaging::Locmaf)
    }

    /// cmaf packaging か
    pub(super) fn is_cmaf(&self) -> bool {
        matches!(self.packaging, MsfPackaging::Cmaf)
    }

    /// CMAF Header から作った track の情報を返す (locmaf / cmaf のときだけ `Some`)
    pub(super) fn init(&self) -> Option<&Arc<CmafTrack>> {
        self.init.as_ref()
    }

    /// cmaf の prft の対応を共有する状態を返す (cmaf packaging のときだけ `Some`)
    pub(super) fn prft(&self) -> Option<&Arc<CmafPrftState>> {
        self.prft.as_ref()
    }

    /// 保護された track を復号する状態を返す (復号して再生できるときだけ `Some`)
    pub(super) fn decryption(&self) -> Option<&CencDecryption> {
        self.decryption.as_deref()
    }

    /// Track Property で運ばれた LOC の Video Config を返す
    pub(super) fn track_video_config(&self) -> Option<&[u8]> {
        self.track_video_config.as_deref()
    }

    /// 映像を復号して再生できるか
    ///
    /// 保護されていない track はそのまま再生する。保護された track は鍵があり `cenc` で
    /// 復号できるときだけ再生する。復号に失敗した track は以後の sample を復号しないため
    /// 再生しない ([`CencDecryption::is_failed`] を参照)。
    pub(super) fn video_decoding_enabled(&self) -> bool {
        let protected = self.init.as_ref().is_some_and(|track| track.is_protected());
        decryption_enabled(protected, self.decryption.as_deref())
    }
}
