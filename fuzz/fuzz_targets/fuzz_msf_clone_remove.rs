#![no_main]

use arbitrary::Arbitrary;
use libfuzzer_sys::fuzz_target;

use shiguredo_moqt::msf::{MsfCatalog, MsfCatalogDocument, MsfCompression};

/// clone / remove の負荷を制御する入力
///
/// label 長と clone 件数を変えて、親の属性を継承する clone の複製量と、
/// 削除履歴の保持量を狙う。
#[derive(Arbitrary, Debug)]
struct Input {
    label_len: u16,
    clone_count: u8,
    remove_count: u8,
    update_count: u8,
}

// label 長・clone 件数・remove 件数からカタログと delta を生成し、
// decode と apply が panic せず、保持メモリの上限で拒否できることを fuzz する。
fuzz_target!(|input: Input| {
    let label = "A".repeat(usize::from(input.label_len));
    let base_json = format!(
        r#"{{"version":"draft-02","tracks":[{{"name":"base","packaging":"loc","isLive":true,"label":"{label}"}}]}}"#
    );
    let Ok(MsfCatalogDocument::Full(mut catalog)) =
        MsfCatalogDocument::decode(base_json.as_bytes(), MsfCompression::None)
    else {
        return;
    };

    let mut operations = String::new();
    for index in 0..usize::from(input.clone_count) {
        if !operations.is_empty() {
            operations.push(',');
        }
        operations.push_str(&format!(
            r#"{{"op":"clone","tracks":[{{"name":"c{index}","parentName":"base"}}]}}"#
        ));
    }
    for index in 0..usize::from(input.update_count % 64) {
        if !operations.is_empty() {
            operations.push(',');
        }
        operations.push_str(&format!(
            r#"{{"op":"update","tracks":[{{"name":"base","parentName":"base","label":"u{index}"}}]}}"#
        ));
    }
    for index in 0..usize::from(input.remove_count % 64) {
        if !operations.is_empty() {
            operations.push(',');
        }
        operations.push_str(&format!(
            r#"{{"op":"remove","tracks":[{{"name":"c{index}"}}]}}"#
        ));
    }
    if operations.is_empty() {
        operations.push_str(r#"{"op":"remove","tracks":[{"name":"missing"}]}"#);
    }
    let delta_json = format!(
        r#"{{"generatedAt":1,"deltaUpdate":[{operations}]}}"#
    );
    if let Ok(MsfCatalogDocument::Delta(delta)) =
        MsfCatalogDocument::decode(delta_json.as_bytes(), MsfCompression::None)
    {
        let _ = catalog.apply_delta(&delta, None);
    }
    // 空カタログに同じ delta を適用する経路も通す
    let mut empty = MsfCatalog::new();
    if let Ok(MsfCatalogDocument::Delta(delta)) =
        MsfCatalogDocument::decode(delta_json.as_bytes(), MsfCompression::None)
    {
        let _ = empty.apply_delta(&delta, None);
    }
});
