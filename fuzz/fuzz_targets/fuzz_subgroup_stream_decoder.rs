#![no_main]

use arbitrary::Arbitrary;
use bytes::Bytes;
use libfuzzer_sys::fuzz_target;
use shiguredo_moqt::stream::decoder::SubgroupStreamDecoder;

#[derive(Arbitrary, Debug)]
struct Input {
    chunks: Vec<Vec<u8>>,
}

/// チャンクをどちらの API でデコーダへ渡すか
#[derive(Clone, Copy)]
enum PushMode {
    /// スライスを受け取る `push`
    Slice,
    /// `Bytes` を受け取る `push_bytes`
    Bytes,
}

/// 任意入力のチャンク列を指定した API でデコードする
fn run(chunks: &[Vec<u8>], mode: PushMode) {
    let mut decoder = SubgroupStreamDecoder::new();
    let mut header_decoded = false;
    let mut awaiting_payload = false;

    for chunk in chunks {
        match mode {
            PushMode::Slice => decoder.push(chunk),
            PushMode::Bytes => decoder.push_bytes(Bytes::from(chunk.clone())),
        }

        if !header_decoded {
            match decoder.try_decode_header() {
                Ok(Some(_)) => {
                    header_decoded = true;
                }
                Ok(None) => continue,
                Err(_) => return,
            }
        }

        loop {
            if awaiting_payload {
                if decoder.try_read_payload().is_some() {
                    awaiting_payload = false;
                } else {
                    break;
                }
            }

            match decoder.try_decode_object() {
                Ok(Some(obj)) => {
                    if obj.payload_length > 0 && decoder.try_read_payload().is_none() {
                        awaiting_payload = true;
                        break;
                    }
                }
                Ok(None) => break,
                Err(_) => return,
            }
        }
    }

    let _ = decoder.finish();
}

fuzz_target!(|input: Input| {
    run(&input.chunks, PushMode::Slice);
    run(&input.chunks, PushMode::Bytes);
});
