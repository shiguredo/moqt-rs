//! CENC の AES-128-CTR による暗号化と復号の PBT
//!
//! 任意のサンプル長、任意の subsample 列、8 / 16 バイトの IV について、
//! `encrypt_sample` した結果を `decrypt_sample` すると元のサンプルに戻ることを検証する。

use moq_cenc::cenc::{SampleEncryption, TrackEncryption, decrypt_sample, encrypt_sample};
use moq_cenc::key::ClearKey;
use pbt::common::test_runner;
use shiguredo_mp4::boxes::Subsample;

/// 生成するサンプル長の上限
///
/// u16 / u32 のフィールドに収まる小さな値にしておき、暗号処理の往復だけに集中する。
const MAX_SAMPLE_LEN: usize = 512;

/// 任意のサンプル長と subsample 列を生成する
///
/// 空の subsample 列はサンプル全体を 1 つの protected range として扱う経路を通る。
/// 空でない場合は clear + protected の合計が `data_len` と一致するように生成する。
fn sample_subsamples(ctx: &mut noprop::TestCaseContext, data_len: usize) -> Vec<Subsample> {
    if noprop::sample_bool(ctx) {
        return Vec::new();
    }
    let count = noprop::sample_usize_in(ctx, 1..=6);
    let mut remaining = data_len;
    let mut subsamples = Vec::new();
    for index in 0..count {
        let clear = noprop::sample_usize_in(ctx, 0..=remaining);
        let protected = if index + 1 == count {
            // 最後の subsample は残りをすべて使う
            remaining - clear
        } else {
            noprop::sample_usize_in(ctx, 0..=remaining - clear)
        };
        subsamples.push(Subsample {
            bytes_of_clear_data: u16::try_from(clear)
                .expect("サンプル長の上限が u16 以下であること"),
            bytes_of_protected_data: u32::try_from(protected)
                .expect("サンプル長の上限が u32 以下であること"),
        });
        remaining -= clear + protected;
    }
    assert_eq!(remaining, 0, "subsample がサンプル全体を覆うこと");
    subsamples
}

/// encrypt_sample したサンプルを decrypt_sample すると元に戻る
#[test]
fn encrypt_and_decrypt_roundtrip() -> noprop::TestResult {
    let mut runner = test_runner()?;
    runner.run(256, |ctx| {
        let data_len = noprop::sample_usize_in(ctx, 0..=MAX_SAMPLE_LEN);
        let data = noprop::sample_bytes_vec(ctx, data_len);
        let subsamples = sample_subsamples(ctx, data_len);
        let kid = noprop::sample_bytes::<16>(ctx);
        let key_bytes = noprop::sample_bytes::<16>(ctx);
        let key = ClearKey::new(kid, key_bytes);
        let iv_size = if noprop::sample_bool(ctx) { 8u8 } else { 16u8 };
        let track = TrackEncryption::cenc(kid, iv_size)
            .expect("8 または 16 バイトの IV サイズを受け付けること");
        let iv = noprop::sample_bytes_vec(ctx, usize::from(iv_size));
        let sample = SampleEncryption { iv, subsamples };

        let encrypted =
            encrypt_sample(&key, &track, &sample, &data).expect("サンプルを暗号化できること");
        assert_eq!(
            encrypted.len(),
            data.len(),
            "暗号文の長さがサンプル長と一致すること"
        );
        let decrypted =
            decrypt_sample(&key, &track, &sample, &encrypted).expect("サンプルを復号できること");
        assert_eq!(decrypted, data, "復号すると平文に戻ること");
        Ok(())
    })?;
    Ok(())
}

/// 暗号化しても clear の範囲が変わらない
#[test]
fn encrypt_sample_keeps_clear_ranges() -> noprop::TestResult {
    let mut runner = test_runner()?;
    runner.run(256, |ctx| {
        let data_len = noprop::sample_usize_in(ctx, 0..=MAX_SAMPLE_LEN);
        let data = noprop::sample_bytes_vec(ctx, data_len);
        let subsamples = sample_subsamples(ctx, data_len);
        let kid = noprop::sample_bytes::<16>(ctx);
        let key = ClearKey::new(kid, noprop::sample_bytes::<16>(ctx));
        let track = TrackEncryption::cenc(kid, 8).expect("8 バイトの IV サイズを受け付けること");
        let sample = SampleEncryption {
            iv: noprop::sample_bytes_vec(ctx, 8),
            subsamples,
        };

        let encrypted =
            encrypt_sample(&key, &track, &sample, &data).expect("サンプルを暗号化できること");
        let mut offset = 0usize;
        for subsample in &sample.subsamples {
            let clear = usize::from(subsample.bytes_of_clear_data);
            assert_eq!(
                &encrypted[offset..offset + clear],
                &data[offset..offset + clear],
                "clear の範囲が平文のまま残ること"
            );
            offset += clear
                + usize::try_from(subsample.bytes_of_protected_data)
                    .expect("protected の範囲が usize に収まること");
        }
        if !sample.subsamples.is_empty() {
            assert_eq!(offset, data_len, "subsample がサンプル全体を覆うこと");
        }
        Ok(())
    })?;
    Ok(())
}
