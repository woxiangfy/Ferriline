//! 自签证书：首次启动自动生成，接入码内嵌 SPKI pin（ADR-013）。
//!
//! MVP 不做证书管理：不提供上传、续期、吊销。换证书或换机器后需重新发放接入码。

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

/// 证书文件名
const CERT_FILE: &str = "cert.pem";
/// 私钥文件名
const KEY_FILE: &str = "key.pem";

/// 服务端 TLS 材料
#[derive(Debug, Clone)]
pub struct ServerCert {
    /// `sha256:<hex>` 形式的 SPKI 指纹
    pub pin: String,
    pub cert_pem: String,
    pub key_pem: String,
    /// 是否为本次启动新生成
    pub generated: bool,
}

/// 确保 `tls_dir` 下存在可用证书，返回证书与 pin
pub fn ensure_cert(tls_dir: &Path) -> Result<ServerCert> {
    let cert_path = tls_dir.join(CERT_FILE);
    let key_path = tls_dir.join(KEY_FILE);

    if cert_path.exists() && key_path.exists() {
        let cert_pem = std::fs::read_to_string(&cert_path)
            .with_context(|| format!("读取证书失败: {}", cert_path.display()))?;
        let key_pem = std::fs::read_to_string(&key_path)
            .with_context(|| format!("读取私钥失败: {}", key_path.display()))?;
        let digest = frl_transport::tls::spki_sha256_from_pem(&cert_pem)
            .context("证书解析失败，可删除 tls 目录后重新生成")?;
        return Ok(ServerCert {
            pin: frl_proto::invite::format_pin(&digest),
            cert_pem,
            key_pem,
            generated: false,
        });
    }

    std::fs::create_dir_all(tls_dir)
        .with_context(|| format!("创建证书目录失败: {}", tls_dir.display()))?;
    let (cert_pem, key_pem) = generate_self_signed()?;
    write_private(&cert_path, cert_pem.as_bytes(), false)?;
    write_private(&key_path, key_pem.as_bytes(), true)?;

    let digest = frl_transport::tls::spki_sha256_from_pem(&cert_pem)?;
    Ok(ServerCert {
        pin: frl_proto::invite::format_pin(&digest),
        cert_pem,
        key_pem,
        generated: true,
    })
}

/// 证书 DER 的 SHA-256 指纹（大写、冒号分隔）
///
/// 与 `openssl x509 -fingerprint -sha256 -in cert.pem` 的输出同格式——自签证书唯一的
/// 信任锚就是「用户自己核对这串指纹」，格式不一致等于让用户手动换算，等于不做。
pub fn der_fingerprint(cert_pem: &str) -> Result<String> {
    use sha2::{Digest, Sha256};
    let chain = frl_transport::tls::certs_from_pem(cert_pem)?;
    let digest = Sha256::digest(chain[0].as_ref());
    Ok(digest
        .iter()
        .map(|byte| format!("{byte:02X}"))
        .collect::<Vec<_>>()
        .join(":"))
}

/// 生成自签证书（默认算法由 rcgen 决定，当前为 ECDSA P-256）
fn generate_self_signed() -> Result<(String, String)> {
    let mut params = rcgen::CertificateParams::new(vec![
        "localhost".to_string(),
        "frl".to_string(),
        "127.0.0.1".to_string(),
        "::1".to_string(),
    ])
    .context("构造证书参数失败")?;
    params
        .distinguished_name
        .push(rcgen::DnType::CommonName, "frl server");

    let key_pair = rcgen::KeyPair::generate().context("生成密钥对失败")?;
    let cert = params.self_signed(&key_pair).context("生成自签证书失败")?;
    Ok((cert.pem(), key_pair.serialize_pem()))
}

/// 写文件；私钥在 Unix 上收紧权限，Windows 依赖目录 ACL
fn write_private(path: &PathBuf, contents: &[u8], private: bool) -> Result<()> {
    std::fs::write(path, contents).with_context(|| format!("写入文件失败: {}", path.display()))?;
    #[cfg(unix)]
    if private {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
            .with_context(|| format!("设置私钥权限失败: {}", path.display()))?;
    }
    #[cfg(not(unix))]
    let _ = private;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generates_then_reuses_certificate() {
        let dir = std::env::temp_dir().join(format!("frl-cert-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);

        let first = ensure_cert(&dir).expect("首次生成证书");
        assert!(first.generated);
        assert!(first.pin.starts_with("sha256:"));
        assert_eq!(first.pin.len(), 7 + 64);

        let second = ensure_cert(&dir).expect("复用已有证书");
        assert!(!second.generated);
        assert_eq!(second.pin, first.pin);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
