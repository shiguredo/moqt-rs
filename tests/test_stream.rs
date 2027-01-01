//! src/stream の単体テスト
//!
//! 本ファイルには integration test 共有の import と helper を置き、検証は test_stream/ 配下へ
//! 分割する。
use shiguredo_moqt::stream::fetch::{
    FetchPriorContext, FetchStreamEntry, FetchStreamObject, FetchSubgroupIdMode,
};
use shiguredo_moqt::{
    error::MessageError, stream::datagram::ObjectDatagram, stream::decoder::DecodedFetchEntry,
    stream::decoder::DecodedFetchObject, stream::decoder::FetchStreamDecoder,
    stream::decoder::SubgroupStreamDecoder, stream::encoder::FetchObjectInput,
    stream::encoder::FetchStreamEncoder, stream::fetch::FetchHeader,
    stream::subgroup::SubgroupHeader, stream::subgroup::SubgroupIdMode,
    stream::subgroup::SubgroupObject,
};

/// FetchStreamDecoder のバッファからペイロードを読み出して長さを検証する
///
/// encoder 側と decoder 側の両テストで使うため親モジュールに置く。
fn drain_fetch_payload(decoder: &mut FetchStreamDecoder, expected_length: u64) {
    let payload = decoder.try_read_payload().expect("payload が取れる");
    assert_eq!(
        payload.len() as u64,
        expected_length,
        "読み出したペイロード長が期待値と一致すること"
    );
}

/// テスト用の FETCH_HEADER: type 0x05 + Request ID 1
const FETCH_HEADER_BYTES: [u8; 2] = [0x05, 0x01];

/// Fetch テストで期待する Object エントリを作る
///
/// Subgroup ID 0 / Publisher Priority 128 / Datagram 起源でない / Properties なしを固定する。
/// Subgroup ID や Publisher Priority を変えるフィクスチャでは
/// [`decoded_fetch_object_with`] を使うこと。
fn decoded_fetch_object(group_id: u64, object_id: u64, payload_length: u64) -> DecodedFetchEntry {
    decoded_fetch_object_with(group_id, 0, object_id, 128, payload_length)
}

/// Subgroup ID と Publisher Priority を指定して期待する Object エントリを作る
///
/// 型付きで比較するために `DecodedFetchEntry` を直接組み立てる。
/// Datagram 起源でないことと Properties が無いことは固定する。
fn decoded_fetch_object_with(
    group_id: u64,
    subgroup_id: u64,
    object_id: u64,
    publisher_priority: u8,
    payload_length: u64,
) -> DecodedFetchEntry {
    DecodedFetchEntry::Object(DecodedFetchObject {
        group_id,
        subgroup_id,
        object_id,
        publisher_priority,
        is_datagram_origin: false,
        payload_length,
        properties_bytes: None,
    })
}

/// Fetch エンコーダへ渡す Object 入力を作る
///
/// Subgroup ID 0 / Publisher Priority 128 / Properties なし / Datagram 起源でない /
/// ペイロード長 0 を固定する。
fn decoded_fetch_object_input(group_id: u64, object_id: u64) -> FetchObjectInput {
    decoded_fetch_object_input_with(group_id, 0, object_id, 128, 0)
}

/// Subgroup ID と Publisher Priority を指定して Fetch エンコーダへ渡す Object 入力を作る
///
/// Properties なし / Datagram 起源でないことは固定する。
fn decoded_fetch_object_input_with(
    group_id: u64,
    subgroup_id: u64,
    object_id: u64,
    publisher_priority: u8,
    payload_length: u64,
) -> FetchObjectInput {
    FetchObjectInput {
        group_id,
        subgroup_id,
        object_id,
        publisher_priority,
        has_properties: false,
        is_datagram_origin: false,
        payload_length,
    }
}

/// golden バイト列を先頭から順にデコードし、Object のペイロードも読み出す
///
/// FETCH_HEADER の Request ID が 1 であることを前提にする。エントリのデコードエラーは
/// 呼び出し側で検証できるよう `Result` のまま返し、エントリ境界で終端したストリームは
/// `finish` で受容されることを確かめる。
fn decode_golden_stream(
    bytes: &[u8],
    group_order: u8,
) -> Result<Vec<DecodedFetchEntry>, MessageError> {
    let mut decoder = FetchStreamDecoder::new_with_group_order(group_order)
        .expect("0x01 / 0x02 は有効な Group Order");
    decoder.push(bytes);
    let header = decoder
        .try_decode_header()
        .expect("テストフィクスチャの前提条件を満たす")
        .expect("テストフィクスチャに期待される内部値が入っている");
    assert_eq!(
        header.request_id, 1,
        "FETCH_HEADER の Request ID が復号されること"
    );
    let mut entries = Vec::new();
    while let Some(entry) = decoder.try_decode_entry()? {
        if let DecodedFetchEntry::Object(ref object) = entry
            && object.payload_length > 0
        {
            decoder
                .try_read_payload()
                .expect("golden バイト列のペイロードを読み出せる");
        }
        entries.push(entry);
    }
    decoder
        .finish()
        .expect("エントリ境界で終端したストリームは finish で受容される");
    Ok(entries)
}

/// golden バイト列をチャンク列として push し、デコードした entry を順に返す
///
/// ペイロード長 0 の Object だけを扱うため、ペイロードの読み出しは行わない。
/// 各チャンクの境界でエントリが途中でも、残りが次のチャンクで揃えばデコードできる。
fn decode_stream_in_chunks(chunks: &[&[u8]]) -> Vec<DecodedFetchEntry> {
    let mut decoder = FetchStreamDecoder::new();
    let mut header_decoded = false;
    let mut entries = Vec::new();
    for chunk in chunks {
        decoder.push(chunk);
        if !header_decoded {
            match decoder
                .try_decode_header()
                .expect("FETCH_HEADER はデコードできる")
            {
                Some(header) => {
                    assert_eq!(header.request_id, 1, "FETCH_HEADER の Request ID");
                    header_decoded = true;
                }
                None => continue,
            }
        }
        while let Some(entry) = decoder
            .try_decode_entry()
            .expect("golden バイト列はデコードできる")
        {
            entries.push(entry);
        }
    }
    decoder
        .finish()
        .expect("エントリ境界で終端したストリームは finish で受容される");
    entries
}

/// golden バイト列を一括で push してデコードした entry を順に返す
fn decode_stream(bytes: &[u8]) -> Vec<DecodedFetchEntry> {
    decode_stream_in_chunks(&[bytes])
}

#[path = "test_stream/subgroup_header.rs"]
mod subgroup_header;

#[path = "test_stream/fetch_header.rs"]
mod fetch_header;

#[path = "test_stream/subgroup_object.rs"]
mod subgroup_object;

#[path = "test_stream/fetch_stream_object.rs"]
mod fetch_stream_object;

#[path = "test_stream/fetch_end_of_range.rs"]
mod fetch_end_of_range;

#[path = "test_stream/fetch_gone_range.rs"]
mod fetch_gone_range;

#[path = "test_stream/fetch_object_id_delta.rs"]
mod fetch_object_id_delta;

#[path = "test_stream/fetch_group_track_end.rs"]
mod fetch_group_track_end;

#[path = "test_stream/object_datagram.rs"]
mod object_datagram;

#[path = "test_stream/encoder.rs"]
mod encoder;

#[path = "test_stream/decoder.rs"]
mod decoder;

#[path = "test_stream/control_stream.rs"]
mod control_stream;
