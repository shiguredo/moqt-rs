// no_std 環境向けライブラリ
#![no_std]
#![forbid(unsafe_code)]

//! shiguredo_moqt: draft-ietf-moq-transport-23 に基づく sans I/O な MoQ ライブラリ
//!
//! I/O を持たない純粋なコーデック層と、1 本の MOQT Transport Session に閉じた
//! sans I/O なセッション状態機械を提供する。

extern crate alloc;

// インクリメンタルデコーダが共有する受信バッファ (クレート内部実装)
mod decode_buffer;

/// README のコード例を doctest で検証するためのフック
///
/// `docs/` ではなく `README.md` を rustdoc の doctest としてコンパイルする。
/// `no_run` フェンスはコンパイルのみ行われるため、コピーして動く例であることを CI で
/// 確認できる (実行はしない)。
#[cfg(doctest)]
#[doc = include_str!("../README.md")]
struct ReadmeDoctests;

// 概要と根拠は src/audio_clock.rs の //! ドキュメントに書く。ここに /// を置くと rustdoc が
// モジュール内の intra-doc link をクレート直下の名前空間で解決してしまう
pub mod audio_clock;
/// shiguredo_moqt: draft-ietf-moq-transport-23 に基づく sans I/O MoQ ライブラリ
///
/// WebTransport over HTTP/2 ・ WebTransport over HTTP/3 ・ QUIC 上で動作する前提で、
/// I/O を持たない純粋なコーデック層と、1 本の `MOQT Transport Session` に閉じた
/// sans I/O なセッション状態機械 [`session::core::Session`] を提供する。
/// [`session::core::Session`] は peer / endpoint 視点の protocol state を扱い、relay 全体の
/// routing / fan-out / cache / policy は対象外とする。
///
/// MOQT の認可トークン (C4M) のコーデック (draft-ietf-moq-c4m-02)
///
/// CBOR (RFC 8949) / COSE (RFC 9052) / CAT (CTA-5007-B) のトークンを
/// 発行・検証し、`moqt` クレームの認可判定と DPoP の束縛を扱う。
pub mod c4m;
pub mod decoder;
/// エラー型と終了コード定義 (draft-ietf-moq-transport-23 §16.12 (Error Codes))
pub mod error;
/// publish 済み Object の保持と FETCH 応答の計画 (draft-ietf-moq-transport-23 §3.2)
pub mod fetch_cache;
pub mod grease;
pub mod group_switch_gate;
/// KVP (Key-Value-Pair) の delta-key 骨格を集約する内部モジュール (外部公開しない)
pub(crate) mod kvp;
pub mod loc;
/// Low Overhead CMAF の Object codec と正規化再構成 (draft-einarsson-moq-locmaf-02)
pub mod locmaf;
/// メディア時刻を Unix epoch の壁時計へ換算する処理 (draft-ietf-moq-loc-05 §2.3.1.1)
pub mod media_clock;
pub mod message;
/// メッセージ パラメータ群 (draft-ietf-moq-transport-23 §9.19 (Control Message Parameters))
pub mod message_parameter;
/// MOQT URI (`moqt://`) のパース (draft-ietf-moq-transport-23 §6.1 (MOQT URI Scheme))
pub mod moqt_uri;
/// MOQT Streaming Format のカタログとタイムラインのコーデック (draft-ietf-moq-msf-02 / draft-ietf-moq-cmsf-02)
pub mod msf;
pub mod name;
pub mod object_properties;
/// SETUP 用の Setup Options (draft-ietf-moq-transport-23 §9.1 (SETUP))
pub mod parameter;
// 概要と根拠は src/pending_subgroup_buffer.rs の //! ドキュメントに書く。ここに /// を
// 置くと rustdoc がモジュール内の intra-doc link をクレート直下の名前空間で解決してしまう
pub mod pending_subgroup_buffer;
/// 音声の再生に関する処理 (時間圧縮・伸長、到着の揺らぎと実出力の先行量からの再生予算、鳴らす時刻の決定、A/V 同期)
pub mod playout;
/// Property の値の検証を Track / Object / LOC で共有する内部モジュール (外部公開しない)
pub(crate) mod property;
/// Property の許可スコープ (Track / Object) の表を集約する内部モジュール (外部公開しない)
pub(crate) mod property_scope;
pub mod session;
/// RFC 3986 の URI 検証を SETUP と MOQT URI で共有する内部モジュール (外部公開しない)
pub(crate) mod setup_uri;
pub mod stream;
pub mod subgroup_tracker;
/// トラック プロパティ群 (draft-ietf-moq-transport-23 §8.4 (Track and Object Properties))
pub mod track_properties;
/// 可変長整数 (Variable-Length Integer) のコーデック (draft-ietf-moq-transport-23 §8.1 (Variable-Length Integers))
pub mod varint;
// 概要と根拠は src/video_decode_order.rs の //! ドキュメントに書く。ここに /// を置くと
// rustdoc がモジュール内の intra-doc link をクレート直下の名前空間で解決してしまう
pub mod video_decode_order;
// 概要と根拠は src/video_object_reorder.rs の //! ドキュメントに書く。ここに /// を置くと
// rustdoc がモジュール内の intra-doc link をクレート直下の名前空間で解決してしまう
pub mod video_object_reorder;
