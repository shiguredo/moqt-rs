#![forbid(unsafe_code)]

//! moq-pub と moq-sub が共有する CENC の暗号化と復号
//!
//! ClearKey の鍵を表す [`crate::key::ClearKey`]、AES-128-CTR によるサンプルの暗号化と復号、
//! H.264 / H.265 / AV1 / VP9 のサンプルから subsample map を組み立てる処理、平文の
//! sample entry を `encv` / `enca` に置き換える処理を提供する。
//!
//! このクレートは std を前提とする。`shiguredo_moqt` 本体は no_std を維持するため、
//! 暗号処理はここに閉じ込める。

pub mod av1;
mod bit;
pub mod cenc;
pub mod error;
pub mod key;
pub mod mp4;
pub mod nal;
mod subsample;
pub mod vp9;
