//! `MsfCatalog::apply_delta` の PBT
//!
//! draft-ietf-moq-msf-02 §5.1.6 (Delta update): 操作は配列順に適用される。
//! 任意のカタログに対して「一意な名前の add」→「同じ名前の remove」を適用すると、
//! トラック集合が元に戻る (add / remove が可逆) ことを検証する。

use pbt::common::test_runner;
use shiguredo_moqt::msf::{
    MsfCatalog, MsfCloneTrack, MsfDeltaOperation, MsfDeltaUpdate, MsfPackaging, MsfRemoveTrack,
    MsfTrack, MsfUpdateTrack,
};

/// ユニークな名前を持つ Full カタログを生成する
fn sample_catalog(ctx: &mut noprop::TestCaseContext) -> MsfCatalog {
    let count = noprop::sample_usize_in(ctx, 0..=3);
    let mut catalog = MsfCatalog::new();
    for index in 0..count {
        catalog.tracks.push(MsfTrack::new(
            format!("init-{index}"),
            MsfPackaging::Loc,
            true,
        ));
    }
    catalog
}

/// トラック集合を名前で比較できる形に正規化する
fn sorted_names(catalog: &MsfCatalog) -> Vec<String> {
    let mut names: Vec<String> = catalog.tracks.iter().map(|t| t.name.clone()).collect();
    names.sort();
    names
}

/// add したトラックは直後に remove すると元のトラック集合に戻る
#[test]
fn add_then_remove_restores_tracks() -> noprop::TestResult {
    let mut runner = test_runner()?;
    runner.run(256, |ctx| {
        let initial = sample_catalog(ctx);
        let mut catalog = initial.clone();

        // 初期カタログと衝突しない名前を使う (valid-by-construction)
        let name = format!("added-{}", noprop::sample_u64(ctx));
        let added = MsfTrack::new(name.clone(), MsfPackaging::Loc, true);

        let add = MsfDeltaUpdate {
            generated_at: 1,
            operations: vec![MsfDeltaOperation::Add {
                tracks: vec![added],
            }],
        };
        catalog
            .apply_delta(&add, None)
            .expect("一意な名前の add は成功する");
        assert!(
            catalog.tracks.iter().any(|t| t.name == name),
            "add したトラックが存在すること"
        );

        let remove = MsfDeltaUpdate {
            generated_at: 1,
            operations: vec![MsfDeltaOperation::Remove {
                tracks: vec![MsfRemoveTrack::new(name.clone())],
            }],
        };
        catalog
            .apply_delta(&remove, None)
            .expect("直前に追加した名前の remove は成功する");

        assert_eq!(
            sorted_names(&catalog),
            sorted_names(&initial),
            "add → remove でトラック集合が元に戻ること"
        );
        Ok(())
    })?;
    Ok(())
}

/// 同じ delta 内で追加した 2 件目のトラックを remove できること
///
/// 1 回の `apply_delta` の中で索引を更新しながら 2 件を追加し、その後ろのトラックを
/// 削除する。索引の rank 計算が追加分も含めて正しくなければ、削除対象がずれる。
#[test]
fn add_two_then_remove_second_in_same_delta() -> noprop::TestResult {
    let mut runner = test_runner()?;
    runner.run(256, |ctx| {
        let initial = sample_catalog(ctx);
        let mut catalog = initial.clone();
        let suffix = noprop::sample_u64(ctx);
        let first_name = format!("added-first-{suffix}");
        let second_name = format!("added-second-{suffix}");
        let mut second = MsfTrack::new(second_name.clone(), MsfPackaging::Loc, true);
        second.label = Some("second".to_string());
        let delta = MsfDeltaUpdate {
            generated_at: 1,
            operations: vec![
                MsfDeltaOperation::Add {
                    tracks: vec![
                        MsfTrack::new(first_name.clone(), MsfPackaging::Loc, true),
                        second,
                    ],
                },
                MsfDeltaOperation::Remove {
                    tracks: vec![MsfRemoveTrack::new(second_name.clone())],
                },
            ],
        };
        catalog
            .apply_delta(&delta, None)
            .expect("同一 delta 内の add と remove は成功する");
        assert!(
            !catalog.tracks.iter().any(|t| t.name == second_name),
            "2 件目の追加トラックが削除されること"
        );
        assert!(
            catalog.tracks.iter().any(|t| t.name == first_name),
            "1 件目の追加トラックは残ること"
        );
        assert_eq!(
            catalog.tracks.len(),
            initial.tracks.len() + 1,
            "初期トラックと 1 件目の追加トラックが残ること"
        );
        let removed = catalog
            .removed_tracks
            .values()
            .next()
            .expect("削除履歴が存在すること");
        assert_eq!(
            removed.name, second_name,
            "履歴のキーと値が削除したトラックで一致すること"
        );
        Ok(())
    })?;
    Ok(())
}

