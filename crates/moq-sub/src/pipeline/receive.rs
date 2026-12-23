//! data stream の受信、保留、終端処理

use super::*;

/// transport がセッション終了 (WebTransport の CONNECT stream の close / WT_CLOSE_SESSION) や
/// 接続クローズを検知したことを表すエラーか
///
/// セッション終了は異常ではなく期待される終了である。`client.next_event()` の中の要求応答
/// (`send_request_error` / `send_request_ok`) も transport I/O を行い、セッション終了後は
/// `TransportError::ConnectionClosed` を返すため、`?` で `run` まで通すと
/// `Fatal: session closed` で異常終了し、終了時の後始末に到達しない。WebTransport で
/// §6 が求めるのは `close(0, "")` が送る CONNECT stream の FIN であり、終了検知後の GOAWAY は
/// 失敗しうる (warn ログになる)。
///
/// `From<TransportError> for Error` が `TransportError::ConnectionClosed` を
/// `Error::ConnectionClosed` に振り分けるため、variant だけで判定できる (表示文字列には
/// 依存しない)。
pub(super) fn is_transport_session_end(error: &Error) -> bool {
    matches!(error, Error::ConnectionClosed)
}

/// transport エラーが peer によるストリーム終端 (送信方向への STOP_SENDING) を表すかどうか
///
/// peer の STOP_SENDING を受信したストリームの送信 API は失敗し、I/O 層はそれを
/// [`Error::StreamReset`] に写す (QUIC 直接接続は `tobi-quic` の `StreamError::Stopped`、
/// QMux は `Error::Stopped`)。これは該当ストリームだけの終端でありセッションは継続するため
/// (draft-ietf-moq-transport-23 §6.4.2.3 (Request Cancellation and Rejection))、
/// pipeline は致命エラーにしない。
///
/// WebTransport over HTTP/2 も driver が受領した `WT_STOP_SENDING` のエラーコードを
/// `StreamReset` として返すため本判定の対象になる (draft-ietf-webtrans-http2-16 §6.3)。
/// WebTransport over HTTP/3 の送信 API も同じ `StreamReset` を返す (コードは HTTP/3 の
/// code space のままで、MOQT のコードへ写すのは観測経路だけである)。
/// 本判定は variant のみを見るため、コードの空間に依存しない。
pub(super) fn is_peer_stream_reset(error: &Error) -> bool {
    matches!(error, Error::StreamReset { .. })
}

/// transport エラーがセッション終了 (接続クローズ) を表すかどうか
///
/// MoqtClient の API は `Error` ではなく `TransportError` を直接返すものがある。
/// セッション終了の判別は `Error::ConnectionClosed` と同じ variant で行う。
pub(super) fn is_connection_closed(error: &TransportError) -> bool {
    matches!(error, TransportError::ConnectionClosed)
}

/// セッション終了に伴う失敗を `info!`、それ以外を `warn!` で出す
///
/// WebTransport のセッション終了 (draft-ietf-webtrans-http3-16 §6) は異常ではないため、
/// 終了に伴う失敗を warn として出すとログから実際の異常を区別できない。受信ループの
/// accept / datagram 経路と同じ扱いに揃える。`expected` はセッション終了に伴う失敗かどうかで、
/// 後始末では `close` の送信失敗が接続クローズ以外に畳まれる経路もあるため、呼び出し側が
/// 「セッション終了を観測して後始末に入った」ことも含めて渡す。
pub(super) fn log_failure(message: std::fmt::Arguments<'_>, expected: bool) {
    if expected {
        tracing::info!("{message}");
    } else {
        tracing::warn!("{message}");
    }
}

