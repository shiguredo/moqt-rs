//! TLS (rustls) のクライアント設定
//!
//! TCP + TLS (QMux と WebTransport over HTTP/2) と QUIC (native QUIC と WebTransport over
//! HTTP/3) で証明書の検証方法を共有する。ALPN だけが経路ごとに異なる。

use std::sync::Arc;

use rustls::pki_types::pem::PemObject;
use rustls_platform_verifier::BuilderVerifierExt;

use crate::error::{Result, TransportError};

/// rustls の暗号プロバイダ (aws-lc-rs) を返す
///
/// tobi-quic の TLS 設定が要求する provider と同一のものを返す。tobi_rustls の
/// provider はプロセスで 1 個だけ作られ、`TlsClientConfig::new` /
/// `TlsServerConfig::new` は rustls 設定の provider がこれと同一の `Arc` で
/// あることを要求する。
pub(crate) fn crypto_provider() -> Arc<rustls::crypto::CryptoProvider> {
    tobi_quic::tobi_rustls::aws_lc::crypto_provider().rustls_provider()
}

/// rustls のクライアント設定を tobi-quic の TLS 設定へ包む
///
/// tobi-quic は rustls 設定と暗号プロバイダを 1 つに束ねた設定を要求する。
/// rustls 設定は [`crypto_provider`] で構築したものでなければならない。
pub(crate) fn wrap_quic_client_tls_config(
    rustls: Arc<rustls::ClientConfig>,
) -> Result<tobi_quic::ClientTlsConfig> {
    let inner = tobi_quic::tobi_rustls::crypto::TlsClientConfig::new(
        tobi_quic::tobi_rustls::aws_lc::crypto_provider(),
        rustls,
    )
    .map_err(|e| {
        TransportError::Internal(format!("failed to configure the QUIC client TLS: {e}"))
    })?;
    Ok(tobi_quic::ClientTlsConfig::new(Arc::new(inner)))
}

/// rustls のサーバー設定を tobi-quic の TLS 設定へ包む
///
/// rustls 設定は [`crypto_provider`] で構築したものでなければならない。
/// テスト用の QUIC サーバーでだけ使う。
#[cfg(any(test, feature = "test-support"))]
pub(crate) fn wrap_quic_server_tls_config(
    rustls: Arc<rustls::ServerConfig>,
) -> Result<tobi_quic::ServerTlsConfig> {
    let inner = tobi_quic::tobi_rustls::crypto::TlsServerConfig::new(
        tobi_quic::tobi_rustls::aws_lc::crypto_provider(),
        rustls,
    )
    .map_err(|e| {
        TransportError::Internal(format!("failed to configure the QUIC server TLS: {e}"))
    })?;
    Ok(tobi_quic::ServerTlsConfig::new(Arc::new(inner)))
}

/// rustls のクライアント設定を構築する
///
/// 証明書の検証方法は次の順で決める。
///
/// - `insecure` が true: 証明書検証を行わない (開発用)。`ca_cert_pem` が指定されていても
///   無視する
/// - `ca_cert_pem` が指定されている: その CA 証明書だけをルートとして検証する
/// - どちらも指定されていない: `rustls-platform-verifier` で検証する
///
/// `alpn` は TLS の ALPN に載せる 1 要素で、経路ごとに異なる (`h2` / `h3` / `moqt-23`)。
///
/// 検証を無効化したことの警告はこの関数が出す。検証を無効化できるのは `insecure` を
/// 明示した場合だけであり、検証器の初期化に失敗しても検証を無効化しない。
///
/// # Errors
///
/// CA 証明書の PEM の解析 / 追加、またはプラットフォームの証明書検証器の初期化に
/// 失敗した場合は [`TransportError`] を返す。
pub(crate) fn build_client_config(
    ca_cert_pem: Option<&str>,
    insecure: bool,
    alpn: &[u8],
) -> Result<Arc<rustls::ClientConfig>> {
    let builder = rustls::ClientConfig::builder_with_provider(crypto_provider())
        .with_safe_default_protocol_versions()
        .map_err(|e| {
            TransportError::Internal(format!(
                "failed to configure the TLS protocol versions: {e}"
            ))
        })?;
    let builder = if insecure {
        if ca_cert_pem.is_some() {
            tracing::warn!(
                "TLS certificate verification is disabled (insecure mode); the CA certificate is ignored"
            );
        } else {
            tracing::warn!(
                "TLS certificate verification is disabled (insecure mode); the server certificate is not verified"
            );
        }
        // 開発用: 証明書検証を無効化する
        builder
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(NoCertificateVerification::new()))
    } else if let Some(pem) = ca_cert_pem {
        // 明示した CA だけを信頼し、既定の信頼ルートは追加しない。
        builder.with_root_certificates(roots_from_pem(pem)?)
    } else {
        builder.with_platform_verifier().map_err(|e| {
            TransportError::Internal(format!(
                "failed to initialize platform certificate verifier: {e}"
            ))
        })?
    };
    let mut tls_config = builder.with_no_client_auth();
    tls_config.alpn_protocols = vec![alpn.to_vec()];
    Ok(Arc::new(tls_config))
}

