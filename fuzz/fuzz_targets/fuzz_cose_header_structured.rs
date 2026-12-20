#![no_main]

use arbitrary::Arbitrary;
use libfuzzer_sys::fuzz_target;

use shiguredo_moqt::c4m::cbor::Value;
use shiguredo_moqt::c4m::cose::Header;

/// COSE ヘッダのパラメータと crit を構造化して生成する入力
#[derive(Arbitrary, Debug)]
struct Input {
    count: u8,
    text_labels: bool,
    duplicate: bool,
    crit_count: u8,
    crit_in_entries: bool,
    unknown_crit: bool,
}

// protected / unprotected のヘッダマップを構造化生成し、重複ラベル・crit の参照・
// 件数上限の検証が panic しないことを fuzz する。
fuzz_target!(|input: Input| {
    let count = usize::from(input.count % 128);
    let crit_count = usize::from(input.crit_count % 128);
    let label = |index: usize| -> Value {
        if input.text_labels {
            Value::TextString(format!("label-{index}"))
        } else {
            Value::integer(index as i64)
        }
    };
    let mut entries: Vec<(Value, Value)> = Vec::new();
    for index in 0..count {
        let key = if input.duplicate && index > 0 {
            label(0)
        } else {
            label(index)
        };
        entries.push((key, Value::integer(index as i64)));
    }
    let mut crit_labels: Vec<Value> = Vec::new();
    for index in 0..crit_count {
        let label = if input.unknown_crit {
            Value::integer(1000 + index as i64)
        } else if input.crit_in_entries && count > 0 {
            label(index % count)
        } else {
            label(index)
        };
        crit_labels.push(label);
    }
    if !crit_labels.is_empty() {
        entries.push((Value::integer(2), Value::Array(crit_labels)));
    }
    let map = Value::Map(entries);
    let _ = Header::decode_protected(&map);
    let _ = Header::decode_unprotected(&map);
});
