#![no_main]

use arbitrary::Arbitrary;
use libfuzzer_sys::fuzz_target;

use shiguredo_moqt::message::common::Location;
use shiguredo_moqt::msf::parse_catalog_namespace;
use shiguredo_moqt::msf::receiver::{MsfCatalogObject, MsfCatalogReceiver};

/// receiver に順に適用する 1 回分の入力
#[derive(Arbitrary, Debug)]
struct Step {
    is_full: bool,
    group_id: u8,
    object_id: u8,
    track_count: u8,
    remove_count: u8,
    clone_count: u8,
    update_count: u8,
    duplicate_names: bool,
}

// Full catalog と delta を順に適用する stateful fuzz
//
// 同じ receiver に独立カタログと delta を交互に与え、Location の重複・逆戻り、
// add / clone / remove / update の適用、失敗時のロールバック、履歴の検証を通過させる。
fuzz_target!(|steps: Vec<Step>| {
    let namespace = parse_catalog_namespace("fuzz-ns").expect("固定 namespace は妥当である");
    let mut receiver = MsfCatalogReceiver::new(namespace);
    for (step_index, step) in steps.iter().enumerate() {
        let track_count = usize::from(step.track_count % 8);
        let mut tracks = String::new();
        for index in 0..track_count {
            if index > 0 {
                tracks.push(',');
            }
            let name = if step.duplicate_names && index > 0 {
                "dup".to_string()
            } else {
                format!("t{step_index}_{index}")
            };
            tracks.push_str(&format!(
                r#"{{"name":"{name}","packaging":"loc","isLive":true}}"#
            ));
        }
        let json = if step.is_full {
            format!(r#"{{"version":"draft-02","tracks":[{tracks}]}}"#)
        } else {
            let mut operations = String::new();
            if track_count > 0 {
                operations.push_str(&format!(r#"{{"op":"add","tracks":[{tracks}]}}"#));
            }
            for index in 0..usize::from(step.clone_count % 8) {
                if !operations.is_empty() {
                    operations.push(',');
                }
                operations.push_str(&format!(
                    r#"{{"op":"clone","tracks":[{{"name":"c{step_index}_{index}","parentName":"t{step_index}_0"}}]}}"#
                ));
            }
            for index in 0..usize::from(step.update_count % 8) {
                if !operations.is_empty() {
                    operations.push(',');
                }
                operations.push_str(&format!(
                    r#"{{"op":"update","tracks":[{{"name":"t{step_index}_{index}","parentName":"t{step_index}_{index}","label":"u{index}"}}]}}"#
                ));
            }
            for index in 0..usize::from(step.remove_count % 8) {
                if !operations.is_empty() {
                    operations.push(',');
                }
                operations.push_str(&format!(
                    r#"{{"op":"remove","tracks":[{{"name":"t{step_index}_{index}"}}]}}"#
                ));
            }
            if operations.is_empty() {
                operations.push_str(r#"{"op":"remove","tracks":[{"name":"missing"}]}"#);
            }
            format!(r#"{{"generatedAt":{step_index},"deltaUpdate":[{operations}]}}"#)
        };
        let location = Location {
            group_id: u64::from(step.group_id % 8),
            object_id: if step.is_full {
                0
            } else {
                u64::from(step.object_id % 8) + 1
            },
        };
        if let Ok(object) =
            MsfCatalogObject::decode_with_object_properties(
                location,
                json.as_bytes(),
                None,
                None,
                "",
            )
        {
            let _ = receiver.apply(object);
        }
    }
});
