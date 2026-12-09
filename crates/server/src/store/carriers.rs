//! 承载（carrier）仓储。

use super::*;

impl Store {
    pub async fn carriers(&self) -> Result<Vec<CarrierRow>> {
        let rows = sqlx::query_as::<_, CarrierRow>(
            "SELECT name, enabled, listen, secure, path FROM carriers ORDER BY name",
        )
        .fetch_all(&self.pool)
        .await?;
        Ok(rows)
    }

    /// 启用/禁用承载，并可修改监听地址（CLI 用；路径保持不变）
    pub async fn set_carrier(
        &self,
        name: &str,
        enabled: bool,
        listen: Option<&str>,
    ) -> Result<bool> {
        self.set_carrier_full(name, enabled, listen, None).await
    }

    /// 更新承载的全部可改字段（管理面用；`None` 表示保持不变）
    pub async fn set_carrier_full(
        &self,
        name: &str,
        enabled: bool,
        listen: Option<&str>,
        path: Option<&str>,
    ) -> Result<bool> {
        let affected = sqlx::query("UPDATE carriers SET enabled = ? WHERE name = ?")
            .bind(if enabled { 1 } else { 0 })
            .bind(name)
            .execute(&self.pool)
            .await?
            .rows_affected();
        if affected == 0 {
            return Ok(false);
        }
        if let Some(listen) = listen {
            sqlx::query("UPDATE carriers SET listen = ? WHERE name = ?")
                .bind(listen)
                .bind(name)
                .execute(&self.pool)
                .await?;
        }
        if let Some(path) = path {
            sqlx::query("UPDATE carriers SET path = ? WHERE name = ?")
                .bind(path)
                .bind(name)
                .execute(&self.pool)
                .await?;
        }
        Ok(true)
    }
}