/// 受信 data stream から次のチャンクを読む
///
/// Session が STOP_SENDING を指示した場合 (open な subgroup stream の DATA_STREAM_TIMEOUT、
/// subscriber 役 subscription への REQUEST_ERROR 送信 (§9.8 (PUBLISH))、購読状態の削除
/// (§9.9 (PUBLISH_DONE))) は、受信半に STOP_SENDING を送出して読み取りを打ち切る
/// (`SessionEvent::StopSendingDataStream` の doc と
/// draft-ietf-moq-transport-23 §12.2 (Session Termination Codes) を参照)。
/// セッションは閉じないため、購読と他の stream の受信は継続する。
/// 登録済み data stream の受信結果
pub(super) enum RegisteredStreamData {
    /// データチャンク
    Data(Vec<u8>),
    /// FIN / RESET_STREAM による終端
    End(RequestStreamEnd),
    /// Session が STOP_SENDING を指示した (timeout / 購読削除など)
    StoppedBySession,
}

/// 登録済み data stream から次のデータまたは終端種別を受け取る
///
/// 終端種別を呼び出し側へ返すのは、FIN の途中終了だけを mid-object FIN として報告し、
/// RESET_STREAM (§11.3.2 の正常経路) と STOP_SENDING 指示を区別するためである。
pub(super) async fn receive_registered_stream_data_outcome(
    stream: &mut transport::RecvStream,
    data_plane: &DataPlaneHandle,
    stream_id: DataStreamId,
) -> Result<RegisteredStreamData> {
    tokio::select! {
        biased;
        error_code = data_plane.wait_data_stream_stop_sending(stream_id) => {
            // Session 側は破棄対象として会計を閉じている。送出に失敗しても読み取りは打ち切る
            // (peer は応答の reset を返すか、遅延した FIN で終端する)。
            // 送出の前に指示の登録を破棄し、同じ stream へ STOP_SENDING を二重に送らない
            // (同じ stream を読み直す呼び出し元 (保留 subgroup の保持ループなど) でも再送されない)。
            // 送出は QMux 経路では await を伴うため、この関数を包む timeout で中断されても
            // 登録が残らないようにする (残ると読み直しのたびに再送される)
            data_plane.clear_data_stream_stop_sending(stream_id);
            if let Err(e) = stream.stop_sending(error_code).await {
                tracing::warn!(
                    "Failed to send STOP_SENDING for data stream: \
                     stream_id={}, error_code={error_code:#x} {e}",
                    stream_id.0
                );
            }
            Ok(RegisteredStreamData::StoppedBySession)
        }
        chunk = stream.receive_chunk() => match chunk? {
            transport::RecvChunk::Data(data) => Ok(RegisteredStreamData::Data(data)),
            transport::RecvChunk::End(end) => {
                data_plane.recv_data_stream_closed(stream_id, end)?;
                Ok(RegisteredStreamData::End(end))
            }
        },
    }
}

/// 登録済み data stream から次のデータを受け取る
///
/// 終端種別を必要としない呼び出し元 (header 待ちループなど) 用の従来 API。
pub(super) async fn receive_registered_stream_data(
    stream: &mut transport::RecvStream,
    data_plane: &DataPlaneHandle,
    stream_id: DataStreamId,
) -> Result<Option<Vec<u8>>> {
    match receive_registered_stream_data_outcome(stream, data_plane, stream_id).await? {
        RegisteredStreamData::Data(data) => Ok(Some(data)),
        RegisteredStreamData::End(_) | RegisteredStreamData::StoppedBySession => Ok(None),
    }
}

