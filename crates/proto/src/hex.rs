//! 小写十六进制编码（全仓默认格式）。
//!
//! SHA-256 摘要入库（`clients.token_hash` / `api_tokens.token_hash`）、接入码的
//! 证书指纹、Schema ETag 与随机握手路径，都按「每字节两位小写、无分隔」输出；
//! 这是跨模块契约，只此一份实现。大写 / 冒号分隔的证书指纹（与 `openssl x509
//! -fingerprint` 对齐，`server::cert::der_fingerprint`）格式不同，不在此列。

/// 把字节序列编码为小写十六进制字符串（每字节两位，无分隔）
pub fn encode(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(DIGITS[(byte >> 4) as usize] as char);
        out.push(DIGITS[(byte & 0x0f) as usize] as char);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_lowercase_two_digits_per_byte() {
        assert_eq!(encode(&[]), "");
        assert_eq!(encode(&[0x00, 0x0f, 0xa5, 0xff]), "000fa5ff");
        assert_eq!(encode(b"abc"), "616263");
    }
}
