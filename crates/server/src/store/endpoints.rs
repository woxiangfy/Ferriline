//! 接入点仓储（ADR-015）。
//!
//! 一个接入点 = 一个 `ip:port` + 该端口允许的接入方式。没有「传输族」列：方式自带族
//! （[`frl_proto::carrier::is_udp`]：quic 走 UDP，其余走 TCP），所以同一个端口号可以
//! 同时开 TCP 与 UDP —— 两者端口空间本来就独立。
//!
//! 握手路径在这里生成，且**只在这里**：它是接入点的属性，不对外开放配置。

use anyhow::Result;
use rand::RngExt;

use super::{EndpointRow, Store};

/// 生成一段看起来像正常业务接口的握手路径
///
/// 固定路径本身就是指纹（扫一遍 `/__frl/bridge` 就能认出这套系统），随机路径则让
/// 探测者只能拿到伪装响应。带 `/ws/` 前缀是为了在别人日志里也不显眼。
pub fn random_path() -> String {
    let mut bytes = [0u8; 6];
    rand::rng().fill(&mut bytes);
    let hex: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
    format!("/ws/{hex}")
}

impl Store {
    /// 全部接入点（按监听地址排序，保证启动日志与 UI 稳定）
    pub async fn bridge_endpoints(&self) -> Result<Vec<EndpointRow>> {
        let rows = sqlx::query_as::<_, EndpointRow>(
            "SELECT id, name, listen, path, methods, enabled FROM bridge_endpoints
             ORDER BY listen, id",
        )
        .fetch_all(&self.pool)
        .await?;
        Ok(rows)
    }

    /// 新增接入点；名称重复时返回 `false`
    ///
    /// `methods` 必须是已规范化的 JSON（调用方负责校验与排序），`path` 由
    /// [`random_path`] 生成——不接受外部传入，避免把固定路径写回库里。
    pub async fn add_endpoint(&self, name: &str, listen: &str, methods: &str) -> Result<bool> {
        let affected = sqlx::query(
            "INSERT OR IGNORE INTO bridge_endpoints (name, listen, path, methods, enabled)
             VALUES (?, ?, ?, ?, 1)",
        )
        .bind(name)
        .bind(listen)
        .bind(random_path())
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

    /// 换一个握手路径，返回新路径（不存在返回 `None`）
    ///
    /// 只给「路径已被扫到」的应急场景用：换完已发出的接入码全部失效，必须重新生成。
    pub async fn rotate_endpoint_path(&self, id: i64) -> Result<Option<String>> {
        let path = random_path();
        let affected = sqlx::query("UPDATE bridge_endpoints SET path = ? WHERE id = ?")
            .bind(&path)
            .bind(id)
            .execute(&self.pool)
            .await?
            .rows_affected();
        Ok((affected > 0).then_some(path))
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
            "INSERT OR IGNORE INTO bridge_endpoints (name, listen, path, methods, enabled)
             VALUES (?, ?, ?, ?, 1)",
        )
        .bind("default")
        .bind("0.0.0.0:8024")
        .bind(random_path())
        .bind(methods)
        .execute(&self.pool)
        .await?;
        Ok(())
    }
}
