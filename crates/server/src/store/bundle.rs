//! 配置导出/导入（DB 备份与迁移）。

use super::*;

impl Store {
    pub async fn export_config(&self) -> Result<ConfigBundle> {
        let settings = sqlx::query_as::<_, (String, String)>("SELECT key, value FROM settings")
            .fetch_all(&self.pool)
            .await?
            .into_iter()
            .map(|(key, value)| SettingEntry { key, value })
            .collect();
        let carriers = sqlx::query_as::<_, CarrierRow>(
            "SELECT name, enabled, listen, secure, path FROM carriers ORDER BY name",
        )
        .fetch_all(&self.pool)
        .await?
        .into_iter()
        .map(|row| CarrierExport {
            name: row.name,
            enabled: row.enabled,
            listen: row.listen,
            secure: row.secure,
            path: row.path,
        })
        .collect();
        let clients = sqlx::query_as::<_, ClientRow>(
            "SELECT id, name, token_hash, token_prev_hash, token_prev_at, enroll_expires_at,
                    enrolled_at, token_expires_at, policy_json, enabled, remark, client_version,
                    client_hostname, last_carrier, online, last_seen_at, created_at
             FROM clients ORDER BY id",
        )
        .fetch_all(&self.pool)
        .await?
        .into_iter()
        .map(|row| ClientExport {
            name: row.name,
            token_hash: row.token_hash,
            token_prev_hash: row.token_prev_hash,
            token_prev_at: row.token_prev_at,
            enroll_expires_at: row.enroll_expires_at,
            enrolled_at: row.enrolled_at,
            token_expires_at: row.token_expires_at,
            policy_json: row.policy_json,
            enabled: row.enabled,
            remark: row.remark,
            created_at: row.created_at,
        })
        .collect();
        let tunnels = sqlx::query_as::<_, (String, String, String, i64, String, i64, i64)>(
            "SELECT c.name, t.name, t.kind, t.public_port, t.target_host, t.target_port, t.enabled
             FROM tunnels t JOIN clients c ON c.id = t.client_id ORDER BY t.id",
        )
        .fetch_all(&self.pool)
        .await?
        .into_iter()
        .map(
            |(client, name, kind, public_port, target_host, target_port, enabled)| TunnelExport {
                client,
                name,
                kind,
                public_port,
                target_host,
                target_port,
                enabled,
            },
        )
        .collect();

        Ok(ConfigBundle {
            version: 1,
            exported_at: now_ms(),
            settings,
            carriers,
            clients,
            tunnels,
        })
    }

    /// 导入配置快照（按名字/主机+端口 upsert；冲突项跳过并计入 `skipped`）
    pub async fn import_config(&self, bundle: &ConfigBundle) -> Result<ImportReport> {
        let mut report = ImportReport::default();

        for entry in &bundle.settings {
            self.set_setting(&entry.key, &entry.value).await?;
            report.settings += 1;
        }

        for carrier in &bundle.carriers {
            let affected = sqlx::query(
                "INSERT INTO carriers (name, enabled, listen, secure, path)
                 VALUES (?, ?, ?, ?, ?)
                 ON CONFLICT(name) DO UPDATE SET
                     enabled = excluded.enabled, listen = excluded.listen, secure = excluded.secure,
                     path = excluded.path",
            )
            .bind(&carrier.name)
            .bind(carrier.enabled)
            .bind(&carrier.listen)
            .bind(carrier.secure)
            .bind(&carrier.path)
            .execute(&self.pool)
            .await
            .map(|done| done.rows_affected())
            .unwrap_or(0);
            if affected > 0 {
                report.carriers += 1;
            } else {
                report.skipped.push(format!("carrier:{}", carrier.name));
            }
        }

        for client in &bundle.clients {
            let result = sqlx::query(
                "INSERT INTO clients
                    (name, token_hash, token_prev_hash, token_prev_at, enroll_expires_at,
                     enrolled_at, token_expires_at, policy_json, enabled, remark, created_at)
                 VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
                 ON CONFLICT(name) DO UPDATE SET
                     token_hash = excluded.token_hash, token_prev_hash = excluded.token_prev_hash,
                     token_prev_at = excluded.token_prev_at,
                     enroll_expires_at = excluded.enroll_expires_at,
                     enrolled_at = excluded.enrolled_at,
                     token_expires_at = excluded.token_expires_at,
                     policy_json = excluded.policy_json, enabled = excluded.enabled,
                     remark = excluded.remark",
            )
            .bind(&client.name)
            .bind(&client.token_hash)
            .bind(&client.token_prev_hash)
            .bind(client.token_prev_at)
            .bind(client.enroll_expires_at)
            .bind(client.enrolled_at)
            .bind(client.token_expires_at)
            .bind(&client.policy_json)
            .bind(client.enabled)
            .bind(&client.remark)
            .bind(client.created_at)
            .execute(&self.pool)
            .await;
            match result {
                Ok(_) => report.clients += 1,
                Err(err) => {
                    report
                        .skipped
                        .push(format!("client:{} ({err})", client.name));
                }
            }
        }

        for tunnel in &bundle.tunnels {
            let Some(client) = self.client_by_name(&tunnel.client).await? else {
                report.skipped.push(format!(
                    "tunnel:{}@{} (客户端不存在)",
                    tunnel.name, tunnel.client
                ));
                continue;
            };
            let result = sqlx::query(
                "INSERT INTO tunnels
                    (client_id, name, kind, public_port, target_host, target_port, enabled, state, created_at)
                 VALUES (?, ?, ?, ?, ?, ?, ?, 'pending', ?)
                 ON CONFLICT(client_id, name) DO UPDATE SET
                     kind = excluded.kind, public_port = excluded.public_port,
                     target_host = excluded.target_host, target_port = excluded.target_port,
                     enabled = excluded.enabled",
            )
            .bind(client.id)
            .bind(&tunnel.name)
            .bind(&tunnel.kind)
            .bind(tunnel.public_port)
            .bind(&tunnel.target_host)
            .bind(tunnel.target_port)
            .bind(tunnel.enabled)
            .bind(now_ms())
            .execute(&self.pool)
            .await;
            match result {
                Ok(_) => report.tunnels += 1,
                Err(err) => report
                    .skipped
                    .push(format!("tunnel:{}@{} ({err})", tunnel.name, tunnel.client)),
            }
        }

        // 配置整体变化：递增版本号，在线客户端下次对齐时拿到新快照
        self.bump_config_revision().await?;
        Ok(report)
    }
}
