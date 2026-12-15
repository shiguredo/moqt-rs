//! ClearKey のパースと KID の表記の PBT
//!
//! 任意の 16 バイトの KID と鍵について、`ClearKey::kid_uuid` の出力と 32 桁の 16 進数表記を
//! `ClearKey::parse` で読み戻すと元の KID と鍵に戻ることを検証する。

use moq_cenc::key::ClearKey;
use pbt::common::test_runner;

/// 16 バイトを小文字の 16 進数 32 桁にする
fn hex(bytes: &[u8; 16]) -> String {
    let mut text = String::new();
    for byte in bytes {
        text.push_str(&format!("{byte:02x}"));
    }
    text
}

/// kid_uuid と 16 進数表記の往復
#[test]
fn kid_and_key_roundtrip() -> noprop::TestResult {
    let mut runner = test_runner()?;
    runner.run(256, |ctx| {
        let kid = noprop::sample_bytes::<16>(ctx);
        let key_bytes = noprop::sample_bytes::<16>(ctx);
        let clear_key = ClearKey::new(kid, key_bytes);

        // `8-4-4-4-12` の UUID 表記の KID。大文字の 16 進数の KEY も受理される
        let key_hex = if noprop::sample_bool(ctx) {
            hex(&key_bytes).to_uppercase()
        } else {
            hex(&key_bytes)
        };
        let value = format!("{}:{key_hex}", clear_key.kid_uuid());
        let parsed = ClearKey::parse(&value).expect("kid_uuid の出力をパースできること");
        assert_eq!(parsed.kid(), kid, "KID が一致すること");
        assert_eq!(parsed.content_key(), &key_bytes, "KEY が一致すること");
        assert_eq!(
            parsed.kid_uuid(),
            clear_key.kid_uuid(),
            "UUID 表記が一致すること"
        );

        // 32 桁の 16 進数表記の KID
        let kid_hex = if noprop::sample_bool(ctx) {
            hex(&kid).to_uppercase()
        } else {
            hex(&kid)
        };
        let value = format!("{kid_hex}:{key_hex}");
        let parsed = ClearKey::parse(&value).expect("16 進数表記の KID をパースできること");
        assert_eq!(parsed.kid(), kid, "16 進数表記の KID が一致すること");
        assert_eq!(parsed.content_key(), &key_bytes, "KEY が一致すること");
        Ok(())
    })?;
    Ok(())
}
