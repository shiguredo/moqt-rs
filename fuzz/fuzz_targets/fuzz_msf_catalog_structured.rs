#![no_main]

use arbitrary::Arbitrary;
use libfuzzer_sys::fuzz_target;

use shiguredo_moqt::msf::{MsfCatalogDocument, MsfCompression};

/// 構造化された MSF カタログの入力
///
/// 件数・重複・renderGroup・depends を直接制御して、監査で問題になった検証経路
/// (authInfo / Media Timeline / emsg の重複・参照検証) へ到達させる。
#[derive(Arbitrary, Debug)]
struct Input {
    track_count: u8,
    auth_count: u8,
    duplicate_auth: bool,
    render_group_count: u8,
    timeline_count: u8,
    emsg_count: u8,
    duplicate_emsg: bool,
    depend_every: u8,
}

// 構造化された catalog JSON を生成し、decode と encode が panic しないことを fuzz する。
// 不正な組み合わせ (重複 authInfo、renderGroup の全所属を個別名で参照する timeline など) を
// 意図的に作り、検証エラーの分岐を通す。
fuzz_target!(|input: Input| {
    let track_count = usize::from(input.track_count % 16);
    let auth_count = usize::from(input.auth_count % 64);
    let render_group_count = usize::from(input.render_group_count % 8);
    let timeline_count = usize::from(input.timeline_count % 4);
    let emsg_count = usize::from(input.emsg_count % 64);

    let mut tracks = String::new();
    let mut track_names: Vec<String> = Vec::new();
    for index in 0..track_count {
        let name = format!("t{index}");
        track_names.push(name.clone());
        if index > 0 {
            tracks.push(',');
        }
        let render_group = if render_group_count > 0 && index % 2 == 0 {
            format!(r#","renderGroup":{}"#, index % render_group_count)
        } else {
            String::new()
        };
        let mut auth = String::new();
        if auth_count > 0 {
            auth.push_str(r#","authInfo":{"#);
            for entry in 0..auth_count {
                if entry > 0 {
                    auth.push(',');
                }
                let scheme = if input.duplicate_auth && entry + 1 == auth_count && entry > 0 {
                    "urn:dup"
                } else {
                    "urn:unique"
                };
                auth.push_str(&format!(r#""{scheme}{entry}":{entry}"#));
            }
            auth.push('}');
        }
        tracks.push_str(&format!(
            r#"{{"name":"{name}","packaging":"loc","isLive":true{render_group}{auth}}}"#
        ));
    }

    // Media Timeline を生成する。depends には一部の track 名と renderGroup を混ぜる。
    for timeline in 0..timeline_count {
        if !tracks.is_empty() {
            tracks.push(',');
        }
        let mut depends = String::new();
        for (index, name) in track_names.iter().enumerate() {
            if input.depend_every == 0 || index % usize::from(input.depend_every.max(1)) == 0 {
                if !depends.is_empty() {
                    depends.push(',');
                }
                depends.push_str(&format!(r#""{name}""#));
            }
        }
        for group in 0..render_group_count {
            if input.depend_every == 0 || group % usize::from(input.depend_every.max(1)) == 0 {
                if !depends.is_empty() {
                    depends.push(',');
                }
                depends.push_str(&group.to_string());
            }
        }
        if depends.is_empty() {
            depends.push_str("0");
        }
        tracks.push_str(&format!(
            r#"{{"name":"tl{timeline}","packaging":"mediatimeline","isLive":true,"depends":[{depends}]}}"#
        ));
    }

    // emsg を持つ cmaf track を 1 件追加する。重複フラグで重複 entry を作る。
    if emsg_count > 0 {
        if !tracks.is_empty() {
            tracks.push(',');
        }
        let mut emsg = String::new();
        for entry in 0..emsg_count {
            if entry > 0 {
                emsg.push(',');
            }
            let scheme = if input.duplicate_emsg && entry > 0 {
                "urn:dup"
            } else {
                "urn:emsg"
            };
            emsg.push_str(&format!(
                r#"{{"schemeIdUri":"{scheme}{entry}","value":"v{entry}"}}"#
            ));
        }
        tracks.push_str(&format!(
            r#"{{"name":"cmaf","packaging":"cmaf","isLive":true,"initRef":"i1","emsg":[{emsg}]}}"#
        ));
    }

    let json = format!(
        r#"{{"version":"draft-02","tracks":[{tracks}],"initDataList":[{{"id":"i1","type":"inline","data":"AAEC"}}]}}"#
    );
    if let Ok(document) = MsfCatalogDocument::decode(json.as_bytes(), MsfCompression::None) {
        let _ = document.encode(MsfCompression::None);
    }
});
