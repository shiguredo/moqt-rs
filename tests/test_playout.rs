//! playout モジュールの単体テスト
//!
//! 本ファイルには integration test 共有の import / helper を置き、
//! 実際の公開 API 検証は `test_playout/` 配下の責務別サブモジュールへ分割する。

#[path = "test_playout/buffer.rs"]
mod buffer;
#[path = "test_playout/catch_up.rs"]
mod catch_up;
#[path = "test_playout/expansion.rs"]
mod expansion;
#[path = "test_playout/gap.rs"]
mod gap;
#[path = "test_playout/jitter_estimator.rs"]
mod jitter_estimator;
#[path = "test_playout/output_sync.rs"]
mod output_sync;
#[path = "test_playout/publish_catch_up.rs"]
mod publish_catch_up;
#[path = "test_playout/render_position.rs"]
mod render_position;
#[path = "test_playout/resample.rs"]
mod resample;
#[path = "test_playout/reservation_order.rs"]
mod reservation_order;
#[path = "test_playout/scheduler.rs"]
mod scheduler;
#[path = "test_playout/splice_fade.rs"]
mod splice_fade;
#[path = "test_playout/stretch.rs"]
mod stretch;
#[path = "test_playout/timeline.rs"]
mod timeline;
#[path = "test_playout/timing.rs"]
mod timing;
