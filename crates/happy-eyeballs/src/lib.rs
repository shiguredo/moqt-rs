#![no_std]
#![forbid(unsafe_code)]

//! Happy Eyeballs v3 の接続候補スケジューラ
//!
//! draft-ietf-happy-happyeyeballs-v3-06 のうち、接続候補の並びと接続試行の開始時刻を
//! 決める純粋な状態機械を提供する。I/O、DNS、ソケット、タイマー、非同期タスクは扱わない。
//! 呼び出し側が単調増加の時刻 (ミリ秒) と試行結果を渡し、状態機械が次に開始する候補や
//! 次回開始時刻を返す。
//!
//! - §5.3 (Sorting Destination Endpoints Within Groups): 宛先アドレスをアドレスファミリで
//!   交互に並べる。その前に RFC 6724 §6 の宛先アドレス選択 (Rule 6 / 7 / 8 / 10) を
//!   適用する。Rule 1〜5 と 9 は送信元アドレス等を必要とするため適用しない。先頭の
//!   アドレスのファミリを優先する (Preferred Address Family Count は既定 1、設定可能)
//! - §6 (Connection Attempts): 最初の候補を即座に開始し、以降は Connection Attempt Delay
//!   (既定 250 ms、最小 100 ms、最大 2 s) ごとに開始する。直前に開始した試行が明示的な
//!   エラーで失敗したときは、タイマーと 10 ms の下限を待たずに次の候補を開始する
//!   (SHOULD)。それより前に開始した試行が失敗したときは、より新しい試行が進行中で
//!   あるためタイマーをそのまま走らせる
//! - §6.1 (Determining successful connection establishment): 成功判定は呼び出し側が行う。
//!   状態機械は試行の成功・失敗を受け取り、最初の成功を勝者として返す
//!
//! DNS の非同期解決 (§4) と SVCB/HTTPS レコードの解釈 (§5.1 / §5.2 / §6.2 / §6.3) は
//! 対象外である。候補のトランスポート種別とアドレスは呼び出し側が決める。

extern crate alloc;

#[cfg(test)]
extern crate std;

use alloc::vec::Vec;
use core::cmp::Ordering;
use core::net::SocketAddr;
use core::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use core::time::Duration;

pub mod scheduler;

/// 連続する接続試行の開始間隔の絶対下限
///
/// draft-ietf-happy-happyeyeballs-v3-06 §6: "while a previous attempt is still in progress,
/// a subsequent connection MUST NOT be started within 10 milliseconds of that attempt."
///
/// この下限は前の試行が進行中のときの制約である。直前に開始した試行が明示的なエラーで
/// 失敗した場合は、同節がタイマーと 10 ms の下限を待たずに次の試行を開始すると定めており、
/// その経路では下限を課さない。
pub const HARD_MINIMUM_CONNECTION_ATTEMPT_DELAY: Duration = Duration::from_millis(10);

/// 設定できる Connection Attempt Delay の安全上限
///
/// 時刻の加算でオーバーフローしないための実装上の上限であり、
/// draft-ietf-happy-happyeyeballs-v3-06 §10 の推奨最大値 (2 秒) より十分に大きい。
/// 60 秒を超える値は 60 秒に丸める。
const MAXIMUM_ALLOWED_CONNECTION_ATTEMPT_DELAY: Duration = Duration::from_secs(60);

/// Happy Eyeballs v3 の設定
///
/// draft-ietf-happy-happyeyeballs-v3-06 §10 (Summary of Configurable Values) の値を
/// 保持する。既定値は同節の推奨値である。仕様の範囲外の値と、実装の安全上限
/// (60 秒) を超える値は [`Self::sanitized`] で丸める。
#[derive(Debug, Clone, PartialEq)]
pub struct Config {
    /// Connection Attempt Delay (§6 / §10)。既定 250 ms
    ///
    /// 次の候補を開始するまでの基準の待ち時間。実際の値は
    /// [`Self::minimum_connection_attempt_delay`] と
    /// [`Self::maximum_connection_attempt_delay`] の範囲に丸められる。
    pub connection_attempt_delay: Duration,
    /// Connection Attempt Delay の推奨最小値 (§6 / §10)。既定 100 ms
    ///
    /// 仕様の MUST である 10 ms より小さい値は
    /// [`HARD_MINIMUM_CONNECTION_ATTEMPT_DELAY`] に切り上げる。
    pub minimum_connection_attempt_delay: Duration,
    /// Connection Attempt Delay の推奨最大値 (§6 / §10)。既定 2 秒
    pub maximum_connection_attempt_delay: Duration,
    /// Connection Attempt Delay Multiplier (§6)。既定 1.0
    ///
    /// 進行中の試行が増えるたびにこの係数を累乗する。1.0 で一定、1.0 未満と有限でない
    /// 値は 1.0 に切り上げる。
    pub connection_attempt_delay_multiplier: f64,
    /// Preferred Address Family Count (§5.3)。既定 1
    ///
    /// 先頭のアドレスファミリを連続して試す数。0 は 1 に切り上げる。
    pub preferred_address_family_count: usize,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            connection_attempt_delay: Duration::from_millis(250),
            minimum_connection_attempt_delay: Duration::from_millis(100),
            maximum_connection_attempt_delay: Duration::from_secs(2),
            connection_attempt_delay_multiplier: 1.0,
            preferred_address_family_count: 1,
        }
    }
}

