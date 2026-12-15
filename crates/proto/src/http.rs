//! 从 HTTP/1.x 请求头里取 `Host`，用于「一条端口按域名分流」。
//!
//! 与 [`super::sni`] 同级定位：只做**解析**，不终结 HTTP、不解析语义、不改写字节——
//! 服务端只读请求行与头部的 `Host`，命中后把整条连接原样转发给对应隧道，之后的请求
//! （包括 keep-alive 上后续不同 `Host` 的请求）仍走同一条上游连接。
//!
//! 解析必须对任意字节序列「不 panic、不越界」：输入直接来自公网。调用方契约：
//! 先在 8 KiB 缓冲内等到 `\r\n\r\n`（超长或 3 s 超时由调用方关闭），出现后再调用
//! [`parse_host`]；返回 `None` 一律关闭连接。

/// Host 头的最大域名长度（与 [`is_hostname`] 同口径）
const MAX_HOST_LEN: usize = 253;
/// 单个标签最大长度
const MAX_LABEL_LEN: usize = 63;

/// 请求/头名用的 RFC 7230 token 字符
fn is_token_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric()
        || matches!(
            byte,
            b'!' | b'#'
                | b'$'
                | b'%'
                | b'&'
                | b'\''
                | b'*'
                | b'+'
                | b'-'
                | b'.'
                | b'^'
                | b'_'
                | b'`'
                | b'|'
                | b'~'
        )
}

/// 主机名校验：RFC 1123 风格（ASCII 字母数字与 `-`，段间 `.`），拒绝通配符与端口
///
/// 与 store 建隧道时的校验同一口径：不做「尽力猜测」，`*.example.com`、带端口、
/// 路径、空标签与非 ASCII（IDN 需 punycode）一律拒绝。
pub fn is_hostname(host: &str) -> bool {
    if host.is_empty() || host.len() > MAX_HOST_LEN || host.contains('/') || host.contains(':') {
        return false;
    }
    host.split('.').all(|label| {
        !label.is_empty()
            && label.len() <= MAX_LABEL_LEN
            && !label.starts_with('-')
            && !label.ends_with('-')
            && label
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
    })
}

/// 从一段完整的 HTTP/1.x 请求头（须已含 `\r\n\r\n`）里取归一化后的 `Host`
///
/// 规则：
/// - 只接受 `METHOD SP request-target SP HTTP/1.0|1.1 CRLF` + 头部到 `CRLFCRLF`；
/// - `Host` 大小写不敏感，去 `:port`、去结尾 `.`、ASCII 小写；
/// - `Host` 缺失或出现多次 → `None`（防请求走私式歧义）；HTTP/1.0 与 CONNECT 需要
///   调用方自行判断——这里只要求「存在唯一合法的 Host」；
/// - absolute-form 请求行合法，但**以 `Host` 头为准**；
/// - HTTP/2 明文先验知识 `PRI * HTTP/2.0` 不解析（版本不是 1.x）→ `None`；
/// - 域名不符合 [`is_hostname`]（含非 ASCII、IPv6 字面量）→ `None`。
pub fn parse_host(buf: &[u8]) -> Option<String> {
    let end = header_end(buf)?;
    parse_host_at(buf, end)
}

