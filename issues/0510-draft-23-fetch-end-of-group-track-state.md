# FETCH の End of Group / End of Track を Track の終端状態へ反映する

- Created: 2026-12-19
- Completed: {YYYY-MM-DD}
- Branch: develop (CODEBASE.md の規約により develop に直接コミットする)
- Polished: {YYYY-MM-DD}

## 目的

draft-ietf-moq-transport-23 §11.4.2.2 (Prior Object Fields) は、End of Group (0x80) の直前の Object がその Group の最後の Object、End of Track (0x81) の直前の Object がその Track の最後の Object であり、End of Track は End of Group も示すと定める。§12.1 (Malformed Tracks) は、条件 4 として Group の最後の Object より大きい Object、条件
5 として Track の最後の Object より大きい Object を受信した場合を Malformed Track の例に挙げる。§12.1 の条件 4 / 5 は final Object を Object Status や Subgroup の FIN で定義しているが、FETCH 応答の End of Group / End of Track が最終 Object を示す根拠は §11.4.2.2 にあり、§12.1 の例示は網羅的ではないと明記されている。

現行実装は、FETCH 応答の `EndOfGroup` と `EndOfTrack` を `IncomingFetchStream::prior_entry` に記録するだけで、Track 単位の終端状態へ反映しない。購読側で同じ Track のより大きい Location の Object を受信しても、FETCH 応答が示した Track の終端との矛盾を検出できない。

## 現状

- `src/session/data.rs` の `Session::apply_fetch_entry` は、`DecodedFetchEntry::EndOfGroup` と `DecodedFetchEntry::EndOfTrack` を `stream.prior_entry` の更新だけで処理する。
- 購読側の Object は `Session::object_after_track_end`、`Session::record_object_status_end`、`Session::record_group_end_after` を通じて `Subscription::ended_groups` と `Subscription::end_of_track` に反映されるが、同じ関数は FETCH の End of Group / End of Track から呼ばれない。
- `Session::object_after_track_end` のコメントは、FETCH 応答内の Object が本判定の対象外であることを明記している。FETCH 応答の終端が Track 全体の終端と矛盾する後続の購読 Object を検出できない。
- `Session::object_after_track_end` のコメントは、条件 5 の final Object を `or the last Object sent in a FETCH whose response indicated End of Track` と説明しているが、この文言は draft-23 の §12.1 にはない。§11.4.2.2 の End of Track の定義と §12.1 の非網羅性に基づく説明へ修正する必要がある。
- `src/session/track_history.rs` の `PeerTrackHistory` は、Object の存在、不存在、Prior Gap を Track 単位で共有するが、End of Group / End of Track の終端状態を持たない。
- `Session::apply_fetch_entry` は End of Range の marker を `IncomingFetchStream::prior_entry` に保存する。その直後に End of Group / End of Track が届くと、`prior_entry` は実在 Object ではなく End of Range の Location を指すため、単に `prior_entry` を使うと最後の実在 Object を誤記録する。
- `tests/test_session/data_stream.rs` の End of Group / End of Track のテストは、購読 Object と datagram の経路を中心にし、FETCH 応答と購読の組み合わせを覆っていない。
- [0398](closed/0398-moqt-draft-23-fetch-group-track-end.md) は FETCH の End of Group / End of Track の codec と、FETCH 応答内の終端検出を実装した。[0143](closed/0143-bug-object-after-track-end-boundary.md) は FETCH 側の終端判定を対象外として別 issue にした。本 issue は、FETCH 応答の終端を同じ Track の購読側へ伝える部分を扱う。

## 設計方針

- FETCH 応答で `EndOfGroup` を受信したら、その直前の実在 Object を最後の Object とする Group 終端を Track 単位で記録する。`EndOfTrack` では、直前の実在 Object を Track の最後の Object として記録し、Group 終端も同時に記録する。
- `IncomingFetchStream::prior_entry` は End of Range の marker を指す場合があるため、最後の実在 Object の Location を別に保持するか、marker と実在 Object を区別して記録する。End of Range を挟んだ後の End of Group / End of Track では、最後の実在 Object を最終 Object として使う。
- Track 単位の終端状態を `PeerTrackHistory` または同等の共有状態に置き、同じ Track の subscription、FETCH、datagram の受信経路が共通に参照する。購読ごとの `Subscription::end_of_track` と `Subscription::ended_groups` は、既存の検出経路のために従来どおり更新する。
- 後続の Object が終端より大きい Location にある場合、Malformed Track として同じ Track の subscription と FETCH を cancel する。終端と同じ Location の重複 Object は条件 6 の内容比較に委ねる。
- FETCH 応答の内部では、既存の `prior_entry` を使った End of Range の区間計算を維持する。FETCH 応答の FIN や暗黙の gap から Group 終端を推論しない既存の方針を維持する。
- `docs/moqt.md` の Data stream の節に、FETCH の End of Group / End of Track marker と、直前の Object が Group / Track の最後の Object を示すことを追記する。

## 完了条件

- FETCH 応答の `EndOfGroup` の直前の Object より大きい Object を、同じ Track の購読または datagram で受信した場合に Malformed Track として検出し、同じ Track の request を cancel すること。
- FETCH 応答の `EndOfTrack` の直前の Object より大きい Object を、同じ Track の別の Group / Object で受信した場合に Malformed Track として検出すること。
- FETCH 応答の End of Range の直後に End of Group / End of Track が続く場合に、最後の実在 Object を終端として記録し、後続の大きい Object を正しく Malformed Track とすること。
- 終端と同じ Location の重複 Object を、条件 6 の既存の判定に委ねること。
- FETCH 応答の End of Range による gap 計算と、購読 Object の既存の終端検出が変わらないこと。
- 上記の FETCH と購読、FETCH と datagram の組み合わせのテストがあること。
- `docs/moqt.md` の Data stream の節に End of Group / End of Track の説明が追加されていること。
- `cargo test --workspace`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo fmt --all -- --check` が通ること。

## 範囲外

- FETCH 応答内の FIN や暗黙 gap から Group 終端を推論すること。
- 送信側の End of Group / End of Track の生成。
