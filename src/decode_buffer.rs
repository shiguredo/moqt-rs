//! インクリメンタルデコーダ共通の受信バッファ
//!
//! 受信データを `BytesMut` に積み、payload の取り出しでは `split_to` で先頭を
//! 切り出して `Bytes` として返す。返却した `Bytes` は受信バッファと同じ割り当てを
//! 共有するため、`take` のたびに payload をコピーしない。
//!
//! `Bytes` を受け取る `push_bytes` では、バッファが空なら入力を所有権ごと保持して
//! payload をスライスで切り出す。未処理のデータが残っている場合だけ `BytesMut` に
//! 追記する。
//!
//! 先頭のバイト列を連続したスライスとして見せる必要がある varint デコードとは
//! `available` がそのスライスを返すことで両立する。返却した `Bytes` を保持したまま
//! 次のデータを push すると、`BytesMut` が残りのバイト列を新しい割り当てへ移す場合が
//! ある。コピーオンライトのコストは計測済みで、`take` は受信バッファと割り当てを
//! 共有する契約とし、長く保持する呼び出し側が独立させる。

use bytes::{Buf, Bytes, BytesMut};
use core::mem;

/// インクリメンタルデコーダ用の受信バッファ
///
/// 受信した `Bytes` を所有権ごと保持するか、`BytesMut` に追記して保持する。
#[derive(Debug, Clone)]
pub(crate) enum DecodeBuffer {
    /// 受信入力を所有権ごと保持している状態
    Held(Bytes),
    /// 追記が必要になった受信バッファ
    Buf(BytesMut),
}

impl DecodeBuffer {
    /// 空のバッファを作成する
    pub(crate) fn new() -> Self {
        Self::Buf(BytesMut::new())
    }

    /// 受信データを末尾に追加する
    ///
    /// `BytesMut` の容量が不足する場合は、未消費のバイト列を新しい割り当てへ移す。
    /// 直前の `take` で返した `Bytes` が残っている場合は、その割り当てを共有できない
    /// ため、未消費分のコピーが発生し得る。
    pub(crate) fn push(&mut self, data: &[u8]) {
        if data.is_empty() {
            return;
        }
        match self {
            Self::Buf(buf) => buf.extend_from_slice(data),
            Self::Held(_) => {
                let current = mem::replace(self, Self::Buf(BytesMut::new()));
                if let Self::Held(bytes) = current {
                    let mut buf = BytesMut::from(bytes);
                    buf.extend_from_slice(data);
                    *self = Self::Buf(buf);
                }
            }
        }
    }

    /// 受信した `Bytes` を末尾に追加する
    ///
    /// バッファが空の場合は入力を所有権ごと保持し、payload を切り出すときに
    /// データをコピーしない。未処理のデータが残っている場合や保持中の入力がある
    /// 場合は `BytesMut` へ移して追記する。共有中の入力を移すときは新しい割り当て
    /// へ写し、容量が足りなければ追記でも再確保する。
    pub(crate) fn push_bytes(&mut self, data: Bytes) {
        if data.is_empty() {
            return;
        }
        if matches!(self, Self::Buf(buf) if buf.is_empty()) {
            // 空の追記バッファは捨て、入力を所有権ごと保持する
            *self = Self::Held(data);
            return;
        }
        match self {
            Self::Buf(buf) => buf.extend_from_slice(&data),
            Self::Held(_) => {
                let current = mem::replace(self, Self::Buf(BytesMut::new()));
                if let Self::Held(existing) = current {
                    let mut buf = BytesMut::from(existing);
                    buf.extend_from_slice(&data);
                    *self = Self::Buf(buf);
                }
            }
        }
    }

    /// 未消費のバイト列を返す
    pub(crate) fn available(&self) -> &[u8] {
        match self {
            Self::Held(bytes) => bytes.as_ref(),
            Self::Buf(buf) => buf.as_ref(),
        }
    }

    /// 未消費のバイト数を返す
    pub(crate) fn len(&self) -> usize {
        match self {
            Self::Held(bytes) => bytes.len(),
            Self::Buf(buf) => buf.len(),
        }
    }

    /// 未消費のバイト列が空かを返す
    pub(crate) fn is_empty(&self) -> bool {
        match self {
            Self::Held(_) => false,
            Self::Buf(buf) => buf.is_empty(),
        }
    }

    /// 先頭 `n` バイトを消費済みにする
    ///
    /// 呼び出し側は `n <= self.len()` を保証すること。先頭を `n` バイト進める。
    pub(crate) fn advance(&mut self, n: usize) {
        debug_assert!(n <= self.len(), "advance beyond buffered bytes");
        match self {
            Self::Held(bytes) => {
                bytes.advance(n);
                if bytes.is_empty() {
                    *self = Self::Buf(BytesMut::new());
                }
            }
            Self::Buf(buf) => {
                buf.advance(n);
            }
        }
    }

