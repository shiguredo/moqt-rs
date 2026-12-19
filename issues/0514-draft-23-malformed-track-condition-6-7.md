# Malformed Track 条件 6 / 7 の検出を Track 単位に広げる

- Created: 2026-12-19
- Completed: {YYYY-MM-DD}
- Branch: develop (CODEBASE.md の規約により develop に直接コミットする)
- Polished: {YYYY-MM-DD}

## 目的

draft-ietf-moq-transport-23 §12.1 (Malformed Tracks) は、条件 6 として「同じ Object が異なる Payload または immutable properties で複数回受信された」場合、条件 7 として「Object が以前に観測したものと異なる Delivery Mode で受信された」場合を Malformed Track の例に挙げる。§12.1 は、subscriber が Malformed Track を検出したときに対応する subscription と FETCH を cancel する MUST を定める。

現行の検出は request ごとの `ObjectFieldTracker` に限定され、Payload の比較が status と payload 長だけ、datagram は payload 長なし、immutable properties は両方がある場合だけ比較する。さらに FETCH 応答の Object は `ObjectFieldTracker` の対象外である。そのため、同じ Track の複数 subscription、subscription と FETCH、subgroup と datagram の間で条件 6 / 7 を見逃す。

[0123](closed/0123-bug-duplicate-object-payload-mismatch.md) は immutable properties の差異を Session で検出し、Payload の比較キーを呼び出し側から渡す方針を導入した。当時は Session が payload を持たないため、payload 長と status だけをキーにし、同じ長さで内容だけが異なる Payload の比較をアプリの責務としていた。本 issue は、その既知の制限を解消し、Track 単位の重複 Object 検出を仕様に合わせる。

## 現状

- `src/session/data.rs` の `payload_key_of` は Object Status と payload 長だけから固定長のキーを作る。Payload の内容を比較しないため、同じ長さで内容が異なる重複 Object を検出できない。
- subgroup 経路は `payload_key_of(object.status, Some(object.payload_length))` を渡すが、datagram 経路は `payload_key_of(datagram.status, None)` を渡す。datagram の payload 長の差を検出できない。
- `src/object_properties.rs` の `ObjectFieldTracker::observe_object_fields_with_content` は、immutable properties を `(Some(prev), Some(current))` のときだけ比較し、片方だけにある場合の差を検出しない。payload キーも両方にある場合だけ比較する。
- `src/session/core.rs` の `Session::peer_object_fields` は `HashMap<u64, ObjectFieldTracker>` で、request ごとに別の tracker を持つ。同じ Track の別 subscription や FETCH をまたいだ重複を検出できない。
- `src/session/data.rs` の `Session::apply_fetch_entry` は FETCH 応答の Object を `Session::observe_peer_object` には渡すが、`Session::peer_object_fields` の重複比較には渡さない。
- `src/stream/decoder.rs` の `DecodedSubgroupObject` は object_id、payload_length、status、properties_bytes を持ち、payload のバイト列を持たない。subgroup stream の payload はアプリが `SubgroupStreamDecoder::try_read_payload` で読む。`src/stream/datagram.rs` の `ObjectDatagram` も payload
  を持たず、`Session::recv_object_datagram` は payload 長も参照できない。`Session::recv_datagram(raw)` は raw バイト列を受け取るが、`ObjectDatagram::decode` は payload を保持しない。
- `Session::recv_fetch_entry` は `&DecodedFetchEntry` を受け取り、`DecodedFetchObject` は payload_length を持つが payload 本体を持たない。FETCH 応答の payload はアプリが `FetchStreamDecoder::try_read_payload` で読むため、payload 内容の比較キーを Session に渡す経路がない。
- `ObjectFieldTracker` は単一の `last_group` と group 順序を持ち、group が変わると過去の記録を一括で破棄する。同じ Track の subscription と FETCH を単一の tracker に共有すると、異なる Group Order や到着順の request の間で記録が誤って破棄される。
- `ObjectFieldTracker` は保持数の上限と group 移動時の破棄を持ち、古い記録を破棄した後の重複は検出しない既知の制限がある。
- `Session::peer_object_fields` の判定は、subgroup 経路と datagram 経路のそれぞれの受信時に `observe_object_fields_with_content` を呼ぶ形で、FETCH 応答には適用されない。

## 設計方針

