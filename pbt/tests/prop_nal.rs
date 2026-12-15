//! NAL からの subsample map 組み立ての PBT
//!
//! 任意の長さプレフィックスと任意の NAL 列から作ったサンプルについて、
//! `nal::subsamples` が返す clear + protected の合計がサンプル長と一致することを検証する。

use moq_cenc::nal::{NalCodec, subsamples};
use pbt::common::test_runner;

/// NAL のヘッダ長を返す
fn header_len(codec: NalCodec) -> usize {
    match codec {
        NalCodec::H264 => 1,
        NalCodec::H265 => 2,
    }
}

/// 長さプレフィックス付きの NAL を連結したサンプルを生成する
///
/// `nal_len` は必ずヘッダ長以上にする。長さプレフィックスは指定されたバイト数で
/// ビッグエンディアンに書く。
fn sample_nal_sample(ctx: &mut noprop::TestCaseContext) -> (Vec<u8>, u8, NalCodec) {
    let length_size = noprop::sample_u8_in(ctx, 1..=4);
    let codec = if noprop::sample_bool(ctx) {
        NalCodec::H264
    } else {
        NalCodec::H265
    };
    let head = header_len(codec);
    let nal_count = noprop::sample_usize_in(ctx, 0..=4);
    let mut sample = Vec::new();
    for _ in 0..nal_count {
        let nal_len = head + noprop::sample_usize_in(ctx, 0..=64);
        let nal_len_u32 = u32::try_from(nal_len).expect("NAL 長が u32 に収まること");
        let prefix = nal_len_u32.to_be_bytes();
        sample.extend_from_slice(&prefix[4 - usize::from(length_size)..]);
        sample.extend(noprop::sample_bytes_vec(ctx, nal_len));
    }
    (sample, length_size, codec)
}

/// clear + protected の合計がサンプル長と一致する
#[test]
fn subsamples_cover_the_whole_sample() -> noprop::TestResult {
    let mut runner = test_runner()?;
    runner.run(256, |ctx| {
        let (sample, length_size, codec) = sample_nal_sample(ctx);
        let subsamples =
            subsamples(&sample, length_size, codec).expect("生成した NAL 列は受理されること");
        let mut total = 0usize;
        for subsample in &subsamples {
            total += usize::from(subsample.bytes_of_clear_data);
            total += usize::try_from(subsample.bytes_of_protected_data)
                .expect("protected の範囲が usize に収まること");
        }
        assert_eq!(
            total,
            sample.len(),
            "clear + protected の合計がサンプル長と一致すること"
        );
        Ok(())
    })?;
    Ok(())
}
