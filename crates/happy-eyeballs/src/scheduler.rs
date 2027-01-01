//! 接続試行の開始時刻と勝者を決める Sans I/O 状態機械
//!
//! 時刻は呼び出し側が渡す単調増加のミリ秒だけを使う。状態機械は現在時刻を読まず、
//! ソケット、タイマー、タスクを所有しない。
//!
//! 失敗時の挙動は draft-ietf-happy-happyeyeballs-v3-06 §6 に従う。直前に開始した試行が
//! 明示的なエラーで失敗したときは、`Next Connection Attempt Timer` と 10 ms の下限を
//! 待たずに次の候補を開始する。それより前に開始した試行が失敗したときは、より新しい
//! 試行が進行中であるためタイマーをそのまま走らせる。
//!
//! 同節の 10 ms の下限は「前の試行が進行中のとき」の MUST である。呼び出し側が
//! [`Event::Failed`] を渡す時点でその試行はすでに終了しており、進行中の試行は無いものとして
//! 扱えるため、本実装は失敗の要因 (経路エラー、TCP RST、タイムアウト) を区別せず、直前に
//! 開始した試行の失敗では次の候補を即座に開始する。要因ごとの区別が必要になった場合は、
//! 呼び出し側が失敗の種別を判定して別のイベントとして渡す設計にする。

use alloc::vec::Vec;
use core::time::Duration;

use crate::{Candidate, CandidateGroup, Config, next_attempt_delay, order_candidates};

/// 呼び出し側が渡す単調増加の時刻 (ミリ秒)
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Timestamp(u64);

impl Timestamp {
    /// ミリ秒から時刻を作る
    pub const fn from_millis(millis: u64) -> Self {
        Self(millis)
    }

    /// ミリ秒表現を返す
    pub const fn as_millis(self) -> u64 {
        self.0
    }

    /// Duration を加算する。オーバーフローする場合は `u64::MAX` に飽和させる
    fn saturating_add(self, duration: Duration) -> Self {
        let millis = u64::try_from(duration.as_millis()).unwrap_or(u64::MAX);
        Self(self.0.saturating_add(millis))
    }
}

/// 状態機械への入力
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Event {
    /// タイマーが満了した
    Timer {
        /// 現在時刻
        now: Timestamp,
    },
    /// 候補のトランスポート確立に成功した
    Succeeded {
        /// 成功した候補のインデックス
        index: usize,
    },
    /// 候補のトランスポート確立に失敗した
    ///
    /// ローカルの経路エラー (到達不能なネットワーク、ICMP エラー) や TCP RST など、
    /// 明示的なエラーで試行が終わったことを表す。draft-ietf-happy-happyeyeballs-v3-06 §6 は、
    /// 直前に開始した試行がこの形で失敗したときに次の試行をタイマーより先に開始すること
    /// (SHOULD) と、それより前に開始した試行の失敗ではタイマーを維持することを定める。
    Failed {
        /// 失敗した候補のインデックス
        index: usize,
        /// 現在時刻
        now: Timestamp,
    },
}

/// 状態機械からの出力
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action<C> {
    /// 候補の試行を開始する
    Start {
        /// 開始する候補のインデックス
        index: usize,
        /// 開始する候補
        candidate: Candidate<C>,
    },
    /// 次回開始時刻まで待つ
    WaitUntil {
        /// 次回開始時刻
        deadline: Timestamp,
    },
    /// 勝者が確定した。残りの試行を中断する
    Winner {
        /// 勝者のインデックス
        index: usize,
        /// 勝者の候補
        candidate: Candidate<C>,
    },
    /// すべての候補が失敗した
    Failed {
        /// 候補順で最も先頭の失敗のインデックス
        index: usize,
        /// その候補
        candidate: Candidate<C>,
    },
    /// 候補が 1 つも無い
    NoCandidates,
    /// 次に取る行動は無い。進行中の試行の結果を待つ
    None,
}

