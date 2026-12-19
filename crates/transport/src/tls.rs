//! TLS 承载：服务端用自签证书监听，客户端用 SPKI pin 校验（ADR-013）。

use std::sync::Arc;
use std::time::Duration;

use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{DigitallySignedStruct, SignatureScheme};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use tokio::net::TcpStream;
use tokio_rustls::client::TlsStream;
use tokio_rustls::{TlsAcceptor, TlsConnector};

use crate::Error;

/// ALPN 标识，客户端与服务端必须一致
pub const ALPN: &[u8] = b"frl/1";

/// HTTP 族的 ALPN：`ws`/`wss`/`httpupgrade` 在 TLS 里要先当 HTTP/1.1 用
///
/// ADR-014 的接入点把「承载」从端口属性改成连接属性，TCP 接入点上一句 TLS ClientHello
/// 既可能是裸 `tls` 承载，也可能是包了 HTTP Upgrade 的 `wss`/`httpupgrade`，
/// 只能靠 ALPN 先分开这两类。
pub const ALPN_HTTP: &[u8] = b"http/1.1";

/// 安装 rustls 加密后端（进程内只需成功一次）
///
/// 选 ring 而非 aws-lc-rs：Windows 上无需额外构建工具；本项目不追求抗审查/后量子特性。
#[allow(deprecated)]
pub fn install_crypto_provider() {
    let _ = rustls::crypto::ring::default_provider().install_default();
}

/// ring 加密后端（与 `install_crypto_provider` 同一实现）
#[allow(deprecated)]
pub fn crypto_provider() -> Arc<rustls::crypto::CryptoProvider> {
    Arc::new(rustls::crypto::ring::default_provider())
}

/// 计算证书的 SPKI SHA-256（与接入码中的 pin 对应）
pub fn spki_sha256(cert_der: &[u8]) -> Result<[u8; 32], Error> {
    let (_, cert) =
        x509_parser::parse_x509_certificate(cert_der).map_err(|_| Error::BadCertificate)?;
    let digest = Sha256::digest(cert.tbs_certificate.subject_pki.raw);
    let mut out = [0u8; 32];
    out.copy_from_slice(&digest);
    Ok(out)
}

/// 从 PEM 证书计算 SPKI SHA-256
pub fn spki_sha256_from_pem(cert_pem: &str) -> Result<[u8; 32], Error> {
    let der = rustls_pemfile::certs(&mut cert_pem.as_bytes())
        .next()
        .transpose()?
        .ok_or(Error::BadCertificate)?;
    spki_sha256(der.as_ref())
}

/// 构造服务端 TLS 接收器，并列出允许协商的 ALPN（顺序即优先级）
///
/// 接入点需要同时接受 `frl/1`（裸 `tls`）与 `http/1.1`（`wss`/`httpupgrade`），
/// 握手结束后再按协商结果分流。
pub fn acceptor_from_pem_alpn(
    cert_pem: &str,
    key_pem: &str,
    alpns: &[&[u8]],
) -> Result<TlsAcceptor, Error> {
    acceptor_from_pem_alpn_min_version(cert_pem, key_pem, alpns, TlsMinVersion::Tls12)
}

/// 数据面 TLS 最低版本（按安全预设收紧，见 05 册 §8.4）
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TlsMinVersion {
    /// TLS 1.2 及以上（`compat` 预设）
    Tls12,
    /// 仅 TLS 1.3（`strict` / `balanced` 预设）
    Tls13,
}

impl TlsMinVersion {
    /// 给日志 / JSON 展示用的版本号
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Tls12 => "1.2",
            Self::Tls13 => "1.3",
        }
    }

    fn protocol_versions(self) -> &'static [&'static rustls::SupportedProtocolVersion] {
        static TLS13_PLUS: &[&rustls::SupportedProtocolVersion] =
            &[&rustls::version::TLS13, &rustls::version::TLS12];
        static TLS13_ONLY: &[&rustls::SupportedProtocolVersion] = &[&rustls::version::TLS13];
        match self {
            Self::Tls12 => TLS13_PLUS,
            Self::Tls13 => TLS13_ONLY,
        }
    }
}