impl Config {
    /// 仕様の下限・上限に合わせて値を丸める
    ///
    /// 利用者が範囲外の値を設定しても、競争の途中で panic しないようにする。丸めた
    /// 結果は [`Self`] を返し、呼び出し側は競争の開始時に 1 度だけ使う。
    pub fn sanitized(mut self) -> Self {
        self.minimum_connection_attempt_delay = self
            .minimum_connection_attempt_delay
            .max(HARD_MINIMUM_CONNECTION_ATTEMPT_DELAY)
            .min(MAXIMUM_ALLOWED_CONNECTION_ATTEMPT_DELAY);
        self.maximum_connection_attempt_delay = self
            .maximum_connection_attempt_delay
            .max(self.minimum_connection_attempt_delay)
            .min(MAXIMUM_ALLOWED_CONNECTION_ATTEMPT_DELAY);
        self.connection_attempt_delay = self.connection_attempt_delay.clamp(
            self.minimum_connection_attempt_delay,
            self.maximum_connection_attempt_delay,
        );
        if !self.connection_attempt_delay_multiplier.is_finite()
            || self.connection_attempt_delay_multiplier < 1.0
        {
            self.connection_attempt_delay_multiplier = 1.0;
        }
        self.preferred_address_family_count = self.preferred_address_family_count.max(1);
        self
    }
}

/// 同じトランスポートで試すアドレスのグループ
///
/// 呼び出し側はトランスポートの優先順にグループを並べる。グループ内のアドレスは
/// `order_candidates` がアドレスファミリ交互の順序へ並べ替える。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CandidateGroup<C> {
    /// 接続経路を表す呼び出し側の値
    pub transport: C,
    /// その経路で試す接続先アドレス
    pub addrs: Vec<SocketAddr>,
}

/// 1 回の接続試行で試す、トランスポート種別と接続先アドレスの組
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Candidate<C> {
    /// 接続経路を表す呼び出し側の値
    pub transport: C,
    /// 接続先アドレス
    pub addr: SocketAddr,
}

/// RFC 6724 §2.1 の Default Policy Table
///
/// 各行は (プレフィックス, プレフィックス長, Precedence, Label) である。IPv4 アドレスは
/// IPv4-mapped (::ffff:a.b.c.d) としてこのテーブルを引く (§3.2)。
const DEFAULT_POLICY_TABLE: &[(u128, u8, u8, u8)] = &[
    // ::1/128
    (0x0000_0000_0000_0000_0000_0000_0000_0001, 128, 50, 0),
    // ::/0
    (0x0000_0000_0000_0000_0000_0000_0000_0000, 0, 40, 1),
    // ::ffff:0:0/96
    (0x0000_0000_0000_0000_0000_ffff_0000_0000, 96, 35, 4),
    // 2002::/16 (6to4)
    (0x2002_0000_0000_0000_0000_0000_0000_0000, 16, 30, 2),
    // 2001::/32 (Teredo)
    (0x2001_0000_0000_0000_0000_0000_0000_0000, 32, 5, 5),
    // fc00::/7 (Unique Local)
    (0xfc00_0000_0000_0000_0000_0000_0000_0000, 7, 3, 13),
    // ::/96 (IPv4-compatible)
    (0x0000_0000_0000_0000_0000_0000_0000_0000, 96, 1, 3),
    // fec0::/10 (Site-Local)
    (0xfec0_0000_0000_0000_0000_0000_0000_0000, 10, 1, 11),
    // 3ffe::/16 (6bone)
    (0x3ffe_0000_0000_0000_0000_0000_0000_0000, 16, 1, 12),
];