/// 状態機械のエラー
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    /// 開始前にイベントを受け取った
    NotStarted,
    /// 開始済みの状態機械をもう一度開始しようとした
    AlreadyStarted,
    /// 終了済みの状態機械へイベントを渡した
    AlreadyFinished,
    /// 候補のインデックスが範囲外
    InvalidIndex,
    /// 進行中でない候補の結果を受け取った
    NotInFlight,
}

/// 競争の状態
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    /// まだ開始していない
    NotStarted,
    /// 競争中
    Running,
    /// 勝者が確定した
    Won,
    /// すべて失敗した
    Failed,
}

/// 候補の試行状態
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AttemptState {
    /// まだ開始していない
    Pending,
    /// 進行中
    InFlight,
    /// 成功した
    Succeeded,
    /// 失敗した
    Failed,
}

/// Happy Eyeballs v3 の接続試行スケジューラ
///
/// `C` は呼び出し側が決めたトランスポート種別である。状態機械は `C` の意味を解釈せず、
/// `CandidateGroup` の順序をトランスポートの優先順として扱う。
#[derive(Debug)]
pub struct Scheduler<C> {
    config: Config,
    candidates: Vec<Candidate<C>>,
    states: Vec<AttemptState>,
    phase: Phase,
    next_index: usize,
    in_flight: usize,
    next_start_at: Option<Timestamp>,
    best_failure: Option<usize>,
}

impl<C: Copy> Scheduler<C> {
    /// 候補グループと設定からスケジューラを作る
    ///
    /// 設定は [`Config::sanitized`] で丸めてから保持する。候補が空の場合は
    /// [`Self::start`] が [`Action::NoCandidates`] を返す。
    pub fn new(groups: &[CandidateGroup<C>], config: Config) -> Self {
        let config = config.sanitized();
        let candidates = order_candidates(groups, &config);
        let mut states = Vec::new();
        states.resize(candidates.len(), AttemptState::Pending);
        Self {
            config,
            candidates,
            states,
            phase: Phase::NotStarted,
            next_index: 0,
            in_flight: 0,
            next_start_at: None,
            best_failure: None,
        }
    }

    /// 競争を開始し、最初の候補の試行を返す
    ///
    /// # Errors
    ///
    /// すでに開始済みの場合は [`Error::AlreadyStarted`] を返す。
    pub fn start(&mut self, now: Timestamp) -> Result<Action<C>, Error> {
        if self.phase != Phase::NotStarted {
            return Err(Error::AlreadyStarted);
        }
        if self.candidates.is_empty() {
            self.phase = Phase::Failed;
            return Ok(Action::NoCandidates);
        }
        self.phase = Phase::Running;
        Ok(self
            .start_next(now)
            .expect("空でない候補リストは候補を開始すること"))
    }

    /// イベントを処理し、次に取る行動を返す
    ///
    /// # Errors
    ///
    /// 開始前、終了後、範囲外のインデックス、進行中でない候補の結果を受け取った場合は
    /// エラーになる。
    pub fn handle(&mut self, event: Event) -> Result<Action<C>, Error> {
        match self.phase {
            Phase::NotStarted => return Err(Error::NotStarted),
            Phase::Won | Phase::Failed => return Err(Error::AlreadyFinished),
            Phase::Running => {}
        }
        match event {
            Event::Timer { now } => self.on_timer(now),
            Event::Succeeded { index } => self.on_succeeded(index),
            Event::Failed { index, now } => self.on_failed(index, now),
        }
    }

    /// 次回開始時刻を返す
    ///
    /// `None` の場合は、進行中の試行の結果を待つか、競争が終了している。
    pub fn next_deadline(&self) -> Option<Timestamp> {
        self.next_start_at
    }

    /// 候補の総数を返す
    pub fn candidate_count(&self) -> usize {
        self.candidates.len()
    }

