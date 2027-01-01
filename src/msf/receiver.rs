//! MSF カタログの受信状態 (draft-ietf-moq-msf-02 §5 (Catalog))
//!
//! catalog track を SUBSCRIBE して受信した Object を、draft-ietf-moq-msf-02 §5 (Catalog) の
//! 配置規則で適用する状態を持つ。
//!
//! - 各 Group の最初の Object (Object ID 0) は独立した完全なカタログ (MUST)
//! - 同じ Group の以降の Object (Object ID >= 1) は delta update (MUST)
//! - 最新 Group の最初の Object より前の catalog update は無視する (MUST)
//!
//! 購読は Joining FETCH の代替として 2 経路でカタログを受信する
//! (draft-ietf-moq-transport-23 §3.5.1 (Dynamically Starting New Groups))。
//! 購読前に配られた分は FETCH 応答で、購読後に配られた分は SUBSCRIBE で届くため、
//! 同じ Location の Object が両方に現れうる。適用時に Location の重複と逆戻りを
//! 弾くことで、delta の二重適用を防ぐ。
//!
//! Sans I/O である。時刻も I/O も持たず、受信した Object を順に渡すだけで状態が進む。

use alloc::string::String;
use alloc::vec::Vec;

use crate::error::MessageError;
use crate::message::common::{Location, TrackNamespace};
use crate::msf::compression;
use crate::msf::{MsfCatalog, MsfCatalogDocument, MsfCatalogTracker, MsfCompression};
use crate::object_properties::ObjectProperties;

/// catalog track から受信した 1 Object
#[derive(Debug, Clone, PartialEq)]
pub struct MsfCatalogObject {
    /// Object の Location
    pub location: Location,
    /// デコードしたカタログドキュメント
    pub document: MsfCatalogDocument,
}

impl MsfCatalogObject {
    /// Object の payload を非圧縮のカタログとしてデコードする
    ///
    /// MSF_COMPRESSION Track Property がある場合は
    /// [`Self::decode_with_compression`] を使う。
    #[cfg(test)]
    pub fn decode(location: Location, payload: &[u8]) -> Result<Self, MessageError> {
        Self::decode_with_compression(location, payload, MsfCompression::None, "")
    }

    /// Object Properties の MSF_COMPRESSION に従って catalog Object をデコードする
    ///
    /// draft-ietf-moq-msf-02 §5.5 / §12.1.2: catalog の一部だけを圧縮する場合は、圧縮した
    /// Object に MSF_COMPRESSION Object Property を載せる。値 2 以上は未サポートとして
    /// エラーにする (payload を処理しない)。
    ///
    /// draft-ietf-moq-msf-02 §12.1: publisher は Track Property と Object Property の
    /// 両方を使ってはならない (MUST NOT)。両方に MSF_COMPRESSION がある場合は
    /// `MalformedTrack` を返す。
    ///
    /// `fragment` は catalog を取得した URI の `#` 以降全体 (`msf:` を含む) であり、
    /// 展開後の JSON に変数置換を適用するために使う
    /// (draft-ietf-moq-msf-02 §5.2.43 / §5.4)。fragment が無い場合は空文字列を渡す。
    /// fragment の値は percent-decode せず、未定義の変数参照は保持する。
    pub fn decode_with_object_properties(
        location: Location,
        payload: &[u8],
        properties_bytes: Option<&[u8]>,
        track_compression: Option<MsfCompression>,
        fragment: &str,
    ) -> Result<Self, MessageError> {
        let object_compression = match properties_bytes {
            Some(bytes) => {
                let (properties, _) = ObjectProperties::decode(bytes)?;
                properties
                    .msf_compression()
                    .map(MsfCompression::try_from)
                    .transpose()?
            }
            None => None,
        };
        let compression = compression::resolve(track_compression, object_compression)?;
        Self::decode_with_compression(location, payload, compression, fragment)
    }

    /// MSF_COMPRESSION property の値に従って catalog Object をデコードする
    ///
    /// draft-ietf-moq-msf-02 §5.5 / §12.1: Track Property が Gzip なら全 Object が
    /// 圧縮されている。呼び出し側が購読の Track Property から解決した値を渡す。
    ///
    /// `fragment` は catalog を取得した URI の `#` 以降全体 (`msf:` を含む) であり、
    /// 圧縮展開の後に変数置換を適用してから JSON を decode する
    /// (draft-ietf-moq-msf-02 §5.4 (Variable Substitution))。fragment が無い場合は
    /// 空文字列を渡す。fragment の値は percent-decode せず、未定義の変数参照は保持する。
    pub fn decode_with_compression(
        location: Location,
        payload: &[u8],
        compression: MsfCompression,
        fragment: &str,
    ) -> Result<Self, MessageError> {
        let document = MsfCatalogDocument::decode_with_variables(payload, compression, fragment)?;
        Ok(Self { location, document })
    }
}