/// モデル上の track (名前・label・isLive のみを追跡する)
#[derive(Clone, Debug, PartialEq)]
struct ModelTrack {
    /// Full Track Name のうち Track Name 部分
    name: String,
    /// label 属性
    label: Option<String>,
    /// isLive 属性
    is_live: bool,
}

/// カタログの live な track をモデル表現へ写す
fn catalog_model(catalog: &MsfCatalog) -> Vec<ModelTrack> {
    catalog
        .tracks
        .iter()
        .map(|track| ModelTrack {
            name: track.name.clone(),
            label: track.label.clone(),
            is_live: track.is_live,
        })
        .collect()
}

/// 削除履歴を名前順のモデル表現へ写す
fn removed_model(catalog: &MsfCatalog) -> Vec<ModelTrack> {
    let mut removed: Vec<ModelTrack> = catalog
        .removed_tracks
        .values()
        .map(|track| ModelTrack {
            name: track.name.clone(),
            label: track.label.clone(),
            is_live: track.is_live,
        })
        .collect();
    removed.sort_by(|left, right| left.name.cmp(&right.name));
    removed
}

/// 任意の add / clone / remove / update 列が単純なモデルと一致すること
///
/// 生成する操作はすべて名前が一意で、親が存在し、isLive の逆行を起こさない
/// valid-by-construction なものにする。そのうえで、適用後の live track の順序・属性と
/// 削除履歴が、Vec による単純なモデルの適用結果と一致することを検証する。
/// 索引 (TrackIndex) の更新、clone / update の継承、削除履歴の記録をまとめて確認する。
#[test]
fn delta_operation_sequence_matches_model() -> noprop::TestResult {
    let mut runner = test_runner()?;
    runner.run(128, |ctx| {
        let initial_count = noprop::sample_usize_in(ctx, 0..=3);
        let mut catalog = MsfCatalog::new();
        let mut model: Vec<ModelTrack> = Vec::new();
        for index in 0..initial_count {
            let name = format!("init-{index}");
            let label = if noprop::sample_bool(ctx) {
                Some(format!("init-label-{index}"))
            } else {
                None
            };
            let mut track = MsfTrack::new(name.clone(), MsfPackaging::Loc, true);
            track.label = label.clone();
            catalog.tracks.push(track);
            model.push(ModelTrack {
                name,
                label,
                is_live: true,
            });
        }
        let mut removed: Vec<ModelTrack> = Vec::new();
        let mut next_id = 0_u64;
        let step_count = noprop::sample_usize_in(ctx, 1..=12);
        for _ in 0..step_count {
            match noprop::sample_usize_in(ctx, 0..=3) {
                // add: 一意な名前の track を追加する
                0 => {
                    let name = format!("add-{next_id}");
                    let label = if noprop::sample_bool(ctx) {
                        Some(format!("add-label-{next_id}"))
                    } else {
                        None
                    };
                    next_id += 1;
                    let mut track = MsfTrack::new(name.clone(), MsfPackaging::Loc, true);
                    track.label = label.clone();
                    let delta = MsfDeltaUpdate {
                        generated_at: next_id,
                        operations: vec![MsfDeltaOperation::Add {
                            tracks: vec![track],
                        }],
                    };
                    catalog
                        .apply_delta(&delta, None)
                        .expect("一意な名前の add は成功すること");
                    model.push(ModelTrack {
                        name,
                        label,
                        is_live: true,
                    });
                }
                // clone: 親の属性を継承し、必要なら label だけ上書きする
                1 => {
                    if model.is_empty() {
                        continue;
                    }
                    let parent = model[noprop::sample_usize_in(ctx, 0..model.len())].clone();
                    let name = format!("clone-{next_id}");
                    let label = if noprop::sample_bool(ctx) {
                        Some(format!("clone-label-{next_id}"))
                    } else {
                        None
                    };
                    next_id += 1;
                    let mut clone = MsfCloneTrack::new(name.clone(), parent.name.clone());
                    clone.label = label.clone();
                    let delta = MsfDeltaUpdate {
                        generated_at: next_id,
                        operations: vec![MsfDeltaOperation::Clone {
                            tracks: vec![clone],
                        }],
                    };
                    catalog
                        .apply_delta(&delta, None)
                        .expect("存在する親の clone は成功すること");
                    model.push(ModelTrack {
                        name,
                        label: label.or(parent.label),
                        is_live: parent.is_live,
                    });
                }
                // update: 既存 track の label を上書きする
                2 => {
                    if model.is_empty() {
                        continue;
                    }
                    let index = noprop::sample_usize_in(ctx, 0..model.len());
                    let parent = model[index].clone();
                    let label = if noprop::sample_bool(ctx) {
                        Some(format!("update-label-{next_id}"))
                    } else {
                        None
                    };
                    next_id += 1;
                    let mut update = MsfCloneTrack::new(parent.name.clone(), parent.name.clone());
                    update.label = label.clone();
                    let delta = MsfDeltaUpdate {
                        generated_at: next_id,
                        operations: vec![MsfDeltaOperation::Update {
                            tracks: vec![MsfUpdateTrack { track: update }],
                        }],
                    };
                    catalog
                        .apply_delta(&delta, None)
                        .expect("既存 track の update は成功すること");
                    model[index].label = label.or(parent.label);
                }
                // remove: 既存 track を削除し、削除履歴へ記録する
                _ => {
                    if model.is_empty() {
                        continue;
                    }
                    let index = noprop::sample_usize_in(ctx, 0..model.len());
                    let removed_track = model.remove(index);
                    next_id += 1;
                    let delta = MsfDeltaUpdate {
                        generated_at: next_id,
                        operations: vec![MsfDeltaOperation::Remove {
                            tracks: vec![MsfRemoveTrack::new(removed_track.name.clone())],
                        }],
                    };
                    catalog
                        .apply_delta(&delta, None)
                        .expect("存在する track の remove は成功すること");
                    removed.push(removed_track);
                    removed.sort_by(|left, right| left.name.cmp(&right.name));
                }
            }
            assert_eq!(
                catalog_model(&catalog),
                model,
                "live track の順序と属性がモデルと一致すること"
            );
            assert_eq!(
                removed_model(&catalog),
                removed,
                "削除履歴がモデルと一致すること"
            );
        }
        Ok(())
    })?;
    Ok(())
}

