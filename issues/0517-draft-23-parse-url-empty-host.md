# MOQT URI の parse_url で空 host を拒否する

- Created: 2026-12-19
- Completed: {YYYY-MM-DD}
- Branch: develop (CODEBASE.md の規約により develop に直接コミットする)
- Polished: {YYYY-MM-DD}

## 目的

draft-ietf-moq-transport-23 §6.1 (MOQT URI Scheme) は、authority の host 部分が空であることを MUST NOT と定める。

現行の `moqt_uri::parse_url` は、authority が空でないこと、authority と path に空白や制御文字がないこと、path が RFC 3986 に一致することを検証するが、authority の host が空であることを検証しない。`moqt://:443/path` のような URL を受理し、接続時に `authority_parts` が空 host を拒否する。公開の URL パーサが、仕様上不正な `ServerUrl` を返す状態になっている。

## 現状

- `src/moqt_uri.rs` の `parse_url` は、`authority.is_empty()` を `MissingAuthority` として拒否した後、空白 / 制御文字と path の文字種だけを検証する。host の検証には `authority_parts` を呼んでいない。
- `src/moqt_uri.rs` の `authority_parts` は、`host` が空のときに `MoqtUriError::InvalidAuthority` を返す。`parse_url` はこの検証を接続時まで遅らせている。
- `src/moqt_uri.rs` の `parse_url` のテストは `moqt:///app` のように authority 自体が空の入力を拒否するが、`moqt://:443/path` のように host だけが空の入力を覆っていない。
- `src/msf/uri.rs` の `parse_msf_uri` は、`split_moqt_uri` で `authority.contains('@')` により userinfo を拒否し、その後 `setup_uri::validate_authority` で空 host や RFC 3986 に反する authority を拒否する。`tests/test_msf/uri.rs` は `moqt://:443/p#msf:ns--catalog` を不正として固定している。
- `parse_url` の doc は authority の検証を RFC 3986 の文字種と path に限定して説明しており、host が空であることの検証は `authority_parts` の責務として書かれている。

## 設計方針

- `parse_url` でも `setup_uri::validate_authority` を呼び、空 host を `MoqtUriError::InvalidAuthority` として拒否する。`validate_authority` は authority の構文を検証するものであり、userinfo を拒否する処理は含まない。`parse_url` は userinfo を含む URL を現行どおり受理し、`parse_msf_uri` の userinfo 拒否も変更しない。
- path と query の検証、fragment と MSF fragment の解釈、error message に URL 全体を含めない方針は変えない。
- 接続経路の `authority_parts` の検証は維持し、`parse_url` で拒否した入力を接続時に再検証しても同じ結果になるようにする。

## 完了条件

- `parse_url("moqt://:443/path")` と `parse_url("moqt://:443")` が `MoqtUriError::InvalidAuthority` を返すこと。
- `parse_url("moqt://example.com/path")` と `parse_url("moqt://[::1]:443/path")` のような正当な URL が従来どおり受理されること。
- `parse_url` と `parse_msf_uri` が、空 host の authority をそれぞれのエラー型で拒否すること。
- `parse_url` が userinfo を含む URL を従来どおり受理し、既存の userinfo 秘匿のテストが非退行であること。
- 既存の `parse_url` の scheme、空白 / 制御文字、path の検証テストが非退行であること。
- `cargo test --workspace`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo fmt --all -- --check` が通ること。

## 範囲外

- `parse_url` で拒否する authority の範囲を接続層の `authority_parts` と完全に同一にすること (ポート 0 など、接続時に拒否する値の扱いは別途確認する)。
- `parse_url` の API 自体の変更。