/// CA 証明書の PEM をファイルから読み込む
///
/// 読み込みに失敗した場合は `Err` にファイルパスと OS のエラーを含むメッセージを返す。
/// トランスポート種別ごとに [`TransportError`] の variant が異なるため、variant への
/// 変換は呼び出し側で行う。
pub(crate) fn read_ca_cert_pem(path: &str) -> std::result::Result<String, String> {
    std::fs::read_to_string(path).map_err(|e| format!("failed to read certificate '{path}': {e}"))
}

/// QUIC 用の rustls クライアント設定を構築する
///
/// `cert_path` が指定された場合は、そのファイルを CA 証明書として読み込んで検証を行う。
/// `insecure` が true の場合は証明書検証をスキップする (開発用)。どちらも指定されない
/// 場合は `rustls-platform-verifier` で検証する。`alpn` は QUIC の ALPN に載せる
/// 識別子 (`moqt-23` / `h3`) である。
pub(crate) fn build_quic_client_config(
    cert_path: Option<&str>,
    insecure: bool,
    alpn: &[u8],
) -> Result<Arc<rustls::ClientConfig>> {
    if insecure {
        return build_client_config(None, true, alpn);
    }
    match cert_path {
        Some(path) => {
            let pem = read_ca_cert_pem(path).map_err(TransportError::Quic)?;
            build_client_config(Some(&pem), false, alpn)
        }
        None => build_client_config(None, false, alpn),
    }
}

/// CA 証明書の PEM からルートストアを作る
///
/// PEM に複数の証明書が含まれる場合はすべて追加する。1 つでも解析できない、または
/// ルートとして追加できない証明書があればエラーにする (指定した CA を黙って捨てない)。
fn roots_from_pem(pem: &str) -> Result<rustls::RootCertStore> {
    let mut roots = rustls::RootCertStore::empty();
    for cert in rustls::pki_types::CertificateDer::pem_slice_iter(pem.as_bytes()) {
        let cert = cert.map_err(|e| {
            TransportError::Internal(format!("failed to parse the CA certificate: {e}"))
        })?;
        roots.add(cert).map_err(|e| {
            TransportError::Internal(format!("failed to add the CA certificate: {e}"))
        })?;
    }
    if roots.is_empty() {
        return Err(TransportError::Internal(
            "the provided CA certificate PEM contains no certificate".to_string(),
        ));
    }
    Ok(roots)
}

/// 証明書を検証しない `ServerCertVerifier` (開発用)
///
/// 署名検証だけは既定のプロバイダに委ね、証明書チェーンとサーバー名の検証を行わない。
#[derive(Debug)]
struct NoCertificateVerification(Arc<rustls::crypto::CryptoProvider>);

impl NoCertificateVerification {
    fn new() -> Self {
        Self(crypto_provider())
    }
}

