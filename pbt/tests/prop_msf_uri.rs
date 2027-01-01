//! draft-ietf-moq-msf-02 §11.1 (URL construction and interpretation): MSF URI fragment の
//! パースの property-based test。

use pbt::common::{sample_small_namespace, test_runner};
use shiguredo_moqt::{msf::uri::parse_msf_fragment, name::serialize_name};

/// track name (1..=16 バイトの任意値)
///
/// draft-ietf-moq-transport-23 §2.4.1 (Track Naming) は Track Name に 1 バイト以上を
/// MUST とするため、空の Track Name は MSF fragment として受理されない。
/// 空の拒否は tests/test_msf/uri.rs の単体テストで固定する。
fn sample_track_name(ctx: &mut noprop::TestCaseContext) -> Vec<u8> {
    let len = noprop::sample_usize_in(ctx, 1..=16);
    noprop::sample_bytes_vec(ctx, len)
}

/// serialize_name の出力は `msf:` fragment としてパースでき、namespace / track name が一致する
#[test]
fn fragment_roundtrip() -> noprop::TestResult {
    let mut runner = test_runner()?;
    runner.run(256, |ctx| {
        let namespace = sample_small_namespace(ctx);
        let track_name = sample_track_name(ctx);
        let serialized = serialize_name(&namespace, &track_name);
        let fragment = parse_msf_fragment(&format!("msf:{serialized}"))
            .expect("serialize_name の出力は MSF fragment としてパースできる");
        assert_eq!(fragment.namespace, namespace);
        assert_eq!(fragment.track_name, track_name);
        Ok(())
    })?;
    Ok(())
}

// 予約パラメータ (connection / location-range / wallclock-range) の値型パースは
// URI 構造が固定で入力のランダム化が結果に寄与しないため、単体テスト
// (tests/test_msf/uri.rs) が担う。
