#![forbid(unsafe_code)]

//! moq-pub / moq-sub の example が共有する codec デコーダと ISO BMFF の box 補助
//!
//! AV1 / H.264 / H.265 / Opus のデコード処理と、設定レコード (avcC / hvcC) のパースで
//! 使う共通ヘルパを提供する。codec 選択とアプリ固有のフレーム表現は各 example 側に置く。
//!
//! iso BMFF の box 補助として、Event Message Box (`emsg`) の組み立てと解析、
//! Producer Reference Time Box (`prft`) の組み立てと解析、flags の判定、NTP 形式との時刻の変換、
//! `prft` の対応による sample の時刻の換算を提供する。moq-codec は `shiguredo_mp4` に
//! 依存しないため、box header (size と type) を含む完全なバイト列を自前で扱う。
//! moq-pub は組み立てたバイト列を CMAF chunk の moof の前に置き、moq-sub は分割した
//! `emsg` / `prft` の box のバイト列をそのまま解析に渡す。
//!
//! H.264 / H.265 は Apple Video Toolbox を使うため macOS 限定である
//! (`shiguredo_video_toolbox` も macOS 限定の依存にしている)。

pub mod av1;
pub mod emsg;
pub mod error;
#[cfg(target_os = "macos")]
pub mod h264;
#[cfg(target_os = "macos")]
pub mod h265;
pub mod opus;
pub mod prft;

use crate::error::{Error, Result};

/// デコード済みビデオフレーム (I420、stride 除去済み)
pub struct DecodedVideoFrame {
    /// Y プレーン
    pub y: Vec<u8>,
    /// U プレーン
    pub u: Vec<u8>,
    /// V プレーン
    pub v: Vec<u8>,
    /// 映像幅
    pub width: i32,
    /// 映像高さ
    pub height: i32,
}

/// stride 付きプレーンを連続バッファにコピーする
///
/// 入力バイナリのデコードで使うため、サイズの事前確保はしない。
/// `src` から `height` 行をすべて読み出せる長さでない場合はパニックする。
pub fn copy_plane(src: &[u8], stride: usize, width: usize, height: usize) -> Vec<u8> {
    if stride == width {
        return src[..width * height].to_vec();
    }
    let mut dst = Vec::new();
    for row in 0..height {
        let start = row * stride;
        dst.extend_from_slice(&src[start..start + width]);
    }
    dst
}

/// `u16 length + NAL` を読み出す
///
/// H.264 / H.265 の設定レコード (avcC / hvcC) のパースで使う。
/// `codec_label` はエラーメッセージ用 (例: "AVCDecoderConfigurationRecord")。
pub fn read_ps_nal(buf: &[u8], pos: &mut usize, codec_label: &str) -> Result<Vec<u8>> {
    if buf.len() < *pos + 2 {
        return Err(Error::Other(format!("{codec_label}: truncated NAL length")));
    }
    let len = u16::from_be_bytes([buf[*pos], buf[*pos + 1]]) as usize;
    *pos += 2;
    if buf.len() < *pos + len {
        return Err(Error::Other(format!(
            "{codec_label}: truncated NAL payload"
        )));
    }
    let nal = buf[*pos..*pos + len].to_vec();
    *pos += len;
    Ok(nal)
}