impl rustls::client::danger::ServerCertVerifier for NoCertificateVerification {
    fn verify_server_cert(
        &self,
        _end_entity: &rustls::pki_types::CertificateDer<'_>,
        _intermediates: &[rustls::pki_types::CertificateDer<'_>],
        _server_name: &rustls::pki_types::ServerName<'_>,
        _ocsp_response: &[u8],
        _now: rustls::pki_types::UnixTime,
    ) -> std::result::Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        Ok(rustls::client::danger::ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &rustls::pki_types::CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> std::result::Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(
            message,
            cert,
            dss,
            &self.0.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &rustls::pki_types::CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> std::result::Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &self.0.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        self.0.signature_verification_algorithms.supported_schemes()
    }
}

#[cfg(test)]
mod tests {
    use base64ct::{Base64, Encoding};

    use super::*;

    /// CA 証明書ファイルの読み込みに失敗したら、パスと OS のエラーを含むメッセージを返す
    ///
    /// 存在しない固定名のパスを渡して失敗経路を固定する。テストの並列実行で他のテストと
    /// 衝突しないよう、このテスト専用のディレクトリ名とファイル名を使う (ファイルも
    /// ディレクトリも作らないため、常に読み込みに失敗する)。
    #[test]
    fn read_ca_cert_pem_reports_a_missing_file() {
        let path = std::env::temp_dir()
            .join("shiguredo-moqt-rs-read-ca-cert-pem-missing-test")
            .join("missing-ca-cert.pem");
        assert!(
            !path.exists(),
            "テストの前提として、パスが存在しないこと: {}",
            path.display()
        );
        let path_text = path
            .to_str()
            .expect("一時ディレクトリ配下のパスは UTF-8 であること");
        let error =
            read_ca_cert_pem(path_text).expect_err("存在しないファイルの読み込みは失敗すること");
        assert!(
            error.contains(path_text),
            "エラーに読み込めなかったファイルのパスが含まれること: {error}"
        );
        assert!(
            error.starts_with("failed to read certificate"),
            "読み込み失敗のエラーであることが分かること: {error}"
        );
    }

    /// 信頼ストアにない自己署名証明書を既定で拒否する
    ///
    /// OS の信頼ストアに追加していない自己署名証明書を提示し、三つの経路を実際の
    /// TLS ハンドシェイクで比較する。接続が成立する経路では ALPN も確認する。
    #[tokio::test]
    async fn untrusted_server_requires_explicit_trust_or_insecure() {
        let alpn = b"h2";
        let certified = rcgen::generate_simple_self_signed(vec!["localhost".to_string()])
            .expect("自己署名証明書を生成できること");
        let pem = format!(
            "-----BEGIN CERTIFICATE-----\n{}\n-----END CERTIFICATE-----\n",
            Base64::encode_string(certified.cert.der().as_ref())
        );
        let mut config = rustls::ServerConfig::builder_with_provider(crypto_provider())
            .with_safe_default_protocol_versions()
            .expect("既定の TLS プロトコルバージョンを構成できること")
            .with_no_client_auth()
            .with_single_cert(
                vec![certified.cert.der().clone()],
                rustls::pki_types::PrivateKeyDer::Pkcs8(
                    certified.signing_key.serialize_der().into(),
                ),
            )
            .expect("サーバー証明書を設定できること");
        config.alpn_protocols = vec![alpn.to_vec()];
        let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(config));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("ループバックで待ち受けられること");
        let addr = listener
            .local_addr()
            .expect("待ち受けアドレスを取得できること");

        for (ca, insecure) in [(None, false), (Some(pem.as_str()), false), (None, true)] {
            let config = build_client_config(ca, insecure, alpn)
                .expect("クライアントの TLS 設定を構築できること");
            let connector = tokio_rustls::TlsConnector::from(config);
            let name = rustls::pki_types::ServerName::try_from("localhost")
                .expect("サーバー名を解析できること");
            let (client, server) =
                tokio::time::timeout(std::time::Duration::from_secs(10), async {
                    tokio::join!(
                        async {
                            let tcp = tokio::net::TcpStream::connect(addr)
                                .await
                                .expect("TCP 接続を確立できること");
                            connector.connect(name, tcp).await
                        },
                        async {
                            let (tcp, _) =
                                listener.accept().await.expect("TCP 接続を受理できること");
                            acceptor.accept(tcp).await
                        },
                    )
                })
                .await
                .expect("ハンドシェイクの結果を取得できること");

            if ca.is_none() && !insecure {
                let error = client.expect_err("既定の検証で自己署名証明書を拒否すること");
                assert!(
                    matches!(
                        error
                            .get_ref()
                            .and_then(|e| e.downcast_ref::<rustls::Error>()),
                        Some(rustls::Error::InvalidCertificate(_))
                    ),
                    "接続は証明書の検証で失敗すること: {error}"
                );
            } else {
                let tls = client.expect("明示した設定では TLS 接続が成立すること");
                assert_eq!(
                    tls.get_ref().1.alpn_protocol(),
                    Some(alpn.as_slice()),
                    "指定した ALPN を交渉すること"
                );
                assert!(server.is_ok(), "サーバーでも TLS 接続が成立すること");
            }
        }
    }
}