/// catalog Object を適用した結果
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MsfCatalogApplyOutcome {
    /// 独立したカタログで置き換えた (Object ID 0)
    Replaced,
    /// delta update を適用した (Object ID >= 1)
    DeltaApplied,
    /// 規則に合わない、または適用済みのため適用しなかった。文字列は英語のログ用の理由
    Ignored(&'static str),
}

/// 受信した catalog Object を順に適用する状態
#[derive(Debug)]
pub struct MsfCatalogReceiver {
    /// catalog track の MOQT Track Namespace
    ///
    /// delta update の track object は add / remove / clone のいずれも namespace を省略できるため
    /// (§5.1.6 (Delta update) / §5.2.2 (Track namespace))、省略時の継承先として
    /// [`MsfCatalog::apply_delta`] へ渡す。v02 のカタログは namespace を `/` 区切りの JSON
    /// 文字列で表し、比較は §11.2 の写像後のバイト値で行う (draft-ietf-moq-msf-02)。
    catalog_namespace: TrackNamespace,
    /// 適用済みのカタログ
    catalog: Option<MsfCatalog>,
    /// 適用済みの最新 Group ID
    latest_group: Option<u64>,
    /// 最後に適用した Location (重複と逆戻りの検出に使う)
    last_applied: Option<Location>,
    /// 独立した Full catalog をまたいだ isComplete / isLive の履歴
    tracker: MsfCatalogTracker,
}

impl MsfCatalogReceiver {
    /// catalog track の namespace を受け取って空の状態を作る
    ///
    /// 継承先が不明な状態 (namespace を省略した delta を解決できない状態) を作らないため、
    /// 接続時に確定している catalog track の MOQT Track Namespace を必須で受け取る。
    pub fn new(catalog_namespace: TrackNamespace) -> Self {
        Self {
            catalog_namespace,
            catalog: None,
            latest_group: None,
            last_applied: None,
            tracker: MsfCatalogTracker::new(),
        }
    }

    /// 適用済みのカタログを返す
    pub fn catalog(&self) -> Option<&MsfCatalog> {
        self.catalog.as_ref()
    }

    /// 受信した 1 Object を適用する
    ///
    /// 適用しなかった場合は理由付きの [`MsfCatalogApplyOutcome::Ignored`] を返す。delta の適用に
    /// 失敗した場合 (属性の不変条件違反など) は `Err` を返し、カタログは変更しない
    /// (`MsfCatalog::apply_delta` が失敗時に変更を巻き戻すため)。
    ///
    /// 適用対象の [`MsfCatalogObject`] は所有権で受け取る。カタログ全体を複製せずに
    /// 状態へ移すためである。呼び出し側が複製済みの Object を持っている場合は、必要な範囲で
    /// 所有権を渡すこと。
    pub fn apply(
        &mut self,
        object: MsfCatalogObject,
    ) -> Result<MsfCatalogApplyOutcome, MessageError> {
        let location = object.location;
        // 最新 Group の最初の Object より前の catalog update は無視する
        // (draft-ietf-moq-msf-02 §5 (Catalog))
        if let Some(latest) = self.latest_group
            && location.group_id < latest
        {
            return Ok(MsfCatalogApplyOutcome::Ignored(
                "catalog object precedes the latest group",
            ));
        }
        // FETCH 応答と購読の両方に同じ Object が現れうる。location が前に戻る受信も
        // 含めて弾き、delta の二重適用を防ぐ
        if let Some(last) = self.last_applied
            && location <= last
        {
            return Ok(MsfCatalogApplyOutcome::Ignored(
                "duplicate or out-of-order catalog object",
            ));
        }
        match object.document {
            MsfCatalogDocument::Full(full) => {
                // 独立したカタログは各 Group の最初の Object (Object ID 0) だけ
                if location.object_id != 0 {
                    return Ok(MsfCatalogApplyOutcome::Ignored(
                        "independent catalog without the first object of a group",
                    ));
                }
                // namespace を省略した track は catalog track の namespace を継承するため、
                // 継承を解決した Full Track Name の一意性を適用前に検査する。
                full.validate_track_names(Some(&self.catalog_namespace))?;
                // 独立した Full catalog をまたいだ isComplete / isLive の履歴を検証する
                // (draft-ietf-moq-msf-02 §5.1.3 / §5.2.8)。失敗時は tracker と catalog の
                // どちらも変更しない。
                self.tracker.observe(&full, Some(&self.catalog_namespace))?;
                // 検証済みの Full catalog を複製せずにそのまま保持する
                self.catalog = Some(full);
                self.latest_group = Some(location.group_id);
                self.last_applied = Some(location);
                Ok(MsfCatalogApplyOutcome::Replaced)
            }
            MsfCatalogDocument::Delta(delta) => {
                // Object ID 0 は独立した完全なカタログでなければならない
                if location.object_id == 0 {
                    return Ok(MsfCatalogApplyOutcome::Ignored(
                        "delta at the first object of a group",
                    ));
                }
                if self.catalog.is_none() {
                    return Ok(MsfCatalogApplyOutcome::Ignored(
                        "delta without an independent catalog",
                    ));
                }
                // 直前の Group の delta は、その Group の独立したカタログにだけ適用できる
                if self.latest_group != Some(location.group_id) {
                    return Ok(MsfCatalogApplyOutcome::Ignored(
                        "delta from a group without its first object",
                    ));
                }
                // namespace を省略した remove / clone / add は catalog track の namespace を
                // 継承する (§5.2.2 の MUST)。継承先を渡さないと、namespace を宣言した track と
                // 省略した操作が一致せず、remove / clone は対象が見つからず失敗し、add は
                // 重複を検出できず同じ Full Track Name の track が二重に登録される
                // delta 適用とトラッカー履歴の更新を 1 つのトランザクションで行う。
                // 失敗時はカタログの変更が巻き戻り、トラッカーの履歴も変更されない。
                let catalog = self
                    .catalog
                    .as_mut()
                    .expect("catalog presence checked above");
                catalog.apply_delta_with_tracker(
                    &delta,
                    Some(&self.catalog_namespace),
                    &mut self.tracker,
                )?;
                self.last_applied = Some(location);
                Ok(MsfCatalogApplyOutcome::DeltaApplied)
            }
        }
    }
}

/// カタログが持つ track 名をログ用に並べた文字列を返す
pub fn track_names(catalog: &MsfCatalog) -> String {
    catalog
        .tracks
        .iter()
        .map(|track| track.name.as_str())
        .collect::<Vec<_>>()
        .join(", ")
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod compression_tests;
