#![forbid(unsafe_code)]

//! pbt クレートの共有ライブラリ
//!
//! integration test (`tests/` 配下の各ターゲット) から使う共通サンプラーを提供する。
//! テスト専用クレートのため公開 API としての安定性は保証しない。

pub mod common;