- 重複 Object の比較を、Track 単位の共有状態で行う。同じ Track の subscription、FETCH、datagram のすべての受信経路が同じ記録を参照し、条件 6 と条件 7 を検出する。
- Payload の内容を比較するため、Session の Object 受信 API に payload の長さと比較キーを受け取る経路を追加する。subgroup 経路では、payload を読むアプリまたは I/O 層が比較キーを算出して渡す。FETCH 応答経路でも、`Session::recv_fetch_entry` または新しい受信 API に payload の比較キーを渡せるようにする。datagram 経路では、`Session::recv_datagram(raw)` が raw から payload
  長と比較キーを算出する経路を追加し、`Session::recv_object_datagram` の API 経路でも payload 長と比較キーを渡せるようにする。公開 API の具体的な形は、既存の `Session::recv_subgroup_object` と `Session::recv_object_datagram` の呼び出し契約を壊さない範囲で決める。
- 比較キーは payload 全体を保持する代わりに固定長のダイジェストを許容する。ダイジェストの衝突で不一致を見逃す可能性と、Session が payload 全体を保持しない設計を doc に明記する。比較キーが渡されない経路では、payload 長と status だけの比較にとどまる制約を明記する。
- immutable properties は、存在と内容の両方を比較する。片方だけにある場合も不一致として扱う。
- Delivery Mode の比較は、同じ Track のすべての受信経路で共有する。subgroup ID と Publisher Priority の比較は、§7.1 (Caching Relays) の要件と合わせて既存どおり行う。
- Track 単位の共有状態では、group 移動による記録の破棄を request ごとの到着順に依存させない。Group ID ごとの保持と上限管理を行い、subscription と FETCH が異なる Group Order で到着しても記録が失われないようにする。Track 共有用の新しい型を追加し、既存の公開 `ObjectFieldTracker` の API とテストは互換性のため維持する。
- FETCH 応答の Object も同じ Track の重複比較へ渡す。FETCH 応答の Object が同じ Track の subscription の Object と同じ Location に重複して届いた場合に、条件 6 / 7 を検出する。
- 検出時は同じ Track の subscription と FETCH を cancel し、アプリへ `MalformedTrack` を通知する。`ObjectFieldTracker::MAX_RECORDS` に相当する保持上限と、破棄によって正当な Object を誤って Malformed にしない方針は維持する。ただし、group 変化時の一括破棄は Group ID ごとの保持に置き換え、共有状態の破棄で別 request の記録が失われないようにする。破棄後の検出漏れを既知の制限として doc に明記する。
- `docs/moqt.md` の Malformed Track の節を、条件 6 / 7 の検出範囲、Payload 比較の制限、Track 単位の検出、subscription と FETCH の cancel に合わせて更新する。
- 既存の `ObjectFieldTracker` の公開 API を使う呼び出し元 (テスト、PBT、fuzz) の互換性を保つか、変更が必要な場合は同じ変更で追従する。

## 完了条件

- 同じ Location の Object を、payload 長が同じで内容が異なる状態で 2 回受信した場合に、payload の比較キーを渡す経路で Malformed Track として検出すること。
- 同じ Location の Object を、payload 長が異なる状態で 2 回受信した場合に、subgroup と datagram の両方で検出すること。
- immutable properties が片方の Object にだけある重複 Object を検出すること。
- 同じ Track の 2 つの subscription、または subscription と FETCH の間の重複 Object を検出すること。
- FETCH 応答の同じ Location の Object を、payload 内容の比較キーを渡した経路で検出すること。
- Delivery Mode が異なる重複 Object を、Track 単位で検出すること。
- subscription と FETCH が異なる Group Order で到着しても、Track 単位の重複比較の記録が誤って破棄されないこと。
- 異なる Track の同じ Location の Object を誤って重複と判定しないこと。
- 検出時に同じ Track の request が cancel され、`MalformedTrack` が通知されること。
- `recv_datagram(raw)` 経路で、同じ Location の datagram の payload 内容が異なる場合に Malformed Track として検出すること。
- `recv_object_datagram` の API 経路で、payload 長と比較キーを渡した重複 Object を検出すること。
- 既存の `ObjectFieldTracker` のテスト、PBT、fuzz の呼び出しが非退行であること。
- `docs/moqt.md` の Malformed Track の節が、更新後の検出範囲と制限に一致すること。
- `cargo test --workspace`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo fmt --all -- --check` が通ること。

## 範囲外

- §12.1 条件 1〜5、8〜10 の検出の変更。条件 4 / 5 の FETCH 終端は別 issue で扱う。
- 保持上限を超えた古い Object の重複検出。
- ハッシュアルゴリズムの選定そのもの。衝突時の見逃しを許容するか、payload 全体を保持するかは実装時に決める。