    /// 次に開始する候補を開始する
    fn start_next(&mut self, now: Timestamp) -> Option<Action<C>> {
        if self.next_index >= self.candidates.len() {
            self.next_start_at = None;
            return None;
        }
        let index = self.next_index;
        self.states[index] = AttemptState::InFlight;
        self.next_index += 1;
        self.in_flight += 1;
        self.schedule_next(now);
        Some(Action::Start {
            index,
            candidate: self.candidates[index],
        })
    }

    /// 次の候補の開始時刻を設定する
    fn schedule_next(&mut self, now: Timestamp) {
        if self.next_index >= self.candidates.len() {
            self.next_start_at = None;
            return;
        }
        let delay = next_attempt_delay(self.in_flight, &self.config);
        self.next_start_at = Some(now.saturating_add(delay));
    }

    /// タイマー満了を処理する
    fn on_timer(&mut self, now: Timestamp) -> Result<Action<C>, Error> {
        let Some(deadline) = self.next_start_at else {
            return Ok(Action::None);
        };
        if now < deadline {
            return Ok(Action::WaitUntil { deadline });
        }
        match self.start_next(now) {
            Some(action) => Ok(action),
            None => Ok(Action::None),
        }
    }

    /// 試行の成功を処理する
    fn on_succeeded(&mut self, index: usize) -> Result<Action<C>, Error> {
        self.ensure_in_flight(index)?;
        self.states[index] = AttemptState::Succeeded;
        self.in_flight -= 1;
        self.phase = Phase::Won;
        self.next_start_at = None;
        Ok(Action::Winner {
            index,
            candidate: self.candidates[index],
        })
    }

    /// 試行の失敗を処理する
    fn on_failed(&mut self, index: usize, now: Timestamp) -> Result<Action<C>, Error> {
        self.ensure_in_flight(index)?;
        self.states[index] = AttemptState::Failed;
        self.in_flight -= 1;
        self.best_failure = Some(match self.best_failure {
            Some(best) => best.min(index),
            None => index,
        });

        if self.next_index >= self.candidates.len() && self.in_flight == 0 {
            self.phase = Phase::Failed;
            self.next_start_at = None;
            let best = self
                .best_failure
                .expect("失敗した候補が 1 つ以上記録されること");
            return Ok(Action::Failed {
                index: best,
                candidate: self.candidates[best],
            });
        }

        // draft-ietf-happy-happyeyeballs-v3-06 §6: 直前に開始した試行が明示的なエラーで
        // 失敗したときは、タイマーと 10 ms の下限を待たずに次の候補を開始し、タイマーを
        // 新しい遅延で設定し直す。候補の末尾に達していた場合はタイマーを止める
        // (`start_next` が `next_start_at` を `None` にする)。
        if self.next_index.checked_sub(1) == Some(index) {
            return Ok(self.start_next(now).unwrap_or(Action::None));
        }

        // より新しい試行が進行中に、それより前に開始した試行が失敗した場合は、タイマーを
        // そのまま走らせる (同節)。失敗した試行の結果は勝敗の判定にだけ使う。
        match self.next_start_at {
            Some(deadline) => Ok(Action::WaitUntil { deadline }),
            None => Ok(Action::None),
        }
    }

