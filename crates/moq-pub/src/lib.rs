#![forbid(unsafe_code)]

//! MOQT パブリッシャーの中核 (lib ターゲット)
//!
//! バイナリ (`main.rs`) と E2E テストの双方から使う。tracing の初期化、終了シグナルの
//! 待ち受け、tokio ランタイムの構築といったバイナリ固有の処理はここには置かない。
//!
//! 呼び出し側は [`cli::Config`] を組み立て、[`pipeline::run`] に
//! `tokio_metrics::TaskMonitor` と `tokio_utils::ShutdownMonitor` を渡して起動する。
//!
//! draft-ietf-moq-transport-23、draft-ietf-moq-loc-05、draft-ietf-moq-msf-02、
//! draft-ietf-moq-cmsf-02 に準拠し、draft-einarsson-moq-locmaf-02 の LOCMAF packaging にも準拠する。
//! 入力はカメラ / マイク、MP4 ファイル、MP4 の再エンコード、fMP4 (CMAF) ファイルの映像 /
//! 音声に対応する。

// 呼び出し側が設定を組み立ててパイプラインを起動するために公開する
pub mod cli;
pub mod error;
pub mod pipeline;

// パイプラインの内部実装
mod audio_capture;
mod capture;
mod catalog;
mod cmaf;
mod cmaf_packaging;
mod datagram_writer;
mod decoder;
mod drm;
mod encoder;
mod fake_audio_capture;
mod fake_capture;
mod group_id;
mod locmaf_packaging;
mod mp4;
mod stream_writer;