/// 构造服务端 TLS 接收器，并指定允许的最低协议版本
///
/// 原先用 `ServerConfig::builder()`，rustls 默认同时接受 TLS 1.2/1.3：`balanced`
/// 与 `strict` 的「加密只走 TLS 1.3」在握手层并未落实，只有承载名约束。这里按
/// 预设下限显式传协议版本列表，握手阶段直接拒掉低于下限的 ClientHello。
pub fn acceptor_from_pem_alpn_min_version(
    cert_pem: &str,
    key_pem: &str,
    alpns: &[&[u8]],
    min_version: TlsMinVersion,
) -> Result<TlsAcceptor, Error> {
    let certs = certs_from_pem(cert_pem)?;
    let key = key_from_pem(key_pem)?;

    let mut config =
        rustls::ServerConfig::builder_with_protocol_versions(min_version.protocol_versions())
            .with_no_client_auth()
            .with_single_cert(certs, key)?;
    config.alpn_protocols = alpns.iter().map(|alpn| alpn.to_vec()).collect();
    Ok(TlsAcceptor::from(Arc::new(config)))
}

/// 从 PEM 解析证书链（QUIC 端点复用）
pub fn certs_from_pem(cert_pem: &str) -> Result<Vec<CertificateDer<'static>>, Error> {
    let certs: Vec<CertificateDer<'static>> =
        rustls_pemfile::certs(&mut cert_pem.as_bytes()).collect::<Result<_, _>>()?;
    if certs.is_empty() {
        return Err(Error::BadCertificate);
    }
    Ok(certs)
}

/// 从 PEM 解析私钥（QUIC 端点复用）
pub fn key_from_pem(key_pem: &str) -> Result<rustls::pki_types::PrivateKeyDer<'static>, Error> {
    rustls_pemfile::private_key(&mut key_pem.as_bytes())?.ok_or(Error::MissingPrivateKey)
}

/// 只信任 SPKI pin 的 rustls 客户端配置（QUIC 与 TLS 承载共用同一套校验）
pub fn client_config_with_pin(expected_pin: [u8; 32]) -> rustls::ClientConfig {
    client_config_with_pin_alpn(expected_pin, ALPN)
}

/// 只信任 SPKI pin，并指定要协商的 ALPN（接入点内区分 `tls` 与 HTTP 族）
pub fn client_config_with_pin_alpn(expected_pin: [u8; 32], alpn: &[u8]) -> rustls::ClientConfig {
    let verifier = Arc::new(PinVerifier {
        expected: expected_pin,
        provider: crypto_provider(),
    });
    let mut config = rustls::ClientConfig::builder()
        .dangerous()
        .with_custom_certificate_verifier(verifier)
        .with_no_client_auth();
    config.alpn_protocols = vec![alpn.to_vec()];
    config
}

/// 只信任 SPKI pin 的证书校验器：不依赖系统 CA，也不校验证书链与域名
#[derive(Debug)]
struct PinVerifier {
    expected: [u8; 32],
    provider: Arc<rustls::crypto::CryptoProvider>,
}

impl ServerCertVerifier for PinVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        let digest = spki_sha256(end_entity.as_ref())
            .map_err(|_| rustls::Error::General("证书解析失败".into()))?;
        if digest.ct_eq(&self.expected).into() {
            Ok(ServerCertVerified::assertion())
        } else {
            Err(rustls::Error::General("服务端证书指纹不匹配".into()))
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}

/// 拨号并完成 TLS 握手；`server_name` 仅用于 SNI，证书校验只看 pin
pub async fn dial(
    addr: &str,
    server_name: &str,
    expected_pin: [u8; 32],
    timeout: Duration,
) -> Result<TlsStream<TcpStream>, Error> {
    dial_with_alpn(addr, server_name, expected_pin, ALPN, timeout).await
}

/// 按指定 ALPN 拨号（接入点内 `wss`/`httpupgrade` 要用 `http/1.1`）
pub async fn dial_with_alpn(
    addr: &str,
    server_name: &str,
    expected_pin: [u8; 32],
    alpn: &[u8],
    timeout: Duration,
) -> Result<TlsStream<TcpStream>, Error> {
    let config = client_config_with_pin_alpn(expected_pin, alpn);

    let name = ServerName::try_from(server_name.to_string())
        .map_err(|_| Error::TlsHandshake(format!("非法的 SNI 名称: {server_name}")))?;

    let tcp = tokio::time::timeout(timeout, TcpStream::connect(addr))
        .await
        .map_err(|_| Error::Timeout)??;
    tcp.set_nodelay(true)?;

    let connector = TlsConnector::from(Arc::new(config));
    let stream = tokio::time::timeout(timeout, connector.connect(name, tcp))
        .await
        .map_err(|_| Error::Timeout)?
        .map_err(|e| Error::TlsHandshake(e.to_string()))?;
    Ok(stream)
}

