# C4M の暗号バックエンドを差し替え可能にする

- Created: 2026-12-21
- Completed: 2026-12-21
- Branch: feature/change-c4m-crypto-backend
- Polished: {YYYY-MM-DD}

## 目的

MOQT を ESP32-P4 などの aws-lc-rs を使えない環境で利用する場合、C4M (CAT / COSE / CWT) の
署名 / 検証 / ハッシュにハードウェア暗号や別の暗号ライブラリを使いたい。`CoseCrypto` trait は
存在するが、公開 API がジェネリクス `C: CoseCrypto` で trait object を渡せず、バックエンドを
実行時に差し替える境界として十分ではない。`&dyn CoseCrypto` に統一し、本体 crate に aws-lc-rs を
要求せずに外部バックエンドを差し込めるようにする。

## 現状

- `src/c4m/crypto.rs` の `CoseCrypto` trait は `sign` / `verify` / `digest` を持ち、
  aws-lc-rs 実装は `src/c4m/crypto/aws_lc_rs.rs` の `AwsLcRsCrypto` が `aws-lc-rs` feature で
  提供する。既定ビルドは no_std で暗号実装をリンクしない。
- `src/c4m/cat.rs` の `CatToken::verify` / `verify_with` / `verify_bearer` と
  `CatTokenBuilder::build_compact` / `build_cose` / `build_cose_with`、
  `src/c4m/dpop.rs` の `DpopProof` / `CwtDpopProof` の検証・発行 API、
  `src/c4m/jwk.rs` の `Jwk::thumbprint_sha256`、`src/c4m/jwt.rs` の `JwsCompact::verify`、
  `src/c4m/crypto.rs` の `CoseKey::cose_key_thumbprint_sha256` は
  `<C: CoseCrypto>(crypto: &C, ...)` のジェネリクスで、`&dyn CoseCrypto` を渡せない。
- `CryptoError` にはバックエンドが未対応のアルゴリズムを表す variant がなく、
  `UnsupportedKey` (鍵の種別とアルゴリズムの不一致) と区別できない。
- ESP32-P4 などの外部バックエンドを本体 crate の利用側で差し替えるための API 契約と
  テストが不足している。

## 設計方針

- `CoseCrypto` trait と鍵表現は `src/c4m/crypto.rs` に置き、別クレートには分けない。
- aws-lc-rs 実装は `src/c4m/crypto/aws_lc_rs.rs` に置き、`Cargo.toml` の optional feature
  `aws-lc-rs` で有効にする。既定ビルドと no_std ビルドでは aws-lc-rs を依存グラフに含めない。
- `CoseCrypto` を受け取る公開 API の引数を `&dyn CoseCrypto` に統一する。利用側は
  `AwsLcRsCrypto` のような実装をそのまま渡せる。
- `CryptoError::UnsupportedAlgorithm` を追加し、バックエンドが未対応のアルゴリズムを
  `UnsupportedKey` と区別して返せるようにする。
- ESP32-P4 など別の暗号機能を使う場合は `aws-lc-rs` feature を無効にし、`CoseCrypto` を
  実装したバックエンドを `&dyn CoseCrypto` として渡す。バックエンドはこのリポジトリ外の
  クレートでもよい。
- `aws-lc-rs` feature の既存テストを維持し、`&dyn CoseCrypto` 経由の直接テストを
  `tests/test_c4m/crypto.rs` に追加する。
- README、`docs/c4m.md`、`skills/shiguredo-moqt/SKILL.md` を新しい API とバックエンド差し替え
  手順に合わせる。

## 完了条件

- CAT / COSE / DPoP / JWT / JWK の `CoseCrypto` を受け取る公開 API が `&dyn CoseCrypto` に
  なり、`AwsLcRsCrypto` をそのまま渡せる。
- `CryptoError::UnsupportedAlgorithm` が追加され、aws-lc-rs 実装が未対応アルゴリズムに使う。
- `aws-lc-rs` feature 無効の既定ビルドと no_std ビルドで aws-lc-rs が依存グラフに含まれない。
- `cargo test --workspace --locked`、`cargo test -p shiguredo_moqt --features aws-lc-rs`、
  `cargo clippy --workspace --all-targets --locked -- -D warnings`、
  `cargo fmt --all -- --check`、default / feature の rustdoc、no_std ビルドが通る。
- README / docs / skill が新しい API とバックエンド差し替え手順に追従している。

## 解決方法

- CAT / COSE / DPoP / JWT / JWK の `CoseCrypto` を受け取る公開 API を `&dyn CoseCrypto` に
  統一した。`CatToken::verify` / `verify_with` / `verify_bearer`、`CatTokenBuilder::build_*`、
  `DpopProof` / `CwtDpopProof` の検証・発行 API、`Jwk::thumbprint_sha256`、
  `JwsCompact::verify`、`CoseKey::cose_key_thumbprint_sha256` が対象である。
- `CryptoError::UnsupportedAlgorithm` を追加し、aws-lc-rs 実装が未対応のアルゴリズムに
  使うようにした。
- aws-lc-rs 実装は `src/c4m/crypto/aws_lc_rs.rs` の `AwsLcRsCrypto` のまま、
  `Cargo.toml` の optional feature `aws-lc-rs` で提供する。別クレートには分離しない。
  既定ビルドと no_std ビルドでは aws-lc-rs をリンクしない。
- `tests/test_c4m/crypto.rs` に `&dyn CoseCrypto` 経由の直接テストを追加した。
- README、`docs/c4m.md`、`skills/shiguredo-moqt/SKILL.md` に `&dyn CoseCrypto` と
  ESP32-P4 などでのバックエンド差し替え手順を記載した。
- `cargo test --workspace --locked`、`cargo test -p shiguredo_moqt --features aws-lc-rs`、
  `cargo clippy --workspace --all-targets --locked -- -D warnings`、
  `cargo fmt --all -- --check`、default / feature の rustdoc、no_std ビルド、
  fuzz の fmt / clippy / check、`prek run --all-files` を確認した。
