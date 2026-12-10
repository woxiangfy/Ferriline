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

/// 用 PEM 证书与私钥构造服务端 TLS 接收器
pub fn acceptor_from_pem(cert_pem: &str, key_pem: &str) -> Result<TlsAcceptor, Error> {
    acceptor_from_pem_alpn(cert_pem, key_pem, &[ALPN])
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
    let certs = certs_from_pem(cert_pem)?;
    let key = key_from_pem(key_pem)?;

    let mut config = rustls::ServerConfig::builder()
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
}