/// `u16 length + NAL` を読み飛ばす
///
/// H.264 の設定レコード (avcC) のパースで、先頭以外の SPS / PPS を飛ばすために使う。
/// `codec_label` はエラーメッセージ用 (例: "AVCDecoderConfigurationRecord")。
pub fn skip_ps_nal(buf: &[u8], pos: &mut usize, codec_label: &str) -> Result<()> {
    if buf.len() < *pos + 2 {
        return Err(Error::Other(format!("{codec_label}: truncated NAL length")));
    }
    let len = u16::from_be_bytes([buf[*pos], buf[*pos + 1]]) as usize;
    *pos += 2 + len;
    if buf.len() < *pos {
        return Err(Error::Other(format!(
            "{codec_label}: truncated NAL payload"
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// stride と width が同じならパディングを除かずに全行をコピーする
    #[test]
    fn copy_plane_without_padding_copies_all_rows() {
        let src = [1, 2, 3, 4, 5, 6];
        assert_eq!(
            copy_plane(&src, 3, 3, 2),
            vec![1, 2, 3, 4, 5, 6],
            "stride と width が同じなら行の間のパディングは無いこと"
        );
    }

    /// stride が width より大きいなら行ごとにパディングを飛ばす
    #[test]
    fn copy_plane_with_padding_skips_padding_bytes() {
        let src = [
            0x11, 0x12, 0xEE, 0xEE, // 1 行目 (width 2、パディング 2)
            0x21, 0x22, 0xEE, 0xEE, // 2 行目 (width 2、パディング 2)
        ];
        assert_eq!(
            copy_plane(&src, 4, 2, 2),
            vec![0x11, 0x12, 0x21, 0x22],
            "パディングのバイトを含めずに width 分だけ各行を詰めること"
        );
    }

    /// 高さ 0 のプレーンは行を読まずに空のベクタを返す
    #[test]
    fn copy_plane_with_zero_height_returns_empty() {
        // stride が width より大きい経路でも、行が 0 なら src を読まない
        assert!(
            copy_plane(&[1, 2, 3, 4], 4, 2, 0).is_empty(),
            "高さ 0 ではパディング経路も空のベクタを返すこと"
        );
        // stride と width が同じ経路でも空のベクタを返す
        assert!(
            copy_plane(&[1, 2], 2, 2, 0).is_empty(),
            "高さ 0 では同一 stride 経路も空のベクタを返すこと"
        );
    }

    /// stride と width が同じ経路で src が短い場合はパニックする
    ///
    /// ドキュメントで `src` から `height` 行をすべて読み出せない場合はパニックすると
    /// 定めている。
    #[test]
    #[should_panic]
    fn copy_plane_without_padding_panics_on_short_source() {
        // width * height = 4 に対して src は 3 バイトしかない
        let _ = copy_plane(&[1, 2, 3], 2, 2, 2);
    }

    /// stride が width より大きい経路で src が短い場合はパニックする
    ///
    /// ドキュメントで `src` から `height` 行をすべて読み出せない場合はパニックすると
    /// 定めている。
    #[test]
    #[should_panic]
    fn copy_plane_with_padding_panics_on_short_source() {
        // 2 行目の width 分 (開始位置 4、終了位置 6) が src の 5 バイトを超える
        let _ = copy_plane(&[1, 2, 3, 4, 5], 4, 2, 2);
    }

    /// 長さプレフィックス付き NAL を読み出し、位置を次へ進める
    #[test]
    fn read_ps_nal_reads_length_prefixed_nals_and_advances_position() {
        let buf = [0x00, 0x02, 0xAA, 0xBB, 0x00, 0x00, 0x00, 0x01, 0xCC];
        let mut pos = 0;
        let nal = read_ps_nal(&buf, &mut pos, "AVCDecoderConfigurationRecord")
            .expect("最初の NAL を読み出せること");
        assert_eq!(
            nal,
            vec![0xAA, 0xBB],
            "長さプレフィックスを除いた NAL を返すこと"
        );
        assert_eq!(
            pos, 4,
            "長さフィールド 2 バイトと NAL 2 バイトの分だけ進むこと"
        );

        // 長さ 0 の NAL は空のベクタになり、長さフィールドの 2 バイトだけ進む
        let nal = read_ps_nal(&buf, &mut pos, "AVCDecoderConfigurationRecord")
            .expect("長さ 0 の NAL を読み出せること");
        assert!(nal.is_empty(), "長さ 0 の NAL は空のベクタになること");
        assert_eq!(pos, 6, "長さ 0 でも長さフィールドの 2 バイトだけ進むこと");

        let nal = read_ps_nal(&buf, &mut pos, "AVCDecoderConfigurationRecord")
            .expect("最後の NAL を読み出せること");
        assert_eq!(nal, vec![0xCC], "末尾まで読み出せること");
        assert_eq!(
            pos,
            buf.len(),
            "最後の NAL の終端で位置が buf の末尾に一致すること"
        );
    }

    /// 長さフィールドが 2 バイトに満たない場合はエラーにする
    #[test]
    fn read_ps_nal_rejects_truncated_length() {
        let buf = [0x00];
        let mut pos = 0;
        let err = read_ps_nal(&buf, &mut pos, "AVCDecoderConfigurationRecord")
            .expect_err("長さフィールドが 1 バイトしか無ければエラーになること");
        match err {
            Error::Other(msg) => assert_eq!(
                msg, "AVCDecoderConfigurationRecord: truncated NAL length",
                "codec_label と切り詰めの種別を含むエラーメッセージであること"
            ),
            other => panic!("Error::Other を期待したが {other:?} だった"),
        }

        // 位置が末尾近くで長さフィールドの 2 バイトを読めない場合も同じエラー
        let buf = [0x00, 0x02, 0xAA, 0xBB];
        let mut pos = 3;
        let err = read_ps_nal(&buf, &mut pos, "AVCDecoderConfigurationRecord")
            .expect_err("位置 3 から長さフィールド 2 バイトを読めなければエラーになること");
        match err {
            Error::Other(msg) => assert_eq!(
                msg, "AVCDecoderConfigurationRecord: truncated NAL length",
                "codec_label と切り詰めの種別を含むエラーメッセージであること"
            ),
            other => panic!("Error::Other を期待したが {other:?} だった"),
        }
    }

    /// NAL の長さが残りのバイト数を超える場合はエラーにする
    #[test]
    fn read_ps_nal_rejects_truncated_payload() {
        let buf = [0x00, 0x05, 0xAA, 0xBB];
        let mut pos = 0;
        let err = read_ps_nal(&buf, &mut pos, "HEVCDecoderConfigurationRecord")
            .expect_err("長さ 5 の NAL に対して残りが 2 バイトしか無ければエラーになること");
        match err {
            Error::Other(msg) => assert_eq!(
                msg, "HEVCDecoderConfigurationRecord: truncated NAL payload",
                "codec_label と切り詰めの種別を含むエラーメッセージであること"
            ),
            other => panic!("Error::Other を期待したが {other:?} だった"),
        }
    }

    /// 長さプレフィックス付き NAL を読み飛ばし、位置を次へ進める
    #[test]
    fn skip_ps_nal_skips_length_prefixed_nal_and_advances_position() {
        let buf = [0x00, 0x02, 0xAA, 0xBB, 0x00, 0x00, 0x00, 0x01, 0xCC];
        let mut pos = 0;
        skip_ps_nal(&buf, &mut pos, "AVCDecoderConfigurationRecord")
            .expect("長さ 2 の NAL を読み飛ばせること");
        assert_eq!(
            pos, 4,
            "長さフィールド 2 バイトと NAL 2 バイトの分だけ進むこと"
        );

        skip_ps_nal(&buf, &mut pos, "AVCDecoderConfigurationRecord")
            .expect("長さ 0 の NAL を読み飛ばせること");
        assert_eq!(pos, 6, "長さ 0 でも長さフィールドの 2 バイトだけ進むこと");

        let nal = read_ps_nal(&buf, &mut pos, "AVCDecoderConfigurationRecord")
            .expect("読み飛ばした次の NAL を読み出せること");
        assert_eq!(
            nal,
            vec![0xCC],
            "読み飛ばし後の位置から次の NAL を読めること"
        );
        assert_eq!(pos, buf.len(), "末尾まで読み出せること");

        // 末尾ちょうどの NAL も読み飛ばせる
        let exact = [0x00, 0x02, 0xAA, 0xBB];
        let mut pos = 0;
        skip_ps_nal(&exact, &mut pos, "AVCDecoderConfigurationRecord")
            .expect("末尾ちょうどの NAL を読み飛ばせること");
        assert_eq!(pos, exact.len(), "末尾ちょうどまで進むこと");
    }

    /// 長さフィールドが 2 バイトに満たない場合はエラーにする
    #[test]
    fn skip_ps_nal_rejects_truncated_length() {
        let buf: [u8; 0] = [];
        let mut pos = 0;
        let err = skip_ps_nal(&buf, &mut pos, "AVCDecoderConfigurationRecord")
            .expect_err("空の入力では長さフィールドを読めずエラーになること");
        match err {
            Error::Other(msg) => assert_eq!(
                msg, "AVCDecoderConfigurationRecord: truncated NAL length",
                "codec_label と切り詰めの種別を含むエラーメッセージであること"
            ),
            other => panic!("Error::Other を期待したが {other:?} だった"),
        }
    }

    /// NAL の長さが残りのバイト数を超える場合はエラーにする
    #[test]
    fn skip_ps_nal_rejects_truncated_payload() {
        let buf = [0x00, 0x04, 0xAA, 0xBB];
        let mut pos = 0;
        let err = skip_ps_nal(&buf, &mut pos, "AVCDecoderConfigurationRecord")
            .expect_err("長さ 4 の NAL に対して残りが 2 バイトしか無ければエラーになること");
        match err {
            Error::Other(msg) => assert_eq!(
                msg, "AVCDecoderConfigurationRecord: truncated NAL payload",
                "codec_label と切り詰めの種別を含むエラーメッセージであること"
            ),
            other => panic!("Error::Other を期待したが {other:?} だった"),
        }
    }
}