/// 保持経路専用の読み出し。`End` を観測しても Session への会計通知を遅らせる
///
/// [`receive_registered_stream_data_outcome`] と同じ select 構造で、`RecvChunk::End` を観測して
/// も `recv_data_stream_closed` を呼ばない。購読の確立前に FIN まで届いた stream は Session 会
/// 計に残ったまま保持され、保持の解除後に decode ループが `End(Fin)` を観測して初めて
/// `recv_data_stream_closed` を 1 度だけ通る。保持の破棄 (abort 経路) では、Session への会計
/// 通知は `abort_subgroup_stream` の `send_data_stream_stop_sending` が行い、
/// `recv_data_stream_closed` は呼ばない。`draft-ietf-moq-transport-23` §3.1.3.1 は未知 alias
/// の stream を "buffer it briefly" することを許す。
pub(super) async fn receive_pending_hold_stream_outcome(
    stream: &mut transport::RecvStream,
    data_plane: &DataPlaneHandle,
    stream_id: DataStreamId,
) -> Result<RegisteredStreamData> {
    tokio::select! {
        biased;
        error_code = data_plane.wait_data_stream_stop_sending(stream_id) => {
            // Session 側は破棄対象として会計を閉じている。読み出しを打ち切り、
            // 保持経路の破棄 (abort 経路) に任せる。送出の前に指示の登録を破棄し、
            // 同じ stream へ STOP_SENDING を二重に送らない
            data_plane.clear_data_stream_stop_sending(stream_id);
            if let Err(e) = stream.stop_sending(error_code).await {
                tracing::warn!(
                    "Failed to send STOP_SENDING for data stream: \
                     stream_id={}, error_code={error_code:#x} {e}",
                    stream_id.0
                );
            }
            Ok(RegisteredStreamData::StoppedBySession)
        }
        chunk = stream.receive_chunk() => match chunk? {
            transport::RecvChunk::Data(data) => Ok(RegisteredStreamData::Data(data)),
            // draft-ietf-moq-transport-23 §3.1.3.1 の保持経路では、FIN の会計通知
            // (`recv_data_stream_closed`) の時点を保持の解除後に移すため、ここでは呼ばない。
            // 終端種別は呼び出し側で分類する
            transport::RecvChunk::End(end) => Ok(RegisteredStreamData::End(end)),
        },
    }
}

/// [`abort_subgroup_stream`] の読み捨て。Session への会計通知を遅らせる読み出しを使う
///
/// 保持した stream を破棄する経路から呼ばれる。`recv_data_stream_closed` を呼ばないため、
/// FIN / RESET / STOP_SENDING 指示のいずれの終端でも会計は 2 度通知されない
/// (保持が FIN を session に未通知のまま abort した場合、会計は
/// `send_data_stream_stop_sending` で閉じられる)。
pub(super) async fn drain_registered_stream_quietly(
    stream: &mut transport::RecvStream,
    data_plane: &DataPlaneHandle,
    stream_id: DataStreamId,
) -> Result<()> {
    loop {
        match receive_pending_hold_stream_outcome(stream, data_plane, stream_id).await? {
            RegisteredStreamData::Data(_) => continue,
            RegisteredStreamData::End(_) | RegisteredStreamData::StoppedBySession => {
                return Ok(());
            }
        }
    }
}

/// `PendingNotifyReason::Subscriber` で起きた task の自分の `recv_subgroup_header` 再試行結果
///
/// 検出元 (自分のループ再試行で `Accepted` を観測した task) は再試行を行わないため `None`
/// になる。Session は受理済みの stream への 2 度目の SUBGROUP_HEADER
/// (`draft-ietf-moq-transport-23` §12.2 の `UNEXPECTED_MESSAGE` (0x303)) を拒否するため、
/// 再試行は検出先だけが行う。
pub(super) enum PendingSubscriberRetry {
    /// 自分の再試行が `Accepted`
    Accepted,
    /// 自分の再試行が `UnknownTrackAlias`
    UnknownTrackAlias,
    /// 自分の再試行が `Discarded`
    Discarded,
    /// 自分の再試行が `FilteredOut`
    FilteredOut,
    /// 自分の再試行がエラーで終わった (エラーメッセージを含む)
    Error(String),
}

/// `Subscriber` で引き取った entry の処理の分類
///
/// 検出元は受理済みのため復帰する。検出先は自分の header の受理を確認してから復帰する
/// (`draft-ietf-moq-transport-23` §3.1 (Subscriptions) の Object 配信前の header 受理前提)。
pub(super) enum PendingSubscriberAction {
    /// 保持したチャンクを decoder へ戻して処理を続ける
    Resume,
    /// task ローカルで保留を続ける (entry は引き取り済み・削除済みのためバッファに戻せない)
    HoldLocal,
    /// 会計を閉じて破棄する (`abort_subgroup_stream` を呼ぶ)
    AbortDiscard,
    /// 会計を閉じずに破棄する (ループ再試行の `Err` 分岐と同じ扱い)
    DiscardQuietly,
}