/// 途中で失敗した delta が add / update / remove / 削除履歴をすべて巻き戻すこと
///
/// 失敗する操作を末尾に置き、それより前の変更がカタログに残らないことを確認する。
/// 巻き戻しログの対象 (追加した track、更新した属性、削除した track、削除履歴) を
/// 一通り通過させる。
#[test]
fn failed_delta_rolls_back_all_operation_kinds() -> noprop::TestResult {
    let mut runner = test_runner()?;
    runner.run(128, |ctx| {
        let mut catalog = MsfCatalog::new();
        let mut first = MsfTrack::new("a".to_string(), MsfPackaging::Loc, true);
        first.label = Some(format!("a-label-{}", noprop::sample_u64(ctx)));
        let mut second = MsfTrack::new("b".to_string(), MsfPackaging::Loc, true);
        second.label = Some(format!("b-label-{}", noprop::sample_u64(ctx)));
        catalog.tracks.push(first);
        catalog.tracks.push(second);
        let snapshot = catalog.clone();

        let mut added = MsfTrack::new("c".to_string(), MsfPackaging::Loc, true);
        added.label = Some("c-label".to_string());
        let mut update = MsfCloneTrack::new("a".to_string(), "a".to_string());
        update.label = Some("a-updated".to_string());
        let delta = MsfDeltaUpdate {
            generated_at: 10,
            operations: vec![
                MsfDeltaOperation::Add {
                    tracks: vec![added],
                },
                MsfDeltaOperation::Update {
                    tracks: vec![MsfUpdateTrack { track: update }],
                },
                MsfDeltaOperation::Remove {
                    tracks: vec![MsfRemoveTrack::new("b".to_string())],
                },
                // 存在しない track の remove で必ず失敗させる
                MsfDeltaOperation::Remove {
                    tracks: vec![MsfRemoveTrack::new("missing".to_string())],
                },
            ],
        };
        assert!(
            catalog.apply_delta(&delta, None).is_err(),
            "存在しない track の remove を含む delta は失敗すること"
        );
        assert_eq!(
            catalog, snapshot,
            "失敗した delta は add / update / remove / 削除履歴 / generatedAt を巻き戻すこと"
        );
        Ok(())
    })?;
    Ok(())
}