/// IPv6 の先頭 prefix_len ビットが一致するか
fn ipv6_prefix_matches(addr: u128, prefix: u128, prefix_len: u8) -> bool {
    if prefix_len == 0 {
        return true;
    }
    let shift = 128 - u32::from(prefix_len);
    (addr >> shift) == (prefix >> shift)
}

/// IPv4 アドレスを IPv4-mapped IPv6 アドレス (::ffff:a.b.c.d) に写す
///
/// RFC 6724 §3.2 のポリシーテーブル参照と、IPv4-mapped 入力の判定に使う。
fn ipv4_mapped_addr(v4: Ipv4Addr) -> Ipv6Addr {
    Ipv6Addr::from(0x0000_0000_0000_0000_0000_ffff_0000_0000_u128 | u128::from(v4.to_bits()))
}

/// RFC 6724 §2.1 のポリシーテーブルから (Precedence, Label) を引く
///
/// 最長一致のプレフィックスを採用する。IPv4 アドレスは IPv4-mapped として引く (§3.2)。
fn policy_for(addr: IpAddr) -> (u8, u8) {
    let bits = match addr {
        IpAddr::V4(v4) => ipv4_mapped_addr(v4).to_bits(),
        IpAddr::V6(v6) => v6.to_bits(),
    };
    let mut best: Option<(u8, u8, u8)> = None;
    for &(prefix, prefix_len, precedence, label) in DEFAULT_POLICY_TABLE {
        if !ipv6_prefix_matches(bits, prefix, prefix_len) {
            continue;
        }
        match best {
            Some((best_len, _, _)) if best_len >= prefix_len => {}
            _ => best = Some((prefix_len, precedence, label)),
        }
    }
    match best {
        Some((_, precedence, label)) => (precedence, label),
        None => (1, 0),
    }
}

/// RFC 6724 §3.1〜§3.4 のスコープ値
///
/// 送信元アドレスや到達性を必要としない範囲で、宛先アドレスから決まるスコープだけを
/// 実装する。Interface-Local (1) と Admin-Local (4) はこのクレートでは判定しない。
fn scope_for(addr: IpAddr) -> u8 {
    match addr {
        IpAddr::V4(v4) => ipv4_scope(v4),
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => ipv4_scope(v4),
            None => ipv6_scope(v6),
        },
    }
}

/// IPv4 のスコープ値
fn ipv4_scope(v4: Ipv4Addr) -> u8 {
    if v4.is_loopback() || v4.is_link_local() {
        2
    } else {
        14
    }
}

/// IPv6 のスコープ値
fn ipv6_scope(v6: Ipv6Addr) -> u8 {
    let bits = v6.to_bits();
    if bits == 1 {
        // ::1 (loopback) は link-local と同じスコープ
        2
    } else if ipv6_prefix_matches(bits, 0xfe80_0000_0000_0000_0000_0000_0000_0000, 10) {
        2
    } else if ipv6_prefix_matches(bits, 0xfec0_0000_0000_0000_0000_0000_0000_0000, 10) {
        5
    } else {
        14
    }
}

/// 6to4 / Teredo など、IPv4 をカプセル化した IPv6 アドレスか
///
/// RFC 6724 §6 Rule 7 の native transport 判定に使う。IPv4-mapped は IPv4 そのものとして
/// 扱うため native とする。
fn is_encapsulated(addr: IpAddr) -> bool {
    match addr {
        IpAddr::V4(_) => false,
        IpAddr::V6(v6) => {
            if v6.to_ipv4_mapped().is_some() {
                return false;
            }
            let bits = v6.to_bits();
            ipv6_prefix_matches(bits, 0x2002_0000_0000_0000_0000_0000_0000_0000, 16)
                || ipv6_prefix_matches(bits, 0x2001_0000_0000_0000_0000_0000_0000_0000, 32)
        }
    }
}

