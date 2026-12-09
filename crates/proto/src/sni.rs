//! 从 ClientHello 里取 SNI，用于「一条端口按域名分流」。
//!
//! 只做**解析**，不做 TLS 终结：服务端只读 ClientHello 的 server_name，然后把整条
//! 连接原样转发给对应隧道，证书与密钥始终留在客户端侧。这样既不需要管理证书生命
//! 周期，也不会破坏端到端加密。
//!
//! 解析必须对任意字节序列「不 panic、不越界」：这段代码的输入直接来自公网。所有
//! 长度字段都用实际剩余长度兜住，取不到就返回 `None`（调用方按「无匹配」处理）。

/// 支持的 TLS record 类型：只有 handshake 才可能带 ClientHello
const RECORD_HANDSHAKE: u8 = 0x16;
/// handshake 类型：ClientHello
const HANDSHAKE_CLIENT_HELLO: u8 = 0x01;
/// extension 类型：server_name
const EXT_SERVER_NAME: u16 = 0x0000;
/// SNI 名字类型：host_name
const NAME_TYPE_HOST: u8 = 0;

/// 这条 TLS record 的总长度（含 5 字节记录头）
///
/// 只用于回答「当前缓冲区里的这条记录读完了没有」：ClientHello 可能跨多个 TCP 段
/// 到达，调用方据此决定是否继续等同一段剩余部分，而不是把半条记录当成「没有 SNI」。
pub fn record_len(buf: &[u8]) -> Option<usize> {
    if buf.len() < 5 || buf[0] != RECORD_HANDSHAKE {
        return None;
    }
    Some(5 + u16::from_be_bytes([buf[3], buf[4]]) as usize)
}

/// 从一段（可能被截断的）TLS 记录里取 SNI，统一转小写
///
/// 返回小写是因为主机名大小写不敏感，而路由表按字符串精确匹配——不归一化会出现
/// 「用 A.Example.com 访问命不中 a.example.com 这条隧道」的诡异问题。
pub fn server_name(buf: &[u8]) -> Option<String> {
    if buf.len() < 5 || buf[0] != RECORD_HANDSHAKE {
        return None;
    }
    let body = buf.get(5..)?;
    if body.first() != Some(&HANDSHAKE_CLIENT_HELLO) || body.len() < 4 {
        return None;
    }
    // handshake 头里的 3 字节长度：记录可能被截断，不能直接按它切，只用它做上界
    let hs_len = u32::from_be_bytes([0, body[1], body[2], body[3]]) as usize;
    let hs = body.get(4..)?.get(..hs_len.min(body.len() - 4))?;

    let mut pos = 0usize;
    pos += 2; // client_version
    pos += 32; // random
    let session_len = *hs.get(pos)? as usize;
    pos += 1 + session_len;
    let cipher_len = u16::from_be_bytes([*hs.get(pos)?, *hs.get(pos + 1)?]) as usize;
    pos += 2 + cipher_len;
    let compression_len = *hs.get(pos)? as usize;
    pos += 1 + compression_len;
    // 老客户端可能没有 extensions 段
    let ext_total = u16::from_be_bytes([*hs.get(pos)?, *hs.get(pos + 1)?]) as usize;
    pos += 2;
    let ext_end = (pos + ext_total).min(hs.len());

    while pos + 4 <= ext_end {
        let kind = u16::from_be_bytes([hs[pos], hs[pos + 1]]);
        let len = u16::from_be_bytes([hs[pos + 2], hs[pos + 3]]) as usize;
        pos += 4;
        let data = hs.get(pos..pos + len)?;
        if kind == EXT_SERVER_NAME {
            return host_name(data);
        }
        pos += len;
    }
    None
}