    /// 候補が進行中であることを確認する
    fn ensure_in_flight(&self, index: usize) -> Result<(), Error> {
        let Some(state) = self.states.get(index) else {
            return Err(Error::InvalidIndex);
        };
        if *state != AttemptState::InFlight {
            return Err(Error::NotInFlight);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;
    use core::net::{IpAddr, Ipv4Addr};

    fn addr(port: u16) -> core::net::SocketAddr {
        core::net::SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port)
    }

    fn groups(count: u16) -> Vec<CandidateGroup<u8>> {
        let mut addrs = Vec::new();
        for port in 1..=count {
            addrs.push(addr(port));
        }
        vec![CandidateGroup {
            transport: 0u8,
            addrs,
        }]
    }

    fn config() -> Config {
        Config {
            connection_attempt_delay: Duration::from_millis(250),
            minimum_connection_attempt_delay: Duration::from_millis(100),
            maximum_connection_attempt_delay: Duration::from_secs(2),
            ..Config::default()
        }
    }

    /// 空の候補では開始時に NoCandidates を返す
    #[test]
    fn empty_candidates_return_no_candidates() {
        let mut scheduler = Scheduler::<u8>::new(&[], Config::default());
        assert_eq!(
            scheduler.start(Timestamp::from_millis(0)),
            Ok(Action::NoCandidates)
        );
    }

    /// 最初の候補を即座に開始し、次の候補をタイマーで開始する
    #[test]
    fn starts_first_candidate_and_then_timer_candidate() {
        let mut scheduler = Scheduler::new(&groups(2), config());
        let action = scheduler
            .start(Timestamp::from_millis(0))
            .expect("start の呼び出しに成功すること");
        assert_eq!(
            action,
            Action::Start {
                index: 0,
                candidate: Candidate {
                    transport: 0,
                    addr: addr(1)
                }
            }
        );
        assert_eq!(scheduler.next_deadline(), Some(Timestamp::from_millis(250)));

        let action = scheduler
            .handle(Event::Timer {
                now: Timestamp::from_millis(250),
            })
            .expect("timer イベントの処理に成功すること");
        assert_eq!(
            action,
            Action::Start {
                index: 1,
                candidate: Candidate {
                    transport: 0,
                    addr: addr(2)
                }
            }
        );
        assert_eq!(scheduler.next_deadline(), None);
    }

    /// 直前に開始した試行の失敗では、タイマーを待たずに次の候補を開始する
    ///
    /// draft-ietf-happy-happyeyeballs-v3-06 §6: "If the most recently started connection
    /// attempt fails with an explicit error before the Next Connection Attempt Timer fires
    /// ..., the client SHOULD start the next connection attempt immediately without waiting
    /// for the timer or the 10-millisecond lower bound"。
    #[test]
    fn failure_of_the_latest_attempt_starts_the_next_immediately() {
        let mut scheduler = Scheduler::new(&groups(3), config());
        scheduler
            .start(Timestamp::from_millis(0))
            .expect("start の呼び出しに成功すること");
        assert_eq!(scheduler.next_deadline(), Some(Timestamp::from_millis(250)));

        let action = scheduler
            .handle(Event::Failed {
                index: 0,
                now: Timestamp::from_millis(20),
            })
            .expect("failed イベントの処理に成功すること");
        assert_eq!(
            action,
            Action::Start {
                index: 1,
                candidate: Candidate {
                    transport: 0,
                    addr: addr(2)
                }
            },
            "直前に開始した試行の失敗では待たずに次を開始すること"
        );
        // タイマーは新しい開始時刻から設定し直す
        assert_eq!(scheduler.next_deadline(), Some(Timestamp::from_millis(270)));
    }

    /// 直前の試行が失敗した直後でも 10 ms の下限を待たない
    ///
    /// 同節はタイマーと 10 ms の下限の両方を待たないと定める。下限は「前の試行が進行中の
    /// とき」の制約であり、直前に開始した試行が失敗した場合は適用されない。
    #[test]
    fn failure_of_the_latest_attempt_ignores_the_hard_minimum_delay() {
        let mut scheduler = Scheduler::new(&groups(2), config());
        scheduler
            .start(Timestamp::from_millis(0))
            .expect("start の呼び出しに成功すること");
        let action = scheduler
            .handle(Event::Failed {
                index: 0,
                now: Timestamp::from_millis(1),
            })
            .expect("failed イベントの処理に成功すること");
        assert_eq!(
            action,
            Action::Start {
                index: 1,
                candidate: Candidate {
                    transport: 0,
                    addr: addr(2)
                }
            },
            "10 ms の下限を待たずに開始すること"
        );
    }

    /// より新しい試行の進行中に古い試行が失敗しても、タイマーを変えない
    ///
    /// 同節: "When an earlier attempt fails while a more recent attempt is still in
    /// progress, the timer continues running normally."。
    #[test]
    fn failure_of_an_earlier_attempt_keeps_the_timer() {
        let mut scheduler = Scheduler::new(&groups(3), config());
        scheduler
            .start(Timestamp::from_millis(0))
            .expect("start の呼び出しに成功すること");
        scheduler
            .handle(Event::Timer {
                now: Timestamp::from_millis(250),
            })
            .expect("timer イベントの処理に成功すること");
        assert_eq!(scheduler.next_deadline(), Some(Timestamp::from_millis(500)));

        // 直前の開始は index 1 であるため、index 0 の失敗ではタイマーを動かさない
        let action = scheduler
            .handle(Event::Failed {
                index: 0,
                now: Timestamp::from_millis(260),
            })
            .expect("failed イベントの処理に成功すること");
        assert_eq!(
            action,
            Action::WaitUntil {
                deadline: Timestamp::from_millis(500)
            },
            "古い試行の失敗ではタイマーを維持すること"
        );
        assert_eq!(scheduler.next_deadline(), Some(Timestamp::from_millis(500)));
    }

    /// 候補を使い切った後に直前に開始した試行が失敗しても、進行中の試行を待つ
    #[test]
    fn failure_after_the_last_candidate_waits_for_the_remaining_attempt() {
        let mut scheduler = Scheduler::new(&groups(2), config());
        scheduler
            .start(Timestamp::from_millis(0))
            .expect("start の呼び出しに成功すること");
        scheduler
            .handle(Event::Timer {
                now: Timestamp::from_millis(250),
            })
            .expect("timer イベントの処理に成功すること");
        let action = scheduler
            .handle(Event::Failed {
                index: 1,
                now: Timestamp::from_millis(260),
            })
            .expect("failed イベントの処理に成功すること");
        assert_eq!(
            action,
            Action::None,
            "進行中の試行が残っていれば全滅にしないこと"
        );
        assert_eq!(scheduler.next_deadline(), None);

        let action = scheduler
            .handle(Event::Succeeded { index: 0 })
            .expect("succeeded イベントの処理に成功すること");
        assert_eq!(
            action,
            Action::Winner {
                index: 0,
                candidate: Candidate {
                    transport: 0,
                    addr: addr(1)
                }
            }
        );
    }

    /// 最初の成功を勝者として返す
    #[test]
    fn first_success_wins() {
        let mut scheduler = Scheduler::new(&groups(2), config());
        scheduler
            .start(Timestamp::from_millis(0))
            .expect("start の呼び出しに成功すること");
        let action = scheduler
            .handle(Event::Succeeded { index: 0 })
            .expect("succeeded イベントの処理に成功すること");
        assert_eq!(
            action,
            Action::Winner {
                index: 0,
                candidate: Candidate {
                    transport: 0,
                    addr: addr(1)
                }
            }
        );
        assert_eq!(
            scheduler.handle(Event::Timer {
                now: Timestamp::from_millis(250)
            }),
            Err(Error::AlreadyFinished)
        );
    }

    /// 全候補の失敗では候補順で先頭の失敗を返す
    #[test]
    fn all_failed_returns_preferred_failure() {
        let mut scheduler = Scheduler::new(&groups(2), config());
        scheduler
            .start(Timestamp::from_millis(0))
            .expect("start の呼び出しに成功すること");
        scheduler
            .handle(Event::Failed {
                index: 0,
                now: Timestamp::from_millis(20),
            })
            .expect("failed イベントの処理に成功すること");
        let action = scheduler
            .handle(Event::Failed {
                index: 1,
                now: Timestamp::from_millis(110),
            })
            .expect("failed イベントの処理に成功すること");
        assert_eq!(
            action,
            Action::Failed {
                index: 0,
                candidate: Candidate {
                    transport: 0,
                    addr: addr(1)
                }
            }
        );
    }

    /// 早すぎるタイマーは同じ時刻で待ち直す
    #[test]
    fn early_timer_returns_same_deadline() {
        let mut scheduler = Scheduler::new(&groups(2), config());
        scheduler
            .start(Timestamp::from_millis(0))
            .expect("start の呼び出しに成功すること");
        let action = scheduler
            .handle(Event::Timer {
                now: Timestamp::from_millis(10),
            })
            .expect("timer イベントの処理に成功すること");
        assert_eq!(
            action,
            Action::WaitUntil {
                deadline: Timestamp::from_millis(250)
            }
        );
    }

    /// 範囲外のインデックスはエラーにする
    #[test]
    fn invalid_index_is_rejected() {
        let mut scheduler = Scheduler::new(&groups(1), config());
        scheduler
            .start(Timestamp::from_millis(0))
            .expect("start の呼び出しに成功すること");
        assert_eq!(
            scheduler.handle(Event::Succeeded { index: 1 }),
            Err(Error::InvalidIndex)
        );
    }

    /// 開始前のイベントはエラーにする
    #[test]
    fn event_before_start_is_rejected() {
        let mut scheduler = Scheduler::new(&groups(1), config());
        assert_eq!(
            scheduler.handle(Event::Succeeded { index: 0 }),
            Err(Error::NotStarted)
        );
    }

    /// 開始済みの状態機械を再度開始できない
    #[test]
    fn double_start_is_rejected() {
        let mut scheduler = Scheduler::new(&groups(1), config());
        scheduler
            .start(Timestamp::from_millis(0))
            .expect("start の呼び出しに成功すること");
        assert_eq!(
            scheduler.start(Timestamp::from_millis(1)),
            Err(Error::AlreadyStarted)
        );
    }

    /// まだ開始していない候補への成功・失敗は NotInFlight にする
    ///
    /// 候補 1 はタイマー満了まで Pending のままである。Pending の候補への結果は
    /// `ensure_in_flight` が拒否し、試行状態やタイマーを変化させない。拒否後も
    /// タイマーで候補 1 を開始できることを確認する。
    #[test]
    fn result_for_a_pending_candidate_is_rejected() {
        let mut scheduler = Scheduler::new(&groups(2), config());
        scheduler
            .start(Timestamp::from_millis(0))
            .expect("start の呼び出しに成功すること");

        assert_eq!(
            scheduler.handle(Event::Succeeded { index: 1 }),
            Err(Error::NotInFlight),
            "Pending の候補への成功は NotInFlight になること"
        );
        assert_eq!(
            scheduler.handle(Event::Failed {
                index: 1,
                now: Timestamp::from_millis(10),
            }),
            Err(Error::NotInFlight),
            "Pending の候補への失敗は NotInFlight になること"
        );
        // 拒否されたイベントで試行状態やタイマーが変わっていないこと
        assert_eq!(scheduler.next_deadline(), Some(Timestamp::from_millis(250)));
        assert_eq!(
            scheduler
                .handle(Event::Timer {
                    now: Timestamp::from_millis(250),
                })
                .expect("timer イベントの処理に成功すること"),
            Action::Start {
                index: 1,
                candidate: Candidate {
                    transport: 0,
                    addr: addr(2)
                }
            },
            "拒否後もタイマーで候補 1 を開始すること"
        );
    }

    /// 失敗済みの候補への成功・失敗は NotInFlight にする
    ///
    /// 候補 0 の失敗で候補 1 が開始した後も状態機械は Running である。失敗済みの
    /// 候補 0 への結果は `ensure_in_flight` が拒否し、進行中の候補 1 に影響しない。
    /// 候補が成功済み (Won) や全滅済み (Failed) の場合は `handle` が先に
    /// AlreadyFinished を返すため、NotInFlight は Running 中にだけ発生する。
    #[test]
    fn result_for_a_failed_candidate_is_rejected() {
        let mut scheduler = Scheduler::new(&groups(2), config());
        scheduler
            .start(Timestamp::from_millis(0))
            .expect("start の呼び出しに成功すること");
        scheduler
            .handle(Event::Failed {
                index: 0,
                now: Timestamp::from_millis(20),
            })
            .expect("failed イベントの処理に成功すること");

        assert_eq!(
            scheduler.handle(Event::Succeeded { index: 0 }),
            Err(Error::NotInFlight),
            "Failed の候補への成功は NotInFlight になること"
        );
        assert_eq!(
            scheduler.handle(Event::Failed {
                index: 0,
                now: Timestamp::from_millis(30),
            }),
            Err(Error::NotInFlight),
            "Failed の候補への失敗は NotInFlight になること"
        );
        // 拒否されたイベントで進行中の候補 1 が壊れないこと
        assert_eq!(
            scheduler
                .handle(Event::Succeeded { index: 1 })
                .expect("succeeded イベントの処理に成功すること"),
            Action::Winner {
                index: 1,
                candidate: Candidate {
                    transport: 0,
                    addr: addr(2)
                }
            },
            "進行中の候補 1 は引き続き成功できること"
        );
    }

    /// 候補をすべて開始した後のタイマーは None を返す
    ///
    /// 最後の候補を開始すると `next_start_at` は None になる。この状態でタイマーが
    /// 満了しても開始する候補が無いため、`on_timer` は Action::None を返して
    /// 進行中の試行の結果を待つ。
    #[test]
    fn timer_after_the_last_candidate_returns_none() {
        let mut scheduler = Scheduler::new(&groups(2), config());
        scheduler
            .start(Timestamp::from_millis(0))
            .expect("start の呼び出しに成功すること");
        scheduler
            .handle(Event::Timer {
                now: Timestamp::from_millis(250),
            })
            .expect("timer イベントの処理に成功すること");
        assert_eq!(scheduler.next_deadline(), None);

        assert_eq!(
            scheduler
                .handle(Event::Timer {
                    now: Timestamp::from_millis(500),
                })
                .expect("timer イベントの処理に成功すること"),
            Action::None,
            "次に開始する候補が無いタイマーは None を返すこと"
        );
        assert_eq!(scheduler.next_deadline(), None);
    }

    /// 失敗の到着が逆順でも、全滅時は候補順で先頭の失敗を返す
    ///
    /// `best_failure` は到着順ではなく候補のインデックスの最小値で更新する。
    /// 候補 1 が先に失敗してから候補 0 が失敗しても、返すのは候補 0 である。
    #[test]
    fn all_failed_returns_preferred_failure_in_reverse_order() {
        let mut scheduler = Scheduler::new(&groups(2), config());
        scheduler
            .start(Timestamp::from_millis(0))
            .expect("start の呼び出しに成功すること");
        scheduler
            .handle(Event::Timer {
                now: Timestamp::from_millis(250),
            })
            .expect("timer イベントの処理に成功すること");

        // 直前の開始である候補 1 の失敗では、候補が残っていないため次を開始しない
        let action = scheduler
            .handle(Event::Failed {
                index: 1,
                now: Timestamp::from_millis(260),
            })
            .expect("failed イベントの処理に成功すること");
        assert_eq!(
            action,
            Action::None,
            "最後の候補の失敗では進行中の候補を待つこと"
        );

        // 候補 0 の失敗で全滅し、候補順で先頭の候補 0 が返る
        let action = scheduler
            .handle(Event::Failed {
                index: 0,
                now: Timestamp::from_millis(270),
            })
            .expect("failed イベントの処理に成功すること");
        assert_eq!(
            action,
            Action::Failed {
                index: 0,
                candidate: Candidate {
                    transport: 0,
                    addr: addr(1)
                }
            },
            "失敗の到着が逆順でも候補順で先頭の失敗を返すこと"
        );
        assert_eq!(scheduler.next_deadline(), None);
    }
}
