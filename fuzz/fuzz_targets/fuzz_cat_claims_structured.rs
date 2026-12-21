#![no_main]

use arbitrary::Arbitrary;
use libfuzzer_sys::fuzz_target;

use shiguredo_moqt::c4m::cat::CatClaims;
use shiguredo_moqt::c4m::cbor::Value;

/// CatClaims のキーと値を構造化して生成する入力
#[derive(Arbitrary, Debug)]
struct Input {
    count: u8,
    text_keys: bool,
    duplicate: bool,
    key_space: u8,
    value: i64,
}

// 整数キー・テキストキー・重複キーを持つ claim マップを構造化生成し、
// CatClaims::decode と encode が panic しないことを fuzz する。
fuzz_target!(|input: Input| {
    let count = usize::from(input.count % 128);
    let key_space = usize::from(input.key_space % 16).max(1);
    let mut entries: Vec<(Value, Value)> = Vec::new();
    for index in 0..count {
        let slot = if input.duplicate {
            0
        } else {
            index % key_space
        };
        let key = if input.text_keys {
            Value::TextString(format!("claim-{slot}"))
        } else {
            Value::integer(slot as i64)
        };
        entries.push((key, Value::integer(input.value.wrapping_add(index as i64))));
    }
    let map = Value::Map(entries);
    if let Ok(claims) = CatClaims::decode(&map) {
        let _ = claims.encode();
    }
});