/// RFC 6724 §6 の宛先アドレス選択を、送信元アドレスを必要としない規則で比較する
///
/// 適用する規則:
/// - Rule 6: Prefer higher precedence (ポリシーテーブルの Precedence)
/// - Rule 7: Prefer native transport (6to4 / Teredo をカプセル化として扱う)
/// - Rule 8: Prefer smaller scope
/// - Rule 10: Otherwise, leave the order unchanged (呼び出し側の安定ソートで保つ)
///
/// Rule 1〜5 と 9 は送信元アドレス (Source(D))・到達性・deprecation・home/temporary 状態・
/// source label を必要とするため適用しない。OS の解決器と送信元アドレス選択に委ねる。
fn compare_destination_addresses(a: SocketAddr, b: SocketAddr) -> Ordering {
    let (precedence_a, _) = policy_for(a.ip());
    let (precedence_b, _) = policy_for(b.ip());
    precedence_b
        .cmp(&precedence_a)
        .then_with(|| is_encapsulated(a.ip()).cmp(&is_encapsulated(b.ip())))
        .then_with(|| scope_for(a.ip()).cmp(&scope_for(b.ip())))
}

/// 宛先アドレスを RFC 6724 §6 の規則で安定ソートする
///
/// draft-ietf-happy-happyeyeballs-v3-06 §5.3: 「First, the client MUST sort the endpoints
/// using Destination Address Selection ([RFC6724], Section 6).」
fn sort_destination_addresses(addrs: &[SocketAddr]) -> Vec<SocketAddr> {
    let mut sorted = addrs.to_vec();
    sorted.sort_by(|a, b| compare_destination_addresses(*a, *b));
    sorted
}

/// 候補グループを接続試行の順序に並べる
///
/// グループの順序は呼び出し側が渡したトランスポート優先順を保つ。各グループ内では
/// アドレスを RFC 6724 §6 でソートしてからアドレスファミリ交互の順序にし、重複した
/// アドレスを 1 つに畳む。
pub fn order_candidates<C: Copy>(
    groups: &[CandidateGroup<C>],
    config: &Config,
) -> Vec<Candidate<C>> {
    let mut candidates = Vec::new();
    for group in groups {
        for addr in
            interleave_address_families(&group.addrs, config.preferred_address_family_count.max(1))
        {
            candidates.push(Candidate {
                transport: group.transport,
                addr,
            });
        }
    }
    candidates
}

/// アドレスをアドレスファミリ交互の順序に並べる
///
/// 先頭のアドレスのファミリを優先し、`preferred_count` 個ずつ取り出したあと、もう一方の
/// ファミリから 1 個取り出す。同じアドレスの重複は除く。ファミリ内の順序は解決器が
/// 返した順序ではなく、RFC 6724 §6 の宛先アドレス選択 (Rule 6 / 7 / 8 / 10) を適用した
/// 順序になる。Rule 1〜5 と 9 は送信元アドレス等を必要とするため適用しない。
pub fn interleave_address_families(
    addrs: &[SocketAddr],
    preferred_count: usize,
) -> Vec<SocketAddr> {
    // draft-ietf-happy-happyeyeballs-v3-06 §5.3: RFC 6724 §6 で宛先をソートしてから
    // アドレスファミリを交互に配置する
    let sorted = sort_destination_addresses(addrs);
    // 同じアドレスが複数回返ることがあるため、最初の出現だけを残す
    let mut unique = Vec::new();
    for addr in sorted {
        if !unique.contains(&addr) {
            unique.push(addr);
        }
    }
    let Some(first) = unique.first().copied() else {
        return Vec::new();
    };
    let prefer_ipv6 = first.is_ipv6();

    let mut preferred = Vec::new();
    let mut other = Vec::new();
    for addr in unique {
        if addr.is_ipv6() == prefer_ipv6 {
            preferred.push(addr);
        } else {
            other.push(addr);
        }
    }

    let mut ordered = Vec::new();
    let mut preferred_iter = preferred.into_iter();
    let mut other_iter = other.into_iter();
    loop {
        let mut started = false;
        for _ in 0..preferred_count.max(1) {
            match preferred_iter.next() {
                Some(addr) => {
                    ordered.push(addr);
                    started = true;
                }
                None => break,
            }
        }
        if let Some(addr) = other_iter.next() {
            ordered.push(addr);
            started = true;
        }
        if !started {
            break;
        }
    }
    ordered
}