/// 取 `host:port` 中的 host，用于 SNI（IP 地址也可直接使用）
pub fn host_of(addr: &str) -> &str {
    match addr.rsplit_once(':') {
        Some((host, _)) if !host.is_empty() => host.trim_matches(['[', ']']),
        _ => addr,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_extraction() {
        assert_eq!(host_of("127.0.0.1:8024"), "127.0.0.1");
        assert_eq!(host_of("example.com:443"), "example.com");
        assert_eq!(host_of("[::1]:8024"), "::1");
        assert_eq!(host_of("example.com"), "example.com");
    }

    #[test]
    fn tls_min_version_labels() {
        assert_eq!(TlsMinVersion::Tls12.as_str(), "1.2");
        assert_eq!(TlsMinVersion::Tls13.as_str(), "1.3");
    }

    /// 最低版本仅在握手层生效：服务端 TLS1.3-only 必须拒掉 TLS1.2-only 客户端
    ///
    /// 用真实回环握手验证（而不是只看配置字段）：rustls 的版本协商失败发生在
    /// `accept` 阶段，只有走到这一步才证明「按预设收紧」不是纸面配置。
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn tls_min_version_gates_handshake() {
        install_crypto_provider();
        let cert = rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
        let cert_pem = cert.cert.pem();
        let key_pem = cert.signing_key.serialize_pem();
        let pin = spki_sha256_from_pem(&cert_pem).unwrap();

        static TLS12_ONLY: &[&rustls::SupportedProtocolVersion] = &[&rustls::version::TLS12];
        static TLS13_ONLY: &[&rustls::SupportedProtocolVersion] = &[&rustls::version::TLS13];
        let client_config =
            |client_versions: &'static [&'static rustls::SupportedProtocolVersion]| {
                let verifier = Arc::new(PinVerifier {
                    expected: pin,
                    provider: crypto_provider(),
                });
                let mut config =
                    rustls::ClientConfig::builder_with_protocol_versions(client_versions)
                        .dangerous()
                        .with_custom_certificate_verifier(verifier)
                        .with_no_client_auth();
                config.alpn_protocols = vec![ALPN.to_vec()];
                config
            };

        async fn try_connect(
            acceptor: TlsAcceptor,
            client: rustls::ClientConfig,
        ) -> Result<(), String> {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let server = tokio::spawn(async move {
                let (stream, _) = listener.accept().await.unwrap();
                tokio::time::timeout(Duration::from_secs(3), acceptor.accept(stream))
                    .await
                    .map_err(|_| "服务端握手超时".to_string())?
                    .map(|_| ())
                    .map_err(|err| err.to_string())
            });
            let stream = TcpStream::connect(addr).await.unwrap();
            let connector = TlsConnector::from(Arc::new(client));
            let name = ServerName::try_from("localhost").unwrap();
            let client_res =
                tokio::time::timeout(Duration::from_secs(3), connector.connect(name, stream))
                    .await
                    .map_err(|_| "客户端握手超时".to_string())?
                    .map(|_| ())
                    .map_err(|err| err.to_string());
            let server_res = server.await.unwrap();
            match (client_res, server_res) {
                (Ok(()), Ok(())) => Ok(()),
                _ => Err("握手未完成".to_string()),
            }
        }

        // 服务端只允许 TLS 1.3：TLS 1.2-only 客户端被拒；TLS 1.3 客户端通过
        let only13 =
            acceptor_from_pem_alpn_min_version(&cert_pem, &key_pem, &[ALPN], TlsMinVersion::Tls13)
                .unwrap();
        assert!(
            try_connect(only13.clone(), client_config(TLS12_ONLY))
                .await
                .is_err(),
            "TLS1.3-only 服务端必须拒绝 TLS1.2-only 客户端"
        );
        assert!(
            try_connect(only13, client_config(TLS13_ONLY)).await.is_ok(),
            "TLS1.3-only 服务端必须接受 TLS1.3 客户端"
        );

        // 服务端最低 TLS 1.2（compat）：TLS 1.2-only 客户端可以通过
        let allow12 =
            acceptor_from_pem_alpn_min_version(&cert_pem, &key_pem, &[ALPN], TlsMinVersion::Tls12)
                .unwrap();
        assert!(
            try_connect(allow12, client_config(TLS12_ONLY))
                .await
                .is_ok(),
            "最低 TLS1.2 的服务端必须接受 TLS1.2 客户端"
        );
    }
}
