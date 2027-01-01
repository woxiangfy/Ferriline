//! 接入点仓储（ADR-015 / ADR-016）。
//!
//! 一个接入点 = 一个 `ip:port` + 该端口允许的接入方式。没有「传输族」列：方式自带族
//! （[`frl_proto::carrier::is_udp`]：quic 走 UDP，其余走 TCP），所以同一个端口号可以
//! 同时开 TCP 与 UDP —— 两者端口空间本来就独立。
//!
//! 握手路径是**服务器级**设置（`settings.bridge_path`），不对外开放配置，也不随端点增删
//! 变化：固定路径就是指纹，随机路径由这里生成；所有接入点共用同一条，故障切换后客户端
//! 继续用接入码里的 `p`。

use anyhow::Result;
use rand::RngExt;

use super::settings::keys;
use super::{EndpointRow, Store};

/// 生成一段看起来像正常业务接口的握手路径
///
/// 固定路径本身就是指纹（扫一遍 `/__frl/bridge` 就能认出这套系统），随机路径则让
/// 探测者只能拿到伪装响应。带 `/ws/` 前缀是为了在别人日志里也不显眼。
pub fn random_path() -> String {
    let mut bytes = [0u8; 6];
    rand::rng().fill(&mut bytes);
    let hex = frl_proto::hex::encode(&bytes);
    format!("/ws/{hex}")
}

/// 校验监听地址格式（管理面与 CLI 共用）
///
/// 只做语法检查（`ip:port`）；端口能不能绑是运行时的事，由重载监听的结果报告。
pub fn validate_listen(raw: &str) -> Result<()> {
    if raw.parse::<std::net::SocketAddr>().is_err() {
        anyhow::bail!("监听地址非法: {raw}（形如 0.0.0.0:443 或 [::]:443，后者为 IPv4/IPv6 双栈）");
    }
    Ok(())
}

/// 校验并规范化接入方式列表（管理面与 CLI 共用同一套规则）
///
/// 未知或未实现的方式**直接报错**：早先管理面用 `carrier::normalize` 静默丢掉未知项，
/// 变成「保存成功但客户端连不上」，排查时还得先猜是不是拼错了。`allow_empty` 只给
/// 「停用的接入点」用——那样的端点绑上了也没人能连，留空等价于关掉。
pub fn validate_methods(methods: &[String], allow_empty: bool) -> Result<Vec<String>> {
    let mut list: Vec<String> = Vec::with_capacity(methods.len());
    for raw in methods {
        let name = raw.trim().to_ascii_lowercase();
        if name.is_empty() {
            continue;
        }
        if !frl_proto::carrier::is_known(&name) || !frl_proto::carrier::implemented(&name) {
            anyhow::bail!(
                "未知接入方式: {raw}（可选：{}）",
                frl_proto::carrier::CARRIERS
                    .iter()
                    .filter(|meta| meta.implemented)
                    .map(|meta| meta.name)
                    .collect::<Vec<_>>()
                    .join(",")
            );
        }
        if !list.contains(&name) {
            list.push(name);
        }
    }
    if list.is_empty() && !allow_empty {
        anyhow::bail!(
            "至少要勾一个接入方式（可选：{}）",
            frl_proto::carrier::CARRIERS
                .iter()
                .map(|meta| meta.name)
                .collect::<Vec<_>>()
                .join(" / ")
        );
    }
    list.sort_by_key(|name| frl_proto::carrier::rank(name));
    Ok(list)
}

impl Store {
    /// 全部接入点（按监听地址排序，保证启动日志与 UI 稳定）
    pub async fn bridge_endpoints(&self) -> Result<Vec<EndpointRow>> {
        let rows = sqlx::query_as::<_, EndpointRow>(
            "SELECT id, name, listen, methods, enabled FROM bridge_endpoints
             ORDER BY listen, id",
        )
        .fetch_all(&self.pool)
        .await?;
        Ok(rows)
    }

    /// 服务器级握手路径（所有接入点共用）
    ///
    /// 首次读取时生成并落库（不再由迁移写入），之后固定复用——**不能**每次调用现生成，
    /// 否则桥接监听与接入码会拿到两个不同路径，客户端永远连不上。
    pub async fn bridge_path(&self) -> Result<String> {
        if let Some(path) = self.setting(keys::BRIDGE_PATH).await? {
            let path = path.trim();
            if !path.is_empty() {
                return Ok(path.to_string());
            }
        }
        let path = random_path();
        self.set_setting(keys::BRIDGE_PATH, &path).await?;
        Ok(path)
    }