/// 已知道头部结束位置时直接解析，避免再扫一遍 `\r\n\r\n`
///
/// `end` 必须是 [`header_end`] 的返回值（`\r\n\r\n` 起点）；不合法位置返回 `None`。
pub fn parse_host_at(buf: &[u8], end: usize) -> Option<String> {
    if !buf.get(end..)?.starts_with(b"\r\n\r\n") {
        return None;
    }
    let head = &buf[..end];
    // 请求行
    let line_end = find_crlf(head, 0)?;
    let request_line = &head[..line_end];
    let mut parts = request_line.split(|&byte| byte == b' ');
    let method = parts.next()?;
    let target = parts.next()?;
    let version = parts.next()?;
    if parts.next().is_some() {
        return None;
    }
    if method.is_empty() || !method.iter().all(|&byte| is_token_byte(byte)) {
        return None;
    }
    if target.is_empty() || target.iter().any(|&byte| byte <= b' ' || byte == 0x7f) {
        return None;
    }
    if version != b"HTTP/1.1" && version != b"HTTP/1.0" {
        return None;
    }

    // 头部逐行解析：只关心 Host，其余头按语法跳过
    // `head` 不含结尾的空行，最后一行头部结束于 `head.len()`（没有尾随 CRLF）
    let mut cursor = line_end + 2;
    let mut host: Option<&[u8]> = None;
    while cursor < head.len() {
        let (line, next) = match find_crlf(head, cursor) {
            Some(line_end) => (&head[cursor..line_end], line_end + 2),
            None => (&head[cursor..], head.len()),
        };
        cursor = next;
        if line.is_empty() {
            continue;
        }
        let colon = line.iter().position(|&byte| byte == b':')?;
        let name = &line[..colon];
        if name.is_empty() || !name.iter().all(|&byte| is_token_byte(byte)) {
            return None;
        }
        if name.eq_ignore_ascii_case(b"host") {
            if host.is_some() {
                return None;
            }
            host = Some(line[colon + 1..].trim_ascii());
        }
    }
    let raw = host?;
    normalize_host(raw)
}

/// 找到 `\r\n\r\n` 的位置（返回其起始下标；找不到即头部不完整）
///
/// 公开给调用方：peek 循环先判断「头部到齐」再调 [`parse_host_at`]，不必解析里再扫一遍。
pub fn header_end(buf: &[u8]) -> Option<usize> {
    // 至少要有请求行 + 空行
    buf.windows(4).position(|window| window == b"\r\n\r\n")
}

/// 从 `from` 起找下一个 `\r\n`（返回 `\r` 的位置）
fn find_crlf(buf: &[u8], from: usize) -> Option<usize> {
    if from >= buf.len() {
        return None;
    }
    buf[from..]
        .windows(2)
        .position(|window| window == b"\r\n")
        .map(|offset| from + offset)
}

