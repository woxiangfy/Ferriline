//! 接入方式（原「承载」）元数据：代码事实的唯一来源。
//!
//! ADR-015 起这里**没有**数据库对应表——「这个端口允许哪些方式」归接入点
//! （`bridge_endpoints.methods`）；握手路径自 ADR-016 起是服务器级设置
//! （`settings.bridge_path`），所有接入点共用。
//! 留在代码里的只有三件不该由人配的事：方式叫什么、是否自带加密、属 TCP 还是 UDP。
//!
//! **本表是两端共享的规格表，不是 wire 定义**：它不参与编解码，两端各自编译进同一个
//! 常量即自然对齐。改这里只影响「哪些方式可用、怎么排序」，不会让新老版本的字节流互通性
//! 发生变化；真正的 wire 变更仍受 `AGENTS.md` 4.1 的双端同步约束。

/// 老版本固定握手路径
///
/// 仅作为调试模式（裸 token 且未给 `--path`）的兜底；接入码 v3 总是显式携带
/// 服务器级路径。固定路径本身是指纹，不再作为默认值。
pub const LEGACY_PATH: &str = "/__frl/bridge";

/// 一个接入方式的静态描述
#[derive(Debug, Clone, Copy)]
pub struct CarrierMeta {
    /// 与 `bridge_endpoints.methods` 里的一致
    pub name: &'static str,
    /// 传输是否自带加密：`strict` 预设只放行加密方式
    pub secure: bool,
    /// 当前版本是否已实现（未实现的不进协商集合）
    pub implemented: bool,
    /// 客户端尝试顺序（越小越先）
    pub rank: u8,
}

/// 全部已知接入方式（顺序即默认勾选顺序）
pub const CARRIERS: [CarrierMeta; 6] = [
    CarrierMeta {
        name: "tcp",
        secure: false,
        implemented: true,
        rank: 9,
    },
    CarrierMeta {
        name: "tls",
        secure: true,
        implemented: true,
        rank: 2,
    },
    CarrierMeta {
        name: "wss",
        secure: true,
        implemented: true,
        rank: 1,
    },
    CarrierMeta {
        name: "httpupgrade",
        secure: true,
        implemented: true,
        rank: 3,
    },
    CarrierMeta {
        name: "quic",
        secure: true,
        implemented: true,
        rank: 4,
    },
    CarrierMeta {
        name: "ws",
        secure: false,
        implemented: true,
        rank: 8,
    },
];

/// 按名称取元数据
pub fn get(name: &str) -> Option<&'static CarrierMeta> {
    CARRIERS.iter().find(|meta| meta.name == name)
}

/// 是否为已知方式
pub fn is_known(name: &str) -> bool {
    get(name).is_some()
}

/// 是否已实现（可进协商集合）
pub fn implemented(name: &str) -> bool {
    get(name).is_some_and(|meta| meta.implemented)
}

/// 接入码端点顺序；未知方式排到最后
pub fn rank(name: &str) -> u8 {
    get(name).map_or(u8::MAX, |meta| meta.rank)
}

/// 该方式是否走 UDP
///
/// 除 quic 之外全部走 TCP。接入点因此不需要 `tcp` / `udp` 两个开关：
/// 勾了 quic 就要占 UDP 端口，勾了别的方式就要占 TCP 端口，两者端口空间独立，
/// 所以同一个端口号天然可以同时开两种。
pub fn is_udp(name: &str) -> bool {
    name == "quic"
}

/// 是否写进接入码
///
/// TCP 族只声明 HTTP 类（wss / httpupgrade）：它们的 ALPN 统一是标准 `http/1.1`，
/// ClientHello 与普通 HTTPS 流量一致。裸 `tls`（ALPN `frl/1`）会暴露自定义协议特征，
/// 与明文 `ws` / `tcp` 一起降为调试方式——仍可显式启用，但不进接入码。
pub fn advertised(name: &str) -> bool {
    matches!(name, "wss" | "httpupgrade" | "quic")
}

/// 新建接入点时默认勾上的方式：接入码会声明的那些（调试方式要人显式勾）
pub fn default_methods() -> Vec<&'static str> {
    let mut names: Vec<&'static str> = CARRIERS
        .iter()
        .filter(|meta| meta.implemented && advertised(meta.name))
        .map(|meta| meta.name)
        .collect();
    names.sort_by_key(|name| rank(name));
    names
}

/// 规范顺序：按 rank 排序并去重，保证同一组方式在 DB / 日志 / 接入码里写法一致
pub fn normalize(methods: &[String]) -> Vec<String> {
    let mut list: Vec<String> = methods
        .iter()
        .filter(|name| implemented(name))
        .map(|name| name.to_ascii_lowercase())
        .collect();
    list.sort_by_key(|name| rank(name));
    list.dedup();
    list
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_unique_and_ranked() {
        let mut names: Vec<&str> = CARRIERS.iter().map(|meta| meta.name).collect();
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), CARRIERS.len());
        assert_eq!(rank("wss"), 1);
        assert_eq!(rank("unknown"), u8::MAX);
    }

    #[test]
    fn only_quic_rides_udp() {
        assert!(is_udp("quic"));
        for name in ["tls", "wss", "httpupgrade", "ws", "tcp"] {
            assert!(!is_udp(name), "{name} 应走 TCP");
        }
    }

    #[test]
    fn default_methods_are_only_advertised_ones() {
        let methods = default_methods();
        assert!(methods.contains(&"wss"));
        assert!(methods.contains(&"httpupgrade"));
        assert!(methods.contains(&"quic"));
        assert!(!methods.contains(&"tls"), "裸 tls 仅供调试，不进接入码");
        assert!(!methods.contains(&"tcp"), "明文不该默认勾上");
        assert!(!methods.contains(&"ws"), "明文不该默认勾上");
    }

    #[test]
    fn advertised_is_http_family_plus_quic() {
        for name in ["wss", "httpupgrade", "quic"] {
            assert!(advertised(name), "{name} 应进接入码");
        }
        for name in ["tls", "ws", "tcp"] {
            assert!(!advertised(name), "{name} 只应作为调试方式");
        }
    }

    #[test]
    fn normalize_sorts_and_drops_unknown() {
        let methods = vec![
            "quic".to_string(),
            "WSS".to_string(),
            "nope".to_string(),
            "wss".to_string(),
            "tls".to_string(),
        ];
        assert_eq!(normalize(&methods), vec!["wss", "tls", "quic"]);
    }
}
