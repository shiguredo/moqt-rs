use super::*;

/// `authInfo` の `cat` scheme の値が percent-encoding を含む場合も URI の `cat` と同じ
/// 規則でデコードできること
///
/// Base64 / base64url とパディングの有無は PBT のラウンドトリップで検証する。
#[test]
fn auth_info_cat_token_value_decodes_percent_encoding() {
    let info = MsfAuthInfo {
        scheme: "cat".to_string(),
        value_raw: b"\"%2B%2F8\"".to_vec(),
    };
    assert_eq!(
        info.cat_token_value(),
        Some(vec![0xfb, 0xff]),
        "percent-encoding を含むトークンをデコードできること"
    );
}

/// `authInfo.cat` の値が JSON 文字列でない場合はトークンにしないこと
#[test]
fn auth_info_cat_token_value_requires_a_json_string() {
    for value_raw in [
        b"123".to_vec(),
        b"true".to_vec(),
        b"null".to_vec(),
        b"{\"token\":\"AQID\"}".to_vec(),
    ] {
        let info = MsfAuthInfo {
            scheme: "cat".to_string(),
            value_raw,
        };
        assert_eq!(
            info.cat_token_value(),
            None,
            "JSON 文字列でない値はトークンにしないこと"
        );
    }
}

/// `cat` scheme でない `authInfo` はトークンにしないこと
#[test]
fn auth_info_cat_token_value_requires_the_cat_scheme() {
    let info = MsfAuthInfo {
        scheme: "privacy-pass".to_string(),
        value_raw: b"\"AQID\"".to_vec(),
    };
    assert_eq!(info.cat_token_value(), None);
}

/// 空文字列・不正な Base64・不正な JSON はトークンにしないこと
#[test]
fn auth_info_cat_token_value_rejects_invalid_values() {
    for value_raw in [
        b"\"\"".to_vec(),
        b"\"!!!\"".to_vec(),
        b"\"AQID".to_vec(),
        b"\"%\"".to_vec(),
        b"\"%A\"".to_vec(),
        b"\"%ZZ\"".to_vec(),
        b"\"%2\"".to_vec(),
        b"\"%2G\"".to_vec(),
        vec![0xff],
    ] {
        let info = MsfAuthInfo {
            scheme: "cat".to_string(),
            value_raw,
        };
        assert_eq!(
            info.cat_token_value(),
            None,
            "空・不正な Base64・不正な JSON はトークンにしないこと"
        );
    }
}