/// Host 头值归一化：去空白、去 `:port`、去结尾 `.`、ASCII 小写并校验主机名
fn normalize_host(raw: &[u8]) -> Option<String> {
    if raw.is_empty() || raw.iter().any(|&byte| !byte.is_ascii()) {
        return None;
    }
    let mut host = raw;
    if let Some(colon) = host.iter().rposition(|&byte| byte == b':') {
        let port = &host[colon + 1..];
        // 只允许「主机:数字端口」；IPv6 字面量带多个冒号会在这里被拒
        if port.is_empty() || !port.iter().all(|byte| byte.is_ascii_digit()) {
            return None;
        }
        host = &host[..colon];
        if host.contains(&b':') {
            return None;
        }
    }
    if let Some(stripped) = host.strip_suffix(b".") {
        host = stripped;
    }
    let text = std::str::from_utf8(host).ok()?.to_ascii_lowercase();
    is_hostname(&text).then_some(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn req(head: &str) -> Vec<u8> {
        format!("{head}\r\n\r\n").into_bytes()
    }

    #[test]
    fn extracts_host_and_normalizes_it() {
        let cases = [
            ("GET / HTTP/1.1\r\nHost: Example.COM", "example.com"),
            (
                "GET /index.html HTTP/1.1\r\nHost: a.example.com:8080",
                "a.example.com",
            ),
            ("GET / HTTP/1.0\r\nHost: a.example.com.", "a.example.com"),
            // 大小写不敏感的头名 + 前后空白
            ("GET / HTTP/1.1\r\nhOsT:   a.Example.com  ", "a.example.com"),
            // 其它头在前、absolute-form 请求行也以 Host 为准
            (
                "GET http://other.example.com/x HTTP/1.1\r\nUser-Agent: t\r\nHost: real.example.com",
                "real.example.com",
            ),
        ];
        for (input, expected) in cases {
            assert_eq!(
                parse_host(&req(input)).as_deref(),
                Some(expected),
                "{input}"
            );
        }
    }

    #[test]
    fn rejects_missing_duplicate_and_malformed_host() {
        assert_eq!(parse_host(&req("GET / HTTP/1.0")), None, "无 Host");
        assert_eq!(parse_host(&req("GET / HTTP/1.1\r\nUser-Agent: x")), None);
        assert_eq!(
            parse_host(&req(
                "GET / HTTP/1.1\r\nHost: a.example.com\r\nHost: b.example.com"
            )),
            None,
            "重复 Host 必须关闭"
        );
        assert_eq!(
            parse_host(&req(
                "GET / HTTP/1.1\r\nHost: a.example.com\r\nHost: a.example.com"
            )),
            None
        );
        for bad in [
            "Host:",
            "Host: ",
            "Host: *.example.com",
            "Host: a.example.com:abc",
            "Host: [::1]:80",
            "Host: ::1",
            "Host: 例子.中国",
            "Host: bad..example.com",
            "Host: -bad.example.com",
        ] {
            let input = req(&format!("GET / HTTP/1.1\r\n{bad}"));
            assert_eq!(parse_host(&input), None, "{bad}");
        }
    }

    #[test]
    fn rejects_bad_request_lines_and_h2c_preface() {
        for line in [
            "GET /",
            "GET / HTTP/2.0",
            "GET / HTTP/1.1 extra",
            "GET  / HTTP/1.1",
            "GET / HTTP/1.1\t",
            " / HTTP/1.1",
            "G(E)T / HTTP/1.1",
            "PRI * HTTP/2.0",
            "GET /\x00 HTTP/1.1",
        ] {
            let input = req(&format!("{line}\r\nHost: a.example.com"));
            assert_eq!(parse_host(&input), None, "{line}");
        }
        assert_eq!(
            parse_host(b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n"),
            None,
            "h2c 先验知识不解析"
        );
    }

    #[test]
    fn rejects_incomplete_and_bad_header_syntax() {
        assert_eq!(parse_host(b""), None);
        // 头部尚未收全（没有 CRLFCRLF）
        assert_eq!(parse_host(b"GET / HTTP/1.1\r\nHost: a.example.com"), None);
        // 折叠头（obs-fold）
        let folded = b"GET / HTTP/1.1\r\nHost: a.example.com\r\n X: y\r\n\r\n";
        assert_eq!(parse_host(folded), None, "不支持的折叠头按非法关闭");
        let no_colon = b"GET / HTTP/1.1\r\nHost a.example.com\r\n\r\n";
        assert_eq!(parse_host(no_colon), None);
        // 超长 Host
        let long = format!("GET / HTTP/1.1\r\nHost: {}\r\n", "a".repeat(254));
        assert_eq!(parse_host(long.as_bytes()), None);
    }

    #[test]
    fn random_bytes_never_panic() {
        for seed in 0u8..128 {
            let data: Vec<u8> = (0..512u32)
                .map(|i| (i as u8).wrapping_mul(31).wrapping_add(seed))
                .collect();
            let _ = parse_host(&data);
        }
    }

    #[test]
    fn header_end_and_parse_host_at_match_parse_host() {
        let input = b"GET / HTTP/1.1\r\nHost: A.Example.com:8080\r\n\r\nbody";
        let end = header_end(input).expect("应找到头部结束");
        assert_eq!(
            end,
            input
                .windows(4)
                .position(|window| window == b"\r\n\r\n")
                .unwrap()
        );
        assert_eq!(parse_host_at(input, end).as_deref(), Some("a.example.com"));
        assert_eq!(parse_host_at(input, end), parse_host(input));
        // end 不在 CRLFCRLF 起点 / 越界 → None
        assert_eq!(parse_host_at(input, end + 1), None);
        assert_eq!(parse_host_at(input, input.len()), None);
        assert_eq!(parse_host_at(input, input.len() + 10), None);
        assert_eq!(parse_host_at(b"GET / HTTP/1.1\r\n", 0), None);
        assert_eq!(header_end(b"GET / HTTP/1.1\r\nHost: a"), None);
        assert_eq!(parse_host_at(b"", 0), None);
    }

    #[test]
    fn hostname_rules_match_store_contract() {
        assert!(is_hostname("a.example.com"));
        assert!(is_hostname("localhost"));
        assert!(is_hostname("127.0.0.1"), "IPv4 字面量允许按 Host 命中");
        assert!(!is_hostname(""));
        assert!(!is_hostname("*.example.com"));
        assert!(!is_hostname("a.example.com:443"));
        assert!(!is_hostname("https://a.example.com"));
        assert!(!is_hostname("bad..example.com"));
        assert!(!is_hostname(&"a".repeat(254)));
    }
}