    /// 轮换服务器级握手路径，返回新路径
    ///
    /// 只给「路径已被扫到」的应急场景用：换完已发出的接入码全部失效，必须重新生成。
    /// 路径是配置的一部分，必须落快照，否则「换回去」没有退路。
    pub async fn rotate_bridge_path(&self, actor: &str) -> Result<String> {
        let path = random_path();
        self.set_settings_recorded(
            &[(keys::BRIDGE_PATH.to_string(), path.clone())],
            actor,
            "bridge path rotate",
        )
        .await?;
        Ok(path)
    }

    /// 新增接入点；名称重复时返回 `false`
    ///
    /// `methods` 必须是已规范化的 JSON（调用方负责校验与排序）。
    pub async fn add_endpoint(&self, name: &str, listen: &str, methods: &str) -> Result<bool> {
        let affected = sqlx::query(
            "INSERT OR IGNORE INTO bridge_endpoints (name, listen, methods, enabled)
             VALUES (?, ?, ?, 1)",
        )
        .bind(name)
        .bind(listen)
        .bind(methods)
        .execute(&self.pool)
        .await?
        .rows_affected();
        Ok(affected > 0)
    }

    /// 删除接入点；不存在返回 `false`
    pub async fn delete_endpoint(&self, id: i64) -> Result<bool> {
        let affected = sqlx::query("DELETE FROM bridge_endpoints WHERE id = ?")
            .bind(id)
            .execute(&self.pool)
            .await?
            .rows_affected();
        Ok(affected > 0)
    }

    /// 一次写入监听地址、允许的方式与启停（管理面整行保存走这里）
    pub async fn update_endpoint(
        &self,
        id: i64,
        listen: &str,
        methods: &str,
        enabled: bool,
    ) -> Result<bool> {
        let affected = sqlx::query(
            "UPDATE bridge_endpoints SET listen = ?, methods = ?, enabled = ? WHERE id = ?",
        )
        .bind(listen)
        .bind(methods)
        .bind(if enabled { 1 } else { 0 })
        .bind(id)
        .execute(&self.pool)
        .await?
        .rows_affected();
        Ok(affected > 0)
    }

    /// 改监听地址
    pub async fn set_endpoint_listen(&self, id: i64, listen: &str) -> Result<bool> {
        let affected = sqlx::query("UPDATE bridge_endpoints SET listen = ? WHERE id = ?")
            .bind(listen)
            .bind(id)
            .execute(&self.pool)
            .await?
            .rows_affected();
        Ok(affected > 0)
    }

    /// 改允许的接入方式
    pub async fn set_endpoint_methods(&self, id: i64, methods: &str) -> Result<bool> {
        let affected = sqlx::query("UPDATE bridge_endpoints SET methods = ? WHERE id = ?")
            .bind(methods)
            .bind(id)
            .execute(&self.pool)
            .await?
            .rows_affected();
        Ok(affected > 0)
    }

    /// 启停接入点
    pub async fn set_endpoint_enabled(&self, id: i64, enabled: bool) -> Result<bool> {
        let affected = sqlx::query("UPDATE bridge_endpoints SET enabled = ? WHERE id = ?")
            .bind(if enabled { 1 } else { 0 })
            .bind(id)
            .execute(&self.pool)
            .await?
            .rows_affected();
        Ok(affected > 0)
    }

    /// 补齐默认接入点（幂等）
    ///
    /// 只在表为空时播种：首启与存量库升级后，都回到「一个端口同时开 TCP 与 UDP」的形态，
    /// 端口沿用 `8024`（原 tls 的默认端口），避免升级后接入码里的端口失效。
    /// 已经有行就一个字都不动——管理员改过的监听地址不能被升级覆盖。
    pub(super) async fn seed_bridge_endpoints(&self) -> Result<()> {
        let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM bridge_endpoints")
            .fetch_one(&self.pool)
            .await?;
        if count > 0 {
            return Ok(());
        }
        let methods = serde_json::to_string(&frl_proto::carrier::default_methods())?;
        sqlx::query(
            "INSERT OR IGNORE INTO bridge_endpoints (name, listen, methods, enabled)
             VALUES (?, ?, ?, 1)",
        )
        .bind("default")
        .bind("0.0.0.0:8024")
        .bind(methods)
        .execute(&self.pool)
        .await?;
        Ok(())
    }
}
