//! 承载（carrier）元数据：服务端种子、接入码端点排序、策略校验与监听注册共用一份定义。
//!
//! 新增承载只需在这里加一行，再在 transport 里实现对应的建连/监听；其余位置都从这里取，
//! 避免名称、是否加密、默认端口在多处硬编码后走样。

/// 一个承载的静态描述
#[derive(Debug, Clone, Copy)]
pub struct CarrierMeta {
    /// 与 DB `carriers.name`、接入码 `endpoint.carrier` 一致
    pub name: &'static str,
    /// 首次建库默认是否启用（明文承载默认关闭）
    pub enabled: bool,
    /// 默认监听地址
    pub listen: &'static str,
    /// 传输是否自带加密：`strict` 预设只放行加密承载
    pub secure: bool,
    /// HTTP 升级路径（ws / wss / httpupgrade）
    pub path: Option<&'static str>,
    /// 当前版本是否已实现（未实现的不注册监听）
    pub implemented: bool,
    /// 接入码端点尝试顺序（越小越先）
    pub rank: u8,
}

/// 全部已知承载（顺序即建库种子顺序）
pub const CARRIERS: [CarrierMeta; 6] = [
    CarrierMeta {
        name: "tcp",
        enabled: false,
        listen: "0.0.0.0:8025",
        secure: false,
        path: None,
        implemented: true,
        rank: 9,
    },
    CarrierMeta {
        name: "tls",
        enabled: true,
        listen: "0.0.0.0:8024",
        secure: true,
        path: None,
        implemented: true,
        rank: 2,
    },
    CarrierMeta {
        name: "wss",
        enabled: true,
        listen: "0.0.0.0:8026",
        secure: true,
        path: Some("/__frl/bridge"),
        implemented: true,
        rank: 1,
    },
    CarrierMeta {
        name: "httpupgrade",
        enabled: true,
        listen: "0.0.0.0:8028",
        secure: true,
        path: Some("/__frl/bridge"),
        implemented: true,
        rank: 3,
    },
    CarrierMeta {
        name: "quic",
        enabled: true,
        listen: "0.0.0.0:8027",
        secure: true,
        path: None,
        implemented: true,
        rank: 4,
    },
    CarrierMeta {
        name: "ws",
        enabled: false,
        listen: "0.0.0.0:8029",
        secure: false,
        path: Some("/__frl/bridge"),
        implemented: true,
        rank: 8,
    },
];

/// 按名称取元数据
pub fn get(name: &str) -> Option<&'static CarrierMeta> {
    CARRIERS.iter().find(|meta| meta.name == name)
}

/// 是否为已知承载
pub fn is_known(name: &str) -> bool {
    get(name).is_some()
}

/// 是否已实现（可注册监听）
pub fn implemented(name: &str) -> bool {
    get(name).is_some_and(|meta| meta.implemented)
}

/// 接入码端点顺序；未知承载排到最后
pub fn rank(name: &str) -> u8 {
    get(name).map_or(u8::MAX, |meta| meta.rank)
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
        // 加密且默认启用的承载排在前半段
        assert_eq!(rank("wss"), 1);
        assert_eq!(rank("unknown"), u8::MAX);
        assert!(
            CARRIERS
                .iter()
                .filter(|meta| meta.enabled)
                .all(|meta| meta.secure)
        );
    }
}
