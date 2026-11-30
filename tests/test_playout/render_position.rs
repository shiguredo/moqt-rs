//! render_position の単体テスト
//!
//! 描画の記録の規則 (実音の基準、補間を延ばす条件、媒体時刻を持たない描画、区間のまとめ方、
//! 取り出しと初期化) は、サンプルごとのモデルと比べる PBT
//! (`pbt/tests/prop_playout/render_position.rs`) と、出力時計の位置の照会と組み合わせる PBT
//! (`pbt/tests/prop_playout/output_sync.rs`) で検証する。PBT で表せない境界は無いため、
//! 単体テストは置かない。