/// 進行中の試行数から次の Connection Attempt Delay を決める
///
/// §6 の Connection Attempt Delay Multiplier を適用し、推奨最小値と推奨最大値で挟む。
/// 乗算は `f64` で行い、極端な設定でも時刻計算がオーバーフローしないよう上限で飽和させる。
/// `config` は [`Config::sanitized`] 済みであること。
pub fn next_attempt_delay(in_flight: usize, config: &Config) -> Duration {
    let exponent = u32::try_from(in_flight.saturating_sub(1))
        .unwrap_or(u32::MAX)
        .min(31);
    // no_std の core には f64::powi が無いため、指数的に掛ける。指数は 31 以下に
    // 制限しており、乗算結果が無限大になっても後段の上限比較で飽和する
    let mut factor = 1.0f64;
    for _ in 0..exponent {
        factor *= config.connection_attempt_delay_multiplier;
    }
    let maximum = config.maximum_connection_attempt_delay.as_secs_f64();
    let seconds = (config.connection_attempt_delay.as_secs_f64() * factor).min(maximum);
    let delay =
        Duration::try_from_secs_f64(seconds).unwrap_or(config.maximum_connection_attempt_delay);
    delay.max(config.minimum_connection_attempt_delay)
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;
    use core::net::{IpAddr, Ipv4Addr, Ipv6Addr};

    fn v4(port: u16) -> SocketAddr {
        SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port)
    }

    fn v6(port: u16) -> SocketAddr {
        SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), port)
    }

    /// 既定値は draft-ietf-happy-happyeyeballs-v3-06 §10 の推奨値である
    #[test]
    fn default_config_matches_draft_values() {
        let config = Config::default();
        assert_eq!(config.connection_attempt_delay, Duration::from_millis(250));
        assert_eq!(
            config.minimum_connection_attempt_delay,
            Duration::from_millis(100)
        );
        assert_eq!(
            config.maximum_connection_attempt_delay,
            Duration::from_secs(2)
        );
        assert_eq!(config.connection_attempt_delay_multiplier, 1.0);
        assert_eq!(config.preferred_address_family_count, 1);
    }

    /// 範囲外の設定値は仕様の範囲に丸める
    #[test]
    fn config_sanitizes_out_of_range_values() {
        let config = Config {
            connection_attempt_delay: Duration::from_millis(1),
            minimum_connection_attempt_delay: Duration::from_millis(1),
            maximum_connection_attempt_delay: Duration::from_millis(0),
            connection_attempt_delay_multiplier: 0.5,
            preferred_address_family_count: 0,
        }
        .sanitized();
        assert_eq!(
            config.minimum_connection_attempt_delay,
            HARD_MINIMUM_CONNECTION_ATTEMPT_DELAY
        );
        assert_eq!(
            config.maximum_connection_attempt_delay,
            HARD_MINIMUM_CONNECTION_ATTEMPT_DELAY
        );
        assert_eq!(
            config.connection_attempt_delay,
            HARD_MINIMUM_CONNECTION_ATTEMPT_DELAY
        );
        assert_eq!(config.connection_attempt_delay_multiplier, 1.0);
        assert_eq!(config.preferred_address_family_count, 1);
    }

    /// 極端な Duration と倍率でも panic しない
    #[test]
    fn config_caps_extreme_values() {
        for multiplier in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            let config = Config {
                connection_attempt_delay: Duration::MAX,
                minimum_connection_attempt_delay: Duration::MAX,
                maximum_connection_attempt_delay: Duration::MAX,
                connection_attempt_delay_multiplier: multiplier,
                preferred_address_family_count: usize::MAX,
            }
            .sanitized();
            assert_eq!(
                config.minimum_connection_attempt_delay,
                Duration::from_secs(60)
            );
            assert_eq!(
                config.maximum_connection_attempt_delay,
                Duration::from_secs(60)
            );
            assert_eq!(config.connection_attempt_delay, Duration::from_secs(60));
            assert_eq!(config.connection_attempt_delay_multiplier, 1.0);
        }
    }

    /// 先頭のファミリを 1 個ずつ交互に並べる
    #[test]
    fn interleave_address_families_alternates() {
        let addrs = [v6(1), v6(2), v4(3), v4(4)];
        assert_eq!(
            interleave_address_families(&addrs, 1),
            vec![v6(1), v4(3), v6(2), v4(4)]
        );
    }

    /// Preferred Address Family Count が 2 なら先頭ファミリを 2 個ずつ取る
    #[test]
    fn interleave_address_families_uses_preferred_count() {
        let addrs = [v6(1), v6(2), v6(3), v4(4), v4(5)];
        assert_eq!(
            interleave_address_families(&addrs, 2),
            vec![v6(1), v6(2), v4(4), v6(3), v4(5)]
        );
    }

    /// 同じアドレスの重複を取り除く
    ///
    /// RFC 6724 §6 の Rule 6 により、IPv6 loopback (::1, precedence 50) が IPv4 loopback
    /// (127.0.0.1, IPv4-mapped precedence 35) より先になるため、入力の先頭が IPv4 でも
    /// 出力の先頭は IPv6 になる。
    #[test]
    fn interleave_address_families_removes_duplicates() {
        let addrs = [v4(1), v4(1), v6(2), v6(2), v4(3)];
        assert_eq!(
            interleave_address_families(&addrs, 1),
            vec![v6(2), v4(1), v4(3)]
        );
    }

    /// 1 ファミリだけなら順序を変えない
    #[test]
    fn interleave_address_families_keeps_single_family_order() {
        let addrs = [v4(1), v4(2), v4(3)];
        assert_eq!(interleave_address_families(&addrs, 1), addrs);
    }

    /// RFC 6724 §2.1 の Default Policy Table の Precedence と Label を引く
    ///
    /// IPv4 アドレスは IPv4-mapped としてテーブルを引く (§3.2)。最長一致のプレフィックスを
    /// 採用する。
    #[test]
    fn rfc6724_policy_table_matches_default_policy_table() {
        let cases = [
            (IpAddr::V6(Ipv6Addr::LOCALHOST), (50, 0), "::1/128"),
            (
                IpAddr::V6(Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, 1)),
                (40, 1),
                "::/0 (IPv6 global)",
            ),
            (
                IpAddr::V4(Ipv4Addr::new(8, 8, 8, 8)),
                (35, 4),
                "IPv4 global",
            ),
            (
                IpAddr::V6(ipv4_mapped_addr(Ipv4Addr::new(8, 8, 8, 8))),
                (35, 4),
                "IPv4-mapped global",
            ),
            (
                IpAddr::V6(Ipv6Addr::new(0x2002, 0, 0, 0, 0, 0, 0, 1)),
                (30, 2),
                "2002::/16 (6to4)",
            ),
            (
                IpAddr::V6(Ipv6Addr::new(0x2001, 0, 0, 0, 0, 0, 0, 1)),
                (5, 5),
                "2001::/32 (Teredo)",
            ),
            (
                IpAddr::V6(Ipv6Addr::new(0xfc00, 0, 0, 0, 0, 0, 0, 1)),
                (3, 13),
                "fc00::/7",
            ),
            (
                IpAddr::V6(Ipv6Addr::new(0, 0, 0, 0, 0, 0, 0xc000, 0x0201)),
                (1, 3),
                "::/96 (IPv4-compatible)",
            ),
            (
                IpAddr::V6(Ipv6Addr::new(0xfec0, 0, 0, 0, 0, 0, 0, 1)),
                (1, 11),
                "fec0::/10 (site-local)",
            ),
            (
                IpAddr::V6(Ipv6Addr::new(0x3ffe, 0, 0, 0, 0, 0, 0, 1)),
                (1, 12),
                "3ffe::/16",
            ),
        ];
        for (addr, expected, name) in cases {
            assert_eq!(
                policy_for(addr),
                expected,
                "{name} の Precedence / Label が Default Policy Table と一致すること"
            );
        }
    }

    /// RFC 6724 §3.1〜§3.4 の宛先スコープ値
    #[test]
    fn rfc6724_scope_matches_address_families() {
        let cases = [
            (IpAddr::V6(Ipv6Addr::LOCALHOST), 2, "IPv6 loopback"),
            (
                IpAddr::V6(Ipv6Addr::new(0xfe80, 0, 0, 0, 0, 0, 0, 1)),
                2,
                "IPv6 link-local",
            ),
            (
                IpAddr::V6(Ipv6Addr::new(0xfec0, 0, 0, 0, 0, 0, 0, 1)),
                5,
                "IPv6 site-local",
            ),
            (
                IpAddr::V6(Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, 1)),
                14,
                "IPv6 global",
            ),
            (IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1)), 2, "IPv4 loopback"),
            (
                IpAddr::V4(Ipv4Addr::new(169, 254, 1, 1)),
                2,
                "IPv4 link-local",
            ),
            (IpAddr::V4(Ipv4Addr::new(8, 8, 8, 8)), 14, "IPv4 global"),
            (
                IpAddr::V6(ipv4_mapped_addr(Ipv4Addr::new(127, 0, 0, 1))),
                2,
                "IPv4-mapped loopback",
            ),
            (
                IpAddr::V6(ipv4_mapped_addr(Ipv4Addr::new(8, 8, 8, 8))),
                14,
                "IPv4-mapped global",
            ),
        ];
        for (addr, expected, name) in cases {
            assert_eq!(
                scope_for(addr),
                expected,
                "{name} のスコープ値が一致すること"
            );
        }
    }

    /// RFC 6724 §6 Rule 6: Precedence が高い宛先を優先する
    #[test]
    fn rfc6724_rule6_prefers_higher_precedence() {
        let ipv6_global = SocketAddr::new(
            IpAddr::V6(Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, 1)),
            1,
        );
        let ipv4_global = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(8, 8, 8, 8)), 2);
        assert_eq!(
            sort_destination_addresses(&[ipv4_global, ipv6_global]),
            vec![ipv6_global, ipv4_global],
            "IPv6 global (precedence 40) が IPv4 global (35) より先になること"
        );
        assert_eq!(
            sort_destination_addresses(&[ipv6_global, ipv4_global]),
            vec![ipv6_global, ipv4_global],
            "入力順が逆でも IPv6 global が先になること"
        );
    }

    /// RFC 6724 §6 Rule 8: スコープが小さい宛先を優先する
    #[test]
    fn rfc6724_rule8_prefers_smaller_scope() {
        let ipv6_global = SocketAddr::new(
            IpAddr::V6(Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, 1)),
            1,
        );
        let ipv6_link_local =
            SocketAddr::new(IpAddr::V6(Ipv6Addr::new(0xfe80, 0, 0, 0, 0, 0, 0, 1)), 2);
        assert_eq!(
            sort_destination_addresses(&[ipv6_global, ipv6_link_local]),
            vec![ipv6_link_local, ipv6_global],
            "IPv6 link-local (scope 2) が global (14) より先になること"
        );

        let ipv4_global = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(8, 8, 8, 8)), 3);
        let ipv4_link_local = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(169, 254, 1, 1)), 4);
        assert_eq!(
            sort_destination_addresses(&[ipv4_global, ipv4_link_local]),
            vec![ipv4_link_local, ipv4_global],
            "IPv4 link-local (scope 2) が global (14) より先になること"
        );

        let ipv4_loopback = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 5);
        assert_eq!(
            sort_destination_addresses(&[ipv4_global, ipv4_loopback]),
            vec![ipv4_loopback, ipv4_global],
            "IPv4 loopback (scope 2) が global (14) より先になること"
        );

        // ::1 は precedence 50 の Rule 6 で global より先になる (スコープも 2)
        let ipv6_loopback = SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), 6);
        assert_eq!(
            sort_destination_addresses(&[ipv6_global, ipv6_loopback]),
            vec![ipv6_loopback, ipv6_global],
            "IPv6 loopback が global より先になること"
        );
    }

    /// RFC 6724 §6 Rule 10: 同等の宛先は元の順序を保つ
    #[test]
    fn rfc6724_rule10_keeps_original_order_for_equivalent_addresses() {
        let first_v6 = SocketAddr::new(
            IpAddr::V6(Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, 2)),
            1,
        );
        let second_v6 = SocketAddr::new(
            IpAddr::V6(Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, 1)),
            2,
        );
        assert_eq!(
            sort_destination_addresses(&[first_v6, second_v6]),
            vec![first_v6, second_v6],
            "同じ precedence / scope の IPv6 は入力順を保つこと"
        );

        let first_v4 = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(8, 8, 8, 8)), 3);
        let second_v4 = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(1, 1, 1, 1)), 4);
        assert_eq!(
            sort_destination_addresses(&[first_v4, second_v4]),
            vec![first_v4, second_v4],
            "同じ precedence / scope の IPv4 は入力順を保つこと"
        );
    }

    /// RFC 6724 §6 Rule 7: 6to4 / Teredo をカプセル化として扱い、IPv4-mapped は native とする
    #[test]
    fn rfc6724_rule7_classifies_encapsulated_addresses() {
        assert!(
            is_encapsulated(IpAddr::V6(Ipv6Addr::new(0x2002, 0, 0, 0, 0, 0, 0, 1))),
            "6to4 (2002::/16) はカプセル化であること"
        );
        assert!(
            is_encapsulated(IpAddr::V6(Ipv6Addr::new(0x2001, 0, 0, 0, 0, 0, 0, 1))),
            "Teredo (2001::/32) はカプセル化であること"
        );
        assert!(
            !is_encapsulated(IpAddr::V6(Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, 1))),
            "native IPv6 はカプセル化でないこと"
        );
        assert!(
            !is_encapsulated(IpAddr::V4(Ipv4Addr::new(8, 8, 8, 8))),
            "IPv4 は native であること"
        );
        assert!(
            !is_encapsulated(IpAddr::V6(ipv4_mapped_addr(Ipv4Addr::new(8, 8, 8, 8)))),
            "IPv4-mapped は native であること"
        );
    }

    /// IPv4-mapped の宛先は IPv4 のポリシーとスコープに従う
    #[test]
    fn rfc6724_ipv4_mapped_uses_ipv4_policy_and_scope() {
        let mapped_loopback = SocketAddr::new(IpAddr::V6(ipv4_mapped_addr(Ipv4Addr::LOCALHOST)), 1);
        let mapped_global =
            SocketAddr::new(IpAddr::V6(ipv4_mapped_addr(Ipv4Addr::new(8, 8, 8, 8))), 2);
        assert_eq!(
            policy_for(mapped_loopback.ip()),
            policy_for(IpAddr::V4(Ipv4Addr::LOCALHOST)),
            "IPv4-mapped のポリシーが IPv4 と同じであること"
        );
        assert_eq!(
            scope_for(mapped_loopback.ip()),
            2,
            "mapped loopback の scope"
        );
        assert_eq!(scope_for(mapped_global.ip()), 14, "mapped global の scope");
        assert_eq!(
            sort_destination_addresses(&[mapped_global, mapped_loopback]),
            vec![mapped_loopback, mapped_global],
            "mapped loopback が mapped global より先になること"
        );
    }

    /// トランスポートの優先順ごとに候補を並べる
    #[test]
    fn order_candidates_groups_by_transport() {
        let groups = vec![
            CandidateGroup {
                transport: 0u8,
                addrs: vec![v6(1), v4(2)],
            },
            CandidateGroup {
                transport: 1u8,
                addrs: vec![v6(3), v4(4)],
            },
        ];
        let candidates = order_candidates(&groups, &Config::default());
        assert_eq!(
            candidates,
            vec![
                Candidate {
                    transport: 0,
                    addr: v6(1)
                },
                Candidate {
                    transport: 0,
                    addr: v4(2)
                },
                Candidate {
                    transport: 1,
                    addr: v6(3)
                },
                Candidate {
                    transport: 1,
                    addr: v4(4)
                },
            ]
        );
    }

    /// order_candidates はグループ内のアドレスに RFC 6724 ソートを適用する
    ///
    /// 入力の先頭が IPv4 loopback でも、Rule 6 により IPv6 loopback (precedence 50) が
    /// IPv4 loopback (35) より先になる。
    #[test]
    fn order_candidates_applies_rfc6724_sorting() {
        let groups = vec![CandidateGroup {
            transport: 0u8,
            addrs: vec![v4(1), v6(2)],
        }];
        let candidates = order_candidates(&groups, &Config::default());
        assert_eq!(
            candidates,
            vec![
                Candidate {
                    transport: 0,
                    addr: v6(2),
                },
                Candidate {
                    transport: 0,
                    addr: v4(1),
                },
            ],
            "RFC 6724 で IPv6 loopback が IPv4 loopback より先になること"
        );
    }

    /// 倍率を適用し、最大値で飽和する
    #[test]
    fn next_attempt_delay_applies_multiplier() {
        let config = Config {
            connection_attempt_delay: Duration::from_millis(100),
            minimum_connection_attempt_delay: Duration::from_millis(100),
            maximum_connection_attempt_delay: Duration::from_secs(2),
            connection_attempt_delay_multiplier: 2.0,
            ..Config::default()
        }
        .sanitized();
        assert_eq!(next_attempt_delay(1, &config), Duration::from_millis(100));
        assert_eq!(next_attempt_delay(2, &config), Duration::from_millis(200));
        assert_eq!(next_attempt_delay(5, &config), Duration::from_millis(1600));
        assert_eq!(next_attempt_delay(6, &config), Duration::from_secs(2));
    }

    /// 基準値が最小値を下回る場合は最小値に切り上げる
    #[test]
    fn next_attempt_delay_raises_base_below_minimum() {
        let config = Config {
            connection_attempt_delay: Duration::from_millis(20),
            minimum_connection_attempt_delay: Duration::from_millis(100),
            maximum_connection_attempt_delay: Duration::from_secs(2),
            ..Config::default()
        }
        .sanitized();
        assert_eq!(next_attempt_delay(1, &config), Duration::from_millis(100));
    }
}