/// 検出元フラグと自分の再試行結果から `Subscriber` 引き取りの処理分類を返す
///
/// 検出元 (検出元フラグが true) は、既に自分で `Accepted` を観測して `note_subscriber` を呼んだ
/// task であるため、entry を引き取った時点で自分の stream は session の受理済み状態であり、
/// 常に復帰する。検出先は引取ったあとに自分の再試行結果で処理を続けるか破棄するかを決める。
/// `None` は検出先で再試行が行われなかった場合 (呼び出し誤り) を表すが、安全性のため
/// 検出元と同じ復帰ではなく破棄にする。
pub(super) fn pending_subscriber_action(
    detected_self: bool,
    retry: Option<&PendingSubscriberRetry>,
) -> PendingSubscriberAction {
    if detected_self {
        return PendingSubscriberAction::Resume;
    }
    match retry {
        Some(PendingSubscriberRetry::Accepted) => PendingSubscriberAction::Resume,
        Some(PendingSubscriberRetry::UnknownTrackAlias) => PendingSubscriberAction::HoldLocal,
        Some(PendingSubscriberRetry::Discarded | PendingSubscriberRetry::FilteredOut) => {
            PendingSubscriberAction::AbortDiscard
        }
        Some(PendingSubscriberRetry::Error(_)) | None => PendingSubscriberAction::DiscardQuietly,
    }
}

/// 保持ループでの終端観測の処理分類
///
/// FIN は保持を継続する (`draft-ietf-moq-transport-23` §3.1.3.1 の保持の目的を FIN 済みの
/// stream でも果たすため)。Session への会計通知は保持の解除後の decode ループで 1 度だけ
/// 行う。RESET_STREAM と Session の STOP_SENDING 指示による終端は、stream の内容が
/// 欠けている可能性があるため既存どおり破棄する (`draft-ietf-moq-transport-23` §11.3.2
/// (Closing Subgroup Streams) は FIN 受信後の RESET の無視を許すが、保持時の判断は
/// 保守的に破棄とする)。
pub(super) enum PendingHoldEnd {
    /// FIN を観測した。保持を継続し、Session への会計通知は解除後に遅らせる
    KeepHoldingWithFin,
    /// RESET_STREAM / Session の STOP_SENDING 指示。既存の終端分岐どおり abort する
    AbortDiscard,
}

/// 終端種別 (または Session の STOP_SENDING 指示) から保持ループの処理を分類する
///
/// `end` が `None` の場合は Session の STOP_SENDING 指示 (`StoppedBySession`) を表す。
pub(super) fn pending_hold_end_decision(end: Option<&RequestStreamEnd>) -> PendingHoldEnd {
    match end {
        Some(RequestStreamEnd::Fin) => PendingHoldEnd::KeepHoldingWithFin,
        None | Some(RequestStreamEnd::Reset { .. }) => PendingHoldEnd::AbortDiscard,
    }
}

/// task ローカルで保持するチャンクと期限
///
/// entry は intake の直後に削除されるため、チャンクと期限の管理を task に移す。
/// `already_fin` は intake 時点で FIN を観測済みであることを伝える (保持の解除後に
/// decode ループが session への会計通知を行うため、FIN は遅延する)。
pub(super) struct LocalPendingHold {
    pub(super) chunks: Vec<Vec<u8>>,
    pub(super) deadline_us: i64,
    pub(super) already_fin: bool,
}

/// FIN 済みの保留と task ローカル保持の周期待ち間隔 (マイクロ秒)
///
/// 保持ループ (`register_subgroup_header`) と task ローカル保持
/// (`continue_pending_subscriber_locally`) の FIN 済み待機の両方で使う。FIN 済みの stream
/// は読み出しをしないため、購読の確立 (`recv_subgroup_header` 再試行) と `note_subscriber`
/// 通知を定周期で観測する。読み出しを停止し、poll 間隔と deadline 判定で待つため busy loop
/// を作らない。
pub(super) const LOCAL_PENDING_HOLD_POLL_INTERVAL_US: i64 = 10_000;

