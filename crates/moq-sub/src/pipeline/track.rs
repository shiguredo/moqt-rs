//! 復号状態と映像 / 音声 track の設定

use super::*;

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

/// カタログから取得したビデオトラック情報
pub(super) struct VideoTrackInfo {
    /// 購読に使う namespace
    ///
    /// draft-ietf-moq-msf-02 §5.2.2 (Track namespace) は track が宣言した namespace が
    /// catalog track の namespace を上書きすると定めるため、宣言があればそれを使う。
    pub(super) namespace: TrackNamespace,
    pub(super) track_name: String,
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
}

impl VideoTrackInfo {
    /// 復号して再生できるか
    pub(super) fn decodable(&self) -> bool {
        decryption_enabled(self.protected, self.decryption.as_deref())
    }
}

/// カタログから取得した音声トラック情報
pub(super) struct AudioTrackInfo {
    /// 購読に使う namespace (解決の規則は [`VideoTrackInfo::namespace`] と同じ)
    pub(super) namespace: TrackNamespace,
    pub(super) track_name: String,
    pub(super) codec: String,
    pub(super) samplerate: u32,
    pub(super) channel_config: String,
    /// 購読する track の packaging
    pub(super) packaging: MsfPackaging,
    /// CMAF Header (ftyp + moov) から作った track の情報 (loc packaging の track は `None`)
    pub(super) init: Option<Arc<CmafTrack>>,
    /// CENC で保護された track か (規則は [`VideoTrackInfo::protected`] と同じ)
    pub(super) protected: bool,
    /// 保護された track を復号して再生する設定 (規則は [`VideoTrackInfo::decryption`] と同じ)
    pub(super) decryption: Option<Arc<CencDecryption>>,
}

impl AudioTrackInfo {
    /// 復号して再生できるか
    pub(super) fn decodable(&self) -> bool {
        decryption_enabled(self.protected, self.decryption.as_deref())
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
        }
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