/// ServerNameList 结构：`[list_len u16][name_type u8][len u16][name]...`
fn host_name(data: &[u8]) -> Option<String> {
    let list_len = u16::from_be_bytes([*data.first()?, *data.get(1)?]) as usize;
    let end = (2 + list_len).min(data.len());
    let mut pos = 2;
    while pos + 3 <= end {
        let name_type = data[pos];
        let name_len = u16::from_be_bytes([data[pos + 1], data[pos + 2]]) as usize;
        pos += 3;
        let raw = data.get(pos..pos + name_len)?;
        pos += name_len;
        if name_type == NAME_TYPE_HOST {
            let name = std::str::from_utf8(raw).ok()?.trim().to_ascii_lowercase();
            return (!name.is_empty()).then_some(name);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 造一个最小可解析的 ClientHello，SNI 为 `host`
    fn client_hello(host: &str) -> Vec<u8> {
        let mut ext = Vec::new();
        ext.extend_from_slice(&EXT_SERVER_NAME.to_be_bytes());
        let mut name = Vec::new();
        name.push(NAME_TYPE_HOST);
        name.extend_from_slice(&(host.len() as u16).to_be_bytes());
        name.extend_from_slice(host.as_bytes());
        let mut list = Vec::new();
        list.extend_from_slice(&(name.len() as u16).to_be_bytes());
        list.extend_from_slice(&name);
        ext.extend_from_slice(&(list.len() as u16).to_be_bytes());
        ext.extend_from_slice(&list);

        let mut body = Vec::new();
        body.extend_from_slice(&[0x03, 0x03]); // client_version
        body.extend_from_slice(&[0u8; 32]); // random
        body.push(0); // session_id 长度
        body.extend_from_slice(&2u16.to_be_bytes()); // cipher_suites 长度
        body.extend_from_slice(&[0x13, 0x01]); // TLS_AES_128_GCM_SHA256
        body.push(1); // compression_methods 长度
        body.push(0); // null
        body.extend_from_slice(&(ext.len() as u16).to_be_bytes());
        body.extend_from_slice(&ext);

        let mut hs = Vec::new();
        hs.push(HANDSHAKE_CLIENT_HELLO);
        let len = body.len();
        hs.extend_from_slice(&[(len >> 16) as u8, (len >> 8) as u8, len as u8]);
        hs.extend_from_slice(&body);

        let mut record = Vec::new();
        record.push(RECORD_HANDSHAKE);
        record.extend_from_slice(&[0x03, 0x01]); // record version
        record.extend_from_slice(&(hs.len() as u16).to_be_bytes());
        record.extend_from_slice(&hs);
        record
    }

    /// 在 server_name 之前插一个未知扩展，用来验证「跳过而不是失配」
    fn client_hello_with_prefix_ext(kind: &[u8], payload: &[u8], host: &str) -> Vec<u8> {
        let mut hello = client_hello(host);
        let mut prefix = Vec::new();
        prefix.extend_from_slice(kind);
        prefix.extend_from_slice(&(payload.len() as u16).to_be_bytes());
        prefix.extend_from_slice(payload);

        // 定位 server_name 扩展：用「已知结构」反推更麻烦，直接重建一遍更清楚
        let mut ext = prefix.clone();
        let mut name = Vec::new();
        name.push(NAME_TYPE_HOST);
        name.extend_from_slice(&(host.len() as u16).to_be_bytes());
        name.extend_from_slice(host.as_bytes());
        let mut list = Vec::new();
        list.extend_from_slice(&(name.len() as u16).to_be_bytes());
        list.extend_from_slice(&name);
        ext.extend_from_slice(&EXT_SERVER_NAME.to_be_bytes());
        ext.extend_from_slice(&(list.len() as u16).to_be_bytes());
        ext.extend_from_slice(&list);

        let mut body = Vec::new();
        body.extend_from_slice(&[0x03, 0x03]);
        body.extend_from_slice(&[0u8; 32]);
        body.push(0);
        body.extend_from_slice(&2u16.to_be_bytes());
        body.extend_from_slice(&[0x13, 0x01]);
        body.push(1);
        body.push(0);
        body.extend_from_slice(&(ext.len() as u16).to_be_bytes());
        body.extend_from_slice(&ext);

        let mut hs = Vec::new();
        hs.push(HANDSHAKE_CLIENT_HELLO);
        let len = body.len();
        hs.extend_from_slice(&[(len >> 16) as u8, (len >> 8) as u8, len as u8]);
        hs.extend_from_slice(&body);

        hello.clear();
        hello.push(RECORD_HANDSHAKE);
        hello.extend_from_slice(&[0x03, 0x01]);
        hello.extend_from_slice(&(hs.len() as u16).to_be_bytes());
        hello.extend_from_slice(&hs);
        hello
    }

    #[test]
    fn extracts_and_lowercases_the_host() {
        let hello = client_hello("A.Example.COM");
        assert_eq!(server_name(&hello).as_deref(), Some("a.example.com"));
    }

    #[test]
    fn tolerates_a_truncated_record() {
        let hello = client_hello("example.com");
        // 真实场景里 peek 只拿到前若干字节：截断不能 panic，也不能瞎猜
        for cut in [0, 1, 4, 5, 10, 40, hello.len() - 1] {
            let _ = server_name(&hello[..cut]);
        }
        assert_eq!(server_name(&hello[..hello.len() - 1]), None);
    }

    #[test]
    fn rejects_non_tls_and_garbage() {
        assert_eq!(server_name(b""), None);
        assert_eq!(server_name(b"GET / HTTP/1.1\r\n"), None);
        assert_eq!(
            server_name(&[0x16, 0x03, 0x01, 0x00, 0x05, 0x02, 0, 0, 1, 0]),
            None
        );
        // 随机字节不能触发 panic
        for seed in 0u8..64 {
            let data: Vec<u8> = (0..96u16).map(|i| (i as u8).wrapping_add(seed)).collect();
            let _ = server_name(&data);
        }
    }

    #[test]
    fn record_len_tells_caller_how_much_is_still_missing() {
        let hello = client_hello("example.com");
        // 完整记录：声明长度与实际长度一致
        assert_eq!(record_len(&hello), Some(hello.len()));
        // 截断一半：声明长度不变，调用方据此继续等剩余字节
        let half = &hello[..hello.len() / 2];
        assert_eq!(record_len(half), Some(hello.len()));
        assert_eq!(server_name(half), None, "半条记录不能瞎猜");
        // 非 handshake 记录与过短输入没有长度语义
        assert_eq!(record_len(b"GET /"), None);
        assert_eq!(record_len(&[0x17, 0x03, 0x03, 0x00, 0x10]), None);
    }

    #[test]
    fn skips_unknown_extensions() {
        // 在 server_name 之前放一个未知扩展（0x0017 extended_master_secret 之类的常见项）
        let hello = client_hello_with_prefix_ext(&[0x00, 0x17], &[0u8; 3], "example.com");
        assert_eq!(server_name(&hello).as_deref(), Some("example.com"));
    }
}