/// `Subscriber` で起きた task が `UnknownTrackAlias` だった保留を task ローカルで続ける
///
/// entry は intake の直後に削除済みのため、バッファ側からは通知が再び届かない
/// (`take_ready_for` は `None`、`push` は no-op、`expire` による `Timeout` は発火しない)。
/// そのためチャンクと期限を task ローカルで持ち替え、自分の `recv_subgroup_header` の再試行で
/// 確立を待つ。期限 (`deadline_us`) は intake 時点の値を使い、entry の再追加による期限延長は
/// 行わない。
///
/// 継続中は stream を読み続け、チャンクをバッファに積まないで task 内で保持する。このため
/// チャンクは per-session 上限の集計から外れ、per-stream 上限のみ task 側で適用する
/// (超えたときは既存の overflow 分岐と同じ警告を出して破棄する)。読み出しは session の
/// 会計通知を遅らせる `receive_pending_hold_stream_outcome` を使う。読み出しが終端
/// (`End` / `StoppedBySession` 指示) を観測したら、終端種別を task 内で記録して読み出しを
/// 止める。RESET_STREAM と Session の STOP_SENDING 指示による終端は、ストリームの内容が
/// 欠けている可能性があるため既存の終端分岐と同じく破棄する (abort 経路の
/// `send_data_stream_stop_sending` で会計を閉じるため、unknown stream id の警告は出ない)。
/// FIN は保持を継続する (`read_ended_in_fin`)。
/// FIN を観測した保持は、読み出しを止めて自分の再試行で確立を待ち、確立したら保持チャンクを
/// decoder へ戻す (Session への会計通知は decode ループが 1 度だけ行う)。入力時に既に FIN を
/// 観測していた保持を出し入れするため、`LocalPendingHold::already_fin` を引く。期限切れなら
/// 期限分岐と同じく破棄する (会計は `send_data_stream_stop_sending` で閉じる)。
///
/// 待ち順序は「期限付きの読み出し、そのあとで自分の再試行」である (既存の保留ループとは
/// 逆)。入口の直前に検出先の再試行で `UnknownTrackAlias` を観測済みのため、直後の重複
/// 呼び出しを避ける。保持中にこの stream でチャンクが届かない場合、復帰と破棄の判断は
/// 最初の読み出しが終わったあとに行われるため、確立済みでも残り期限のぶんだけ遅くなり得る。
pub(super) async fn continue_pending_subscriber_locally(
    stream: &mut transport::RecvStream,
    data_plane: &DataPlaneHandle,
    stream_id: DataStreamId,
    header: &SubgroupHeader,
    decoder: &mut SubgroupStreamDecoder,
    stream_num: u64,
    hold: LocalPendingHold,
) -> bool {
    let LocalPendingHold {
        chunks: mut held,
        deadline_us,
        already_fin,
    } = hold;
    let options = DEFAULT_PENDING_SUBGROUP_BUFFER_OPTIONS;
    let mut held_bytes: usize = held.iter().map(Vec::len).sum();
    // FIN を観測して読み出しを止めた状態。終端種別の task 内での記録である
    // (`draft-ietf-moq-transport-23` §3.1.3.1 は保持で順序入れ替わりを処理する MAY を与える)。
    // FIN 済みの保持は読み出しを止めて自分の再試行で確立を待つ。確立したら保持チャンクを
    // decoder へ戻し、decode ループが FIN の session 会計通知 (recv_data_stream_closed) を
    // 1 度だけ行う。期限までは保持を続け、期限切れは Deadline 分岐と同じく破棄する
    let mut read_ended_in_fin = already_fin;
    loop {
        let remaining_us = deadline_us.saturating_sub(monotonic_now_us());
        if remaining_us <= 0 {
            // 期限までに自分の header が受理されなかった。既存の Timeout 分岐と同じく破棄する
            tracing::warn!(
                "Stream #{stream_num}: dropping the locally held subgroup stream \
                 (track alias={} was not established within {} ms)",
                header.track_alias,
                options.timeout_us / 1000,
            );
            abort_subgroup_stream(stream, data_plane, stream_id).await;
            return false;
        }

        if !read_ended_in_fin {
            match tokio::time::timeout(
                std::time::Duration::from_micros(remaining_us.saturating_sub(1) as u64),
                receive_pending_hold_stream_outcome(stream, data_plane, stream_id),
            )
            .await
            {
                Ok(Ok(RegisteredStreamData::Data(data))) => {
                    if held_bytes.saturating_add(data.len()) > options.per_stream_max_bytes {
                        tracing::warn!(
                            "Stream #{stream_num}: dropping the locally held subgroup stream \
                             (per-stream buffer overflow: track alias={}, limit={} bytes)",
                            header.track_alias,
                            options.per_stream_max_bytes,
                        );
                        abort_subgroup_stream(stream, data_plane, stream_id).await;
                        return false;
                    }
                    held_bytes += data.len();
                    held.push(data.to_vec());
                }
                // 終端。この読み出しは session への会計通知を遅らせるため、FIN はここでは
                // 通知せず、終端種別を記録して以後の読み出しを止める (保持の解除後に
                // decode ループが `End(Fin)` を観測して初めて session 会計を閉じる)
                Ok(Ok(RegisteredStreamData::End(RequestStreamEnd::Fin))) => {
                    tracing::debug!(
                        "Stream #{stream_num}: stream ended with FIN while holding the \
                         subgroup stream (track alias={})",
                        header.track_alias,
                    );
                    read_ended_in_fin = true;
                }
                // RESET_STREAM。session への会計通知はここでは行わない (stream は Session 会
                // 計に残っているため、`abort_subgroup_stream` の
                // `send_data_stream_stop_sending` で会計を閉じ、unknown stream id の警告は
                // 出ない)
                Ok(Ok(RegisteredStreamData::End(RequestStreamEnd::Reset { .. }))) => {
                    tracing::debug!(
                        "Stream #{stream_num}: stream reset while holding the subgroup stream \
                         (track alias={})",
                        header.track_alias,
                    );
                    abort_subgroup_stream(stream, data_plane, stream_id).await;
                    return false;
                }
                Ok(Ok(RegisteredStreamData::StoppedBySession)) => {
                    tracing::debug!(
                        "Stream #{stream_num}: subgroup stream stopped by session instruction \
                         while holding (track alias={})",
                        header.track_alias,
                    );
                    abort_subgroup_stream(stream, data_plane, stream_id).await;
                    return false;
                }
                Ok(Err(e)) => {
                    log_failure(
                        format_args!(
                            "Stream #{stream_num}: failed to read held subgroup stream: {e}"
                        ),
                        is_transport_session_end(&e),
                    );
                    return false;
                }
                // 期限切れは loop 先頭の remaining 判定で処理する
                Err(_) => {}
            }
        }

        // FIN 済み (read_ended_in_fin) のときは読み出しをしない。終端済み stream は FIN を
        // 即時に再配信するため読み出しを loop に入れると busy loop になる。再試行の周期
        // 待ち (poll 間隔) と STOP_SENDING 指示の監視を行い、期限は loop 先頭の deadline 判定
        // で破棄へ収束させる
        if read_ended_in_fin {
            tokio::select! {
                biased;
                stop_code = data_plane.wait_data_stream_stop_sending(stream_id) => {
                    // STOP_SENDING 指示。session が指示で会計を閉じているため、既存の
                    // 終端分岐と同じく破棄する (既存の読み出しヘルパと同じく指示の登録を
                    // 破棄して stream を止める)
                    data_plane.clear_data_stream_stop_sending(stream_id);
                    if let Err(e) = stream.stop_sending(stop_code).await {
                        tracing::warn!(
                            "Failed to send STOP_SENDING for data stream: \
                             stream_id={}, error_code={stop_code:#x} {e}",
                            stream_id.0
                        );
                    }
                    abort_subgroup_stream(stream, data_plane, stream_id).await;
                    return false;
                }
                _ = tokio::time::sleep(std::time::Duration::from_micros(
                    remaining_us
                        .min(LOCAL_PENDING_HOLD_POLL_INTERVAL_US)
                        .saturating_sub(1)
                        as u64,
                )) => {}
            }
        }

        // 自分の再試行で確立を確認する。確立していれば保持したチャンクを decoder へ戻す
        // (FIN 保持中に `UnknownTrackAlias` が続く限り、この再試行が唯一の確立検出手段である)
        match data_plane.recv_subgroup_header(stream_id, header) {
            Ok(TrackDataAcceptance::Accepted) => {
                for chunk in &held {
                    decoder.push(chunk);
                }
                tracing::debug!(
                    "Stream #{stream_num}: released the locally held subgroup stream \
                     (track alias={}, buffered={} bytes)",
                    header.track_alias,
                    held_bytes,
                );
                return true;
            }
            // 保留を続ける。entry は削除済みのため、次の loop の読み出しと再試行で待つ
            Ok(TrackDataAcceptance::UnknownTrackAlias) => {}
            // draft-ietf-moq-transport-23 §3.1.3 (Track Alias): キャンセル済み subscription の
            // alias に届いた不要 Object。session を閉じずに破棄する (既存の再試行分岐と同じ)
            Ok(TrackDataAcceptance::Discarded) => {
                tracing::debug!(
                    "Stream #{stream_num}: discarding objects for cancelled track alias={}",
                    header.track_alias,
                );
                abort_subgroup_stream(stream, data_plane, stream_id).await;
                return false;
            }
            // draft-ietf-moq-transport-23 §3.1 (Subscriptions): フィルタ再適用の結果どの
            // subscription にも属さなかった Object。session を閉じずに捨てる (既存の再試行
            // 分岐と同じ)
            Ok(TrackDataAcceptance::FilteredOut) => {
                tracing::debug!(
                    "Stream #{stream_num}: object filtered out for track alias={}",
                    header.track_alias,
                );
                abort_subgroup_stream(stream, data_plane, stream_id).await;
                return false;
            }
            // 既存の再試行分岐の `Err` と同じく会計を閉じずに破棄する
            Err(e) => {
                tracing::warn!("Stream #{stream_num}: failed to register subgroup header: {e}");
                return false;
            }
        }
    }
}