    /// 先頭 `n` バイトを `Bytes` として取り出して消費する
    ///
    /// ペイロードのように呼び出し側へ所有権ごと渡すデータに使う。返却した `Bytes` は
    /// 受信バッファと割り当てを共有するため、この時点で payload をコピーしない。
    /// 返却した `Bytes` を長く保持すると、受信バッファ全体の割り当てが残る。小さい
    /// payload を長く保持する呼び出し側は、必要に応じて独立した領域へ写すこと。
    /// バッファが `n` バイト未満の場合は何もせず `None` を返す。
    pub(crate) fn take(&mut self, n: usize) -> Option<Bytes> {
        if n > self.len() {
            return None;
        }
        match self {
            Self::Held(bytes) => {
                let taken = bytes.split_to(n);
                let empty = bytes.is_empty();
                if empty {
                    *self = Self::Buf(BytesMut::new());
                }
                Some(taken)
            }
            Self::Buf(buf) => Some(buf.split_to(n).freeze()),
        }
    }
}

impl Default for DecodeBuffer {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;

    /// 追加したデータがそのまま未消費列として見えること
    #[test]
    fn push_then_available_returns_all_bytes() {
        let mut buffer = DecodeBuffer::new();
        assert!(buffer.is_empty());
        buffer.push(&[1, 2, 3]);
        buffer.push(&[4]);
        assert_eq!(buffer.available(), &[1, 2, 3, 4]);
        assert_eq!(buffer.len(), 4);
        assert!(!buffer.is_empty());
    }

    /// 消費した分だけ先頭が進み、残りは変わらないこと
    #[test]
    fn advance_keeps_remaining_bytes() {
        let mut buffer = DecodeBuffer::new();
        buffer.push(&[1, 2, 3, 4, 5]);
        buffer.advance(2);
        assert_eq!(buffer.available(), &[3, 4, 5]);
        assert_eq!(buffer.len(), 3);
        buffer.advance(3);
        assert!(buffer.is_empty());
        assert_eq!(buffer.available(), &[] as &[u8]);
    }

    /// 全消費後に追加すると、前回の内容が残らないこと
    #[test]
    fn push_after_full_consume_reuses_empty_buffer() {
        let mut buffer = DecodeBuffer::new();
        buffer.push(&[1, 2, 3]);
        buffer.advance(3);
        buffer.push(&[9]);
        assert_eq!(buffer.available(), &[9]);
    }

    /// 追記バッファを消費し切った後に `Bytes` を渡すと、追記バッファの割り当てを残さないこと
    #[test]
    fn push_bytes_after_full_consume_drops_append_buffer() {
        let mut buffer = DecodeBuffer::new();
        buffer.push(&[1, 2, 3]);
        buffer.advance(3);
        assert!(matches!(buffer, DecodeBuffer::Buf(_)));
        let input = Bytes::from(vec![4u8, 5]);
        let ptr = input.as_ptr();
        buffer.push_bytes(input);
        assert!(matches!(buffer, DecodeBuffer::Held(_)));
        assert_eq!(buffer.available().as_ptr(), ptr);
    }

    /// 一部を消費した後に push しても、未消費のバイト列が保たれること
    #[test]
    fn push_after_partial_consume_keeps_remaining() {
        let mut buffer = DecodeBuffer::new();
        buffer.push(&[7u8; 8]);
        buffer.advance(5);
        buffer.push(&[8]);
        assert_eq!(buffer.available(), &[7, 7, 7, 8]);
    }

    /// `take` が先頭から指定長を取り出し、残りを保つこと
    #[test]
    fn take_returns_prefix_and_keeps_remainder() {
        let mut buffer = DecodeBuffer::new();
        buffer.push(&[1, 2, 3, 4]);
        assert_eq!(buffer.take(2), Some(Bytes::from_static(&[1, 2])));
        assert_eq!(buffer.available(), &[3, 4]);
        assert_eq!(buffer.take(3), None);
        assert_eq!(buffer.available(), &[3, 4]);
    }

    /// `take` で返した `Bytes` が、その後の push の影響を受けないこと
    #[test]
    fn taken_bytes_survive_subsequent_push() {
        let mut buffer = DecodeBuffer::new();
        buffer.push(&[1, 2, 3, 4]);
        let taken = buffer.take(2).expect("take できること");
        buffer.push(&[5, 6]);
        assert_eq!(&taken[..], &[1, 2]);
        assert_eq!(buffer.available(), &[3, 4, 5, 6]);
    }