/// 途中終了した FIN を `Session::report_mid_object_fin` へ報告すべきか
///
/// draft-ietf-moq-transport-23 §11.3 (Subgroup Streams): FIN の途中終了は
/// TRUNCATED_OBJECT でセッションを閉じる。
/// RESET_STREAM は §11.3.2 (Closing Subgroup Streams) の正常経路であり、header 未受信の
/// `finish()` も §11.3 の「シリアライズ途中の Object」ではないため報告しない。
pub(super) fn mid_object_fin_should_report(
    end: &RequestStreamEnd,
    finish: &core::result::Result<(), MessageError>,
) -> bool {
    matches!(end, RequestStreamEnd::Fin) && matches!(finish, Err(MessageError::UnexpectedEof))
}

/// decoder の `finish()` 結果を見て、必要なときだけ mid-object FIN を報告する
pub(super) fn report_mid_object_fin_if_needed(
    data_plane: &DataPlaneHandle,
    stream_id: DataStreamId,
    end: &RequestStreamEnd,
    finish: &core::result::Result<(), MessageError>,
) {
    if !mid_object_fin_should_report(end, finish) {
        return;
    }
    if let Err(e) = data_plane.report_mid_object_fin(stream_id) {
        tracing::warn!(
            "Failed to report mid-object FIN: stream_id={}, {e}",
            stream_id.0
        );
    }
}

pub(super) async fn drain_registered_stream_to_end(
    stream: &mut transport::RecvStream,
    data_plane: &DataPlaneHandle,
    stream_id: DataStreamId,
) -> Result<()> {
    loop {
        if receive_registered_stream_data(stream, data_plane, stream_id)
            .await?
            .is_none()
        {
            return Ok(());
        }
    }
}