    /// 空のバッファに `Bytes` を渡すと、入力をコピーせず保持すること
    #[test]
    fn push_bytes_when_empty_keeps_input_allocation() {
        let input = Bytes::from(vec![1u8, 2, 3, 4]);
        let input_ptr = input.as_ref().as_ptr();
        let mut buffer = DecodeBuffer::new();
        buffer.push_bytes(input);
        assert!(matches!(buffer, DecodeBuffer::Held(_)));
        assert_eq!(buffer.available().as_ptr(), input_ptr);
        let taken = buffer.take(2).expect("take できること");
        assert_eq!(taken.as_ref().as_ptr(), input_ptr);
        assert_eq!(&taken[..], &[1, 2]);
        assert_eq!(buffer.available(), &[3, 4]);
    }

    /// `Bytes` を保持したまま一部を消費し、さらに `Bytes` を追加しても未消費列が保たれること
    #[test]
    fn push_bytes_after_partial_consume_keeps_remaining() {
        let mut buffer = DecodeBuffer::new();
        buffer.push_bytes(Bytes::from(vec![7u8; 8]));
        buffer.advance(5);
        buffer.push_bytes(Bytes::from(vec![8u8]));
        assert_eq!(buffer.available(), &[7, 7, 7, 8]);
    }

    /// `push` で積んだ `BytesMut` に `push_bytes` で追記できること
    #[test]
    fn push_bytes_after_push_appends_to_buffer() {
        let mut buffer = DecodeBuffer::new();
        buffer.push(&[1, 2]);
        buffer.push_bytes(Bytes::from(vec![3u8, 4]));
        assert_eq!(buffer.available(), &[1, 2, 3, 4]);
        let taken = buffer.take(2).expect("take できること");
        assert_eq!(&taken[..], &[1, 2]);
        assert_eq!(buffer.available(), &[3, 4]);
    }

    /// `Bytes` を消費し切った後の `push_bytes` が新しい入力を保持すること
    #[test]
    fn push_bytes_after_full_consume_holds_new_input() {
        let mut buffer = DecodeBuffer::new();
        buffer.push_bytes(Bytes::from(vec![1u8, 2]));
        buffer.advance(2);
        let input = Bytes::from(vec![3u8, 4, 5]);
        let input_ptr = input.as_ref().as_ptr();
        buffer.push_bytes(input);
        assert_eq!(buffer.available().as_ptr(), input_ptr);
        assert_eq!(buffer.available(), &[3, 4, 5]);
    }

    /// 共有中の `Bytes` から切り出した残りへ追記すると、新しい領域へ写して連結すること
    #[test]
    fn push_bytes_after_take_materializes_shared_input() {
        let input = Bytes::from(vec![1u8, 2, 3, 4]);
        let input_start = input.as_ptr() as usize;
        let input_end = input_start + input.len();
        let _keep_shared = input.clone();
        let mut buffer = DecodeBuffer::new();
        buffer.push_bytes(input);
        let taken = buffer.take(2).expect("take できること");
        assert_eq!(&taken[..], &[1, 2]);
        buffer.push_bytes(Bytes::from(vec![5u8, 6]));
        let available = buffer.available();
        assert_eq!(available, &[3, 4, 5, 6]);
        let start = available.as_ptr() as usize;
        assert!(
            start < input_start || start >= input_end,
            "共有中の入力は写して独立させること"
        );
    }

    /// `push` で積んだバッファから `take` で切り出しても、割り当てを共有すること
    #[test]
    fn take_from_append_buffer_shares_allocation() {
        let mut buffer = DecodeBuffer::new();
        buffer.push(&[1, 2, 3, 4]);
        let start = buffer.available().as_ptr() as usize;
        let taken = buffer.take(2).expect("take できること");
        assert_eq!(taken.as_ref().as_ptr() as usize, start);
        assert_eq!(&taken[..], &[1, 2]);
        assert_eq!(buffer.available(), &[3, 4]);
    }

    /// 共有されていない `Bytes` の残りへ追記すると、既存の割り当てを再利用すること
    #[test]
    fn push_after_advance_reuses_unique_input_allocation() {
        let input = Bytes::from(vec![1u8, 2, 3, 4]);
        let start = input.as_ptr() as usize;
        let end = start + input.len();
        let mut buffer = DecodeBuffer::new();
        buffer.push_bytes(input);
        buffer.advance(2);
        buffer.push(&[5, 6]);
        let available = buffer.available();
        assert_eq!(available, &[3, 4, 5, 6]);
        assert!(
            available.as_ptr() as usize >= start && (available.as_ptr() as usize) < end,
            "共有されていない入力の割り当てを再利用すること"
        );
    }

    /// `Bytes` を保持している状態でスライスを追加しても、未消費列が保たれること
    #[test]
    fn push_slice_after_bytes_keeps_remaining() {
        let mut buffer = DecodeBuffer::new();
        buffer.push_bytes(Bytes::from(vec![1u8, 2, 3]));
        buffer.advance(1);
        buffer.push(&[4, 5]);
        assert_eq!(buffer.available(), &[2, 3, 4, 5]);
    }
}
