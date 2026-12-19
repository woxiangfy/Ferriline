//! 定时规则仓储：隧道定时开关的规则 CRUD、到期查询与运行态推进（17 册）。
//!
//! 规则只表达「到这个时刻做这个动作」，执行只写 `tunnels.enabled`，之后走既有启停
//! 链路。校验只有这一份（REST 与 CLI 共用）：cron 归一化后必须能解析且能算出下一次。
//! 规则定义不进配置快照与 bundle（17 册拍板 D4），CRUD 不递增 `config_revision`；
//! cron 一律按进程本地时区解释（拍板 D2）。

use super::*;
use chrono::Local;
use croner::Cron;
use croner::parser::{CronParser, Year};

/// 单条隧道的规则数上限（常量不是设置项：规则是运维配置，上限只用来拦脚本误刷）
pub const MAX_SCHEDULES_PER_TUNNEL: i64 = 16;

/// 备注长度上限（字符数）
const MAX_NOTE_CHARS: usize = 200;

/// cron 表达式长度上限（归一化后的字节数）
const MAX_CRON_BYTES: usize = 128;

/// 到点动作：`on` 启用 / `off` 禁用 / `toggle` 原子翻转
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScheduleAction {
    On,
    Off,
    Toggle,
}

/// 一次到期执行的结果
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FireOutcome {
    /// 动作已应用；`enabled` 是执行后隧道状态
    Applied { enabled: bool },
    /// 规则被并发改 / 删（含隧道删除级联），整体回滚，交给下一轮
    Skipped,
    /// 规则本身无法执行（动作非法 / 隧道行缺失）：已标 `last_result = 'error'` 并把
    /// `next_run_at` 滚动到未来，**不再重试本次到期**——否则会每 30s 无限重试。
    /// 两条路径都属防御（CHECK 约束挡住非法动作、外键级联删掉孤儿规则），触发即意味着
    /// 库被外部改坏或表定义被绕过，error 标记让 UI / 查询能直接看到。
    Errored,
}

impl ScheduleAction {
    /// 从存储 / API 的字符串形式解析（非法值映射 422）
    pub fn parse(value: &str) -> Result<Self> {
        match value {
            "on" => Ok(Self::On),
            "off" => Ok(Self::Off),
            "toggle" => Ok(Self::Toggle),
            other => Err(invalid(&format!(
                "action 必须是 on / off / toggle，收到 {other:?}"
            ))),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::On => "on",
            Self::Off => "off",
            Self::Toggle => "toggle",
        }
    }
}

/// 规则行（定义 + 运行态；字段与 `tunnel_schedules` 对齐）
#[derive(Debug, Clone, sqlx::FromRow, serde::Serialize)]
pub struct ScheduleRow {
    pub id: i64,
    pub tunnel_id: i64,
    pub action: String,
    pub cron: String,
    pub enabled: i64,
    pub note: String,
    /// 下次应执行时刻（UTC 毫秒）；NULL = 不排期（停用 / 尚未计算）
    pub next_run_at: Option<i64>,
    pub last_run_at: Option<i64>,
    /// ok / error；NULL = 从未执行
    pub last_result: Option<String>,
    pub last_error: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
}

/// 新建规则
pub struct ScheduleSpec<'a> {
    pub tunnel_id: i64,
    /// `on` / `off` / `toggle`（写入前经 [`ScheduleAction::parse`] 校验）
    pub action: &'a str,
    pub cron: &'a str,
    pub enabled: bool,
    pub note: &'a str,
}

/// 部分更新：只改传入的字段，`None` 表示不变（不能改归属隧道）
#[derive(Debug, Default, Clone, Copy)]
pub struct SchedulePatch<'a> {
    pub action: Option<&'a str>,
    pub cron: Option<&'a str>,
    pub enabled: Option<bool>,
    pub note: Option<&'a str>,
}

/// 参数非法（管理面映射为 422；与 tunnels.rs 同一错误类型，共用映射）
fn invalid(message: &str) -> anyhow::Error {
    anyhow::Error::new(TunnelInvalid(message.to_string()))
}

/// 规则冲突（管理面映射为 409）
fn conflict(message: String) -> anyhow::Error {
    anyhow::Error::new(TunnelConflict(message))
}

/// 归一化并校验 cron 表达式，返回归一化文本与「下一次触发时刻」（UTC 毫秒）
///
/// 归一化：去首尾空白、连续空白压成一个空格。校验三关：
/// ① 长度 1..=128；② croner 解析成功（5 段分钟 / 6 段秒都接受，年字段不允许）；
/// ③ 能算出下一次——`0 0 30 2 *` 这类永不触发的表达式在这里就被拒绝，
/// 不让「看起来配好了、永远不执行」的规则进库。
fn validate_cron(raw: &str) -> Result<(String, i64)> {
    let cron = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    if cron.is_empty() || cron.len() > MAX_CRON_BYTES {
        return Err(invalid(&format!(
            "cron 表达式长度必须在 1..={MAX_CRON_BYTES}"
        )));
    }
    let parsed: Cron = CronParser::builder()
        .year(Year::Disallowed)
        .build()
        .parse(&cron)
        .map_err(|err| invalid(&format!("cron 表达式无效: {err}")))?;
    let next = parsed
        .find_next_occurrence(&Local::now(), false)
        .map_err(|err| invalid(&format!("cron 表达式永远不会触发: {err}")))?;
    Ok((cron, next.timestamp_millis()))
}

/// 从当前时刻计算下一次触发（UTC 毫秒）
///
/// 库里存的表达式都过了写入校验，理论上不会失败；万一失败（如运行期库文件被外部
/// 改坏）按「60 秒后重试」兜底，让调度循环能自愈而不是卡死。
fn next_occurrence_ms(cron: &str) -> i64 {
    CronParser::builder()
        .year(Year::Disallowed)
        .build()
        .parse(cron)
        .ok()
        .and_then(|parsed| parsed.find_next_occurrence(&Local::now(), false).ok())
        .map(|next| next.timestamp_millis())
        .unwrap_or_else(|| now_ms() + 60_000)
}

/// cron 的未来 `count` 次触发时刻（UTC 毫秒升序；管理面「接下来 3 次」预览）
///
/// 解析失败（库里不该出现的坏表达式）返回空数组——预览是展示用途，不报错。
pub fn schedule_next_runs(cron: &str, count: usize) -> Vec<i64> {
    let Ok(parsed) = CronParser::builder()
        .year(Year::Disallowed)
        .build()
        .parse(cron)
    else {
        return Vec::new();
    };
    let mut out = Vec::with_capacity(count);
    let mut cursor = Local::now();
    for _ in 0..count {
        match parsed.find_next_occurrence(&cursor, false) {
            Ok(next) => {
                out.push(next.timestamp_millis());
                cursor = next;
            }
            Err(_) => break,
        }
    }
    out
}

/// 归一化并校验备注
fn validate_note(raw: &str) -> Result<String> {
    let note = raw.trim();
    if note.chars().count() > MAX_NOTE_CHARS {
        return Err(invalid(&format!("note 最长 {MAX_NOTE_CHARS} 字符")));
    }
    Ok(note.to_string())
}

impl ScheduleRow {
    pub fn is_enabled(&self) -> bool {
        self.enabled == 1
    }
}

impl Store {
    /// 全部规则（按隧道分组展示用；运行态一并带出）
    pub async fn schedules(&self) -> Result<Vec<ScheduleRow>> {
        let rows = sqlx::query_as::<_, ScheduleRow>(
            "SELECT * FROM tunnel_schedules ORDER BY tunnel_id, next_run_at, id",
        )
        .fetch_all(&self.pool)
        .await?;
        Ok(rows)
    }

    /// 某条隧道的全部规则
    pub async fn schedules_for_tunnel(&self, tunnel_id: i64) -> Result<Vec<ScheduleRow>> {
        let rows = sqlx::query_as::<_, ScheduleRow>(
            "SELECT * FROM tunnel_schedules WHERE tunnel_id = ? ORDER BY next_run_at, id",
        )
        .bind(tunnel_id)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows)
    }

    /// 单条规则
    pub async fn schedule_by_id(&self, id: i64) -> Result<Option<ScheduleRow>> {
        let row = sqlx::query_as::<_, ScheduleRow>("SELECT * FROM tunnel_schedules WHERE id = ?")
            .bind(id)
            .fetch_optional(&self.pool)
            .await?;
        Ok(row)
    }

    /// 新建规则（校验全在这里做，REST 与 CLI 共用）
    ///
    /// 重复 `(tunnel_id, cron, action)` 映射 409；超上限 / 参数非法映射 422。
    pub async fn add_schedule(&self, spec: ScheduleSpec<'_>, actor: &str) -> Result<ScheduleRow> {
        let action = ScheduleAction::parse(spec.action)?;
        let (cron, next_ms) = validate_cron(spec.cron)?;
        let note = validate_note(spec.note)?;

        let exists: Option<i64> = sqlx::query_scalar("SELECT 1 FROM tunnels WHERE id = ?")
            .bind(spec.tunnel_id)
            .fetch_optional(&self.pool)
            .await?;
        if exists.is_none() {
            return Err(invalid("隧道不存在"));
        }
        let count: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM tunnel_schedules WHERE tunnel_id = ?")
                .bind(spec.tunnel_id)
                .fetch_one(&self.pool)
                .await?;
        if count >= MAX_SCHEDULES_PER_TUNNEL {
            return Err(invalid(&format!(
                "单条隧道最多 {MAX_SCHEDULES_PER_TUNNEL} 条定时规则"
            )));
        }
        let dup: Option<i64> = sqlx::query_scalar(
            "SELECT 1 FROM tunnel_schedules WHERE tunnel_id = ? AND cron = ? AND action = ?",
        )
        .bind(spec.tunnel_id)
        .bind(&cron)
        .bind(action.as_str())
        .fetch_optional(&self.pool)
        .await?;
        if dup.is_some() {
            return Err(conflict(format!(
                "规则已存在（cron={cron:?} action={}）",
                action.as_str()
            )));
        }

        let now = now_ms();
        let id = sqlx::query(
            "INSERT INTO tunnel_schedules
               (tunnel_id, action, cron, enabled, note, next_run_at, created_at, updated_at)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(spec.tunnel_id)
        .bind(action.as_str())
        .bind(&cron)
        .bind(spec.enabled)
        .bind(&note)
        .bind(spec.enabled.then_some(next_ms))
        .bind(now)
        .bind(now)
        .execute(&self.pool)
        .await?
        .last_insert_rowid();

        self.insert_audit(&AuditEntry {
            at: now,
            actor: actor.to_string(),
            action: "schedule.create".to_string(),
            target: Some(format!("schedule:{id}")),
            detail: Some(format!(
                "tunnel={} cron={cron:?} action={} enabled={}",
                spec.tunnel_id,
                action.as_str(),
                spec.enabled as i64
            )),
            ip: None,
        })
        .await?;

        self.schedule_by_id(id)
            .await?
            .ok_or_else(|| anyhow::anyhow!("规则写入后读取失败: schedule:{id}"))
    }

    /// 部分更新规则（不能改归属隧道）
    ///
    /// `cron` 变化或规则从停用变启用时从当前时刻重算 `next_run_at`；停用时清空。
    pub async fn patch_schedule(
        &self,
        id: i64,
        patch: SchedulePatch<'_>,
        actor: &str,
    ) -> Result<Option<ScheduleRow>> {
        let Some(current) = self.schedule_by_id(id).await? else {
            return Ok(None);
        };

        let action = match patch.action {
            Some(value) => ScheduleAction::parse(value)?,
            None => ScheduleAction::parse(&current.action)?,
        };
        let (cron, next_ms) = match patch.cron {
            Some(value) => validate_cron(value)?,
            None => (current.cron.clone(), 0),
        };
        let enabled = patch.enabled.unwrap_or(current.is_enabled());
        let note = match patch.note {
            Some(value) => validate_note(value)?,
            None => current.note.clone(),
        };

        // 唯一键查重只在 (cron, action) 变化时才有新组合；排除自身
        if patch.cron.is_some() || patch.action.is_some() {
            let dup: Option<i64> = sqlx::query_scalar(
                "SELECT 1 FROM tunnel_schedules
                  WHERE tunnel_id = ? AND cron = ? AND action = ? AND id <> ?",
            )
            .bind(current.tunnel_id)
            .bind(&cron)
            .bind(action.as_str())
            .bind(id)
            .fetch_optional(&self.pool)
            .await?;
            if dup.is_some() {
                return Err(conflict(format!(
                    "规则已存在（cron={cron:?} action={}）",
                    action.as_str()
                )));
            }
        }

        // next_run_at：停用即清空；启用时 cron 变了 / 之前没排期 → 从当前时刻重算，
        // 否则保持原值（改 note / action 不应推迟计划）
        let next_run_at = if enabled {
            if patch.cron.is_some() || !current.is_enabled() || current.next_run_at.is_none() {
                Some(if next_ms > 0 {
                    next_ms
                } else {
                    next_occurrence_ms(&cron)
                })
            } else {
                current.next_run_at
            }
        } else {
            None
        };

        let now = now_ms();
        sqlx::query(
            "UPDATE tunnel_schedules
                SET action = ?, cron = ?, enabled = ?, note = ?, next_run_at = ?, updated_at = ?
              WHERE id = ?",
        )
        .bind(action.as_str())
        .bind(&cron)
        .bind(enabled)
        .bind(&note)
        .bind(next_run_at)
        .bind(now)
        .bind(id)
        .execute(&self.pool)
        .await?;

        self.insert_audit(&AuditEntry {
            at: now,
            actor: actor.to_string(),
            action: "schedule.update".to_string(),
            target: Some(format!("schedule:{id}")),
            detail: Some(format!(
                "tunnel={} cron={cron:?} action={} enabled={}",
                current.tunnel_id,
                action.as_str(),
                enabled as i64
            )),
            ip: None,
        })
        .await?;

        self.schedule_by_id(id).await
    }

    /// 删除规则（不影响隧道当前状态）；返回是否存在过
    pub async fn delete_schedule(&self, id: i64, actor: &str) -> Result<bool> {
        let affected = sqlx::query("DELETE FROM tunnel_schedules WHERE id = ?")
            .bind(id)
            .execute(&self.pool)
            .await?
            .rows_affected();
        if affected == 0 {
            return Ok(false);
        }
        self.insert_audit(&AuditEntry {
            at: now_ms(),
            actor: actor.to_string(),
            action: "schedule.delete".to_string(),
            target: Some(format!("schedule:{id}")),
            detail: None,
            ip: None,
        })
        .await?;
        Ok(true)
    }

    /// 最早的一条到期规则（`enabled = 1` 且 `next_run_at <= now`）
    pub async fn next_due_schedule(&self, now: i64) -> Result<Option<ScheduleRow>> {
        let row = sqlx::query_as::<_, ScheduleRow>(
            "SELECT * FROM tunnel_schedules
              WHERE enabled = 1 AND next_run_at IS NOT NULL AND next_run_at <= ?
              ORDER BY next_run_at, id LIMIT 1",
        )
        .bind(now)
        .fetch_optional(&self.pool)
        .await?;
        Ok(row)
    }

    /// 距下一次到期还有多少毫秒（`None` = 没有任何已排期规则）
    pub async fn ms_until_next(&self, now: i64) -> Result<Option<i64>> {
        let next: Option<i64> = sqlx::query_scalar(
            "SELECT MIN(next_run_at) FROM tunnel_schedules
              WHERE enabled = 1 AND next_run_at > ?",
        )
        .bind(now)
        .fetch_one(&self.pool)
        .await?;
        Ok(next.map(|at| at - now))
    }

    /// 「错过不补」（17 册拍板 D3）：把所有已到期的启用规则重算到未来，**不执行动作**
    ///
    /// 启动与恢复全局暂停时调用。带 `WHERE next_run_at <= ?` 守卫，与调度器的 CAS
    /// 推进并发时不会把已经执行的规则再推一次。
    pub async fn skip_overdue(&self, now: i64) -> Result<u64> {
        let rows: Vec<(i64, String)> = sqlx::query_as(
            "SELECT id, cron FROM tunnel_schedules
              WHERE enabled = 1 AND next_run_at IS NOT NULL AND next_run_at <= ?
              ORDER BY next_run_at, id",
        )
        .bind(now)
        .fetch_all(&self.pool)
        .await?;
        let mut skipped = 0u64;
        for (id, cron) in rows {
            let next = next_occurrence_ms(&cron);
            skipped += sqlx::query(
                "UPDATE tunnel_schedules SET next_run_at = ?, updated_at = ?
                  WHERE id = ? AND next_run_at <= ?",
            )
            .bind(next)
            .bind(now)
            .bind(id)
            .bind(now)
            .execute(&self.pool)
            .await?
            .rows_affected();
        }
        Ok(skipped)
    }

    /// CAS 推进规则运行态（执行前调用）：`expected_next` 不命中说明规则被并发改过
    ///
    /// 一次到期只允许一个执行方推进（误起两个进程时只有一个能成功）。
    ///
    /// 生产路径走 [`Store::fire_schedule`]（同一事务内推进）；这里保留单步接口供测试
    /// 直接构造并发/过期场景。
    #[cfg(test)]
    pub async fn advance_schedule(
        &self,
        id: i64,
        expected_next: i64,
        next: i64,
        result: &str,
        error: Option<&str>,
    ) -> Result<bool> {
        let now = now_ms();
        let affected = sqlx::query(
            "UPDATE tunnel_schedules
                SET next_run_at = ?, last_run_at = ?, last_result = ?, last_error = ?, updated_at = ?
              WHERE id = ? AND next_run_at = ?",
        )
        .bind(next)
        .bind(now)
        .bind(result)
        .bind(error)
        .bind(now)
        .bind(id)
        .bind(expected_next)
        .execute(&self.pool)
        .await?
        .rows_affected();
        Ok(affected > 0)
    }

    /// 一次到期执行的完整步骤（17 册 §5.3）：**先 CAS 推进规则运行态，再改隧道**，
    /// 同一事务提交
    ///
    /// 反过来会出现「隧道被改了、规则却因并发没推进」，下一次重复执行。执行只依赖
    /// `tunnel_id`，不依赖隧道当前端口 / 名称；改名、改端口期间不会误伤。
    /// `next_run_at` 由事务内从规则自己的 cron 重算——cron 归一化入库时已过校验，
    /// 这里算不出来（理论不可达）则按 60s 后重试兜底，不会卡死调度循环。
    /// 动作非法 / 隧道行缺失（防御路径，见 [`FireOutcome::Errored`]）不回滚不重试：
    /// 标 `last_result = 'error'` 并滚动 `next_run_at`，本次到期就此了结。
    pub async fn fire_schedule(&self, rule_id: i64) -> Result<FireOutcome> {
        // 必须 `BEGIN IMMEDIATE` 先拿写锁：deferred 事务先 SELECT 再 UPDATE，
        // 若期间有其它写者提交（连接日志批量落盘、配置快照等），升级写锁会立即
        // 返回 SQLITE_BUSY_SNAPSHOT（busy_timeout 不生效），这一轮到期被推迟
        // 30s 重试——定时开关迟到半分钟。先拿写锁后等锁走 busy_timeout，不会撞上。
        let mut tx = self
            .pool
            .begin_with(sqlx::AssertSqlSafe("BEGIN IMMEDIATE"))
            .await?;
        let now = now_ms();
        let Some((tunnel_id, action_text, cron, expected)) =
            sqlx::query_as::<_, (i64, String, String, i64)>(
                "SELECT tunnel_id, action, cron, next_run_at FROM tunnel_schedules
              WHERE id = ? AND enabled = 1 AND next_run_at IS NOT NULL AND next_run_at <= ?",
            )
            .bind(rule_id)
            .bind(now)
            .fetch_optional(&mut *tx)
            .await?
        else {
            tx.rollback().await?;
            return Ok(FireOutcome::Skipped);
        };

        // CAS：精确匹配本次到期时刻。误起的第二个进程 / 并发 patch 改过运行态后，
        // 这条 UPDATE 必然改不到，本事务整体回滚
        let next = next_occurrence_ms(&cron);
        let advanced = sqlx::query(
            "UPDATE tunnel_schedules
                SET next_run_at = ?, last_run_at = ?, last_result = 'ok', last_error = NULL, updated_at = ?
              WHERE id = ? AND next_run_at = ?",
        )
        .bind(next)
        .bind(now)
        .bind(now)
        .bind(rule_id)
        .bind(expected)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        if advanced == 0 {
            tx.rollback().await?;
            return Ok(FireOutcome::Skipped);
        }

        // 动作解析放在 CAS 推进之后（事务内）：失败说明库被外部改坏（CHECK 约束挡住
        // 正常写入路径）。不能返回 Err——回滚会让规则保持到期，调度循环每 30s 无限
        // 重试；这里标 error 并把 next_run_at 滚动到未来，本次到期就此了结（与 cron
        // 损坏的 60s 兜底同一「不重试」哲学）
        let action = match ScheduleAction::parse(&action_text) {
            Ok(action) => action,
            Err(parse_err) => {
                sqlx::query(
                    "UPDATE tunnel_schedules
                        SET next_run_at = ?, last_result = 'error', last_error = ?, updated_at = ?
                      WHERE id = ? AND next_run_at = ?",
                )
                .bind(next)
                .bind(parse_err.to_string())
                .bind(now)
                .bind(rule_id)
                .bind(expected)
                .execute(&mut *tx)
                .await?;
                tx.commit().await?;
                return Ok(FireOutcome::Errored);
            }
        };
        let sql = match action {
            ScheduleAction::On => "UPDATE tunnels SET enabled = 1 WHERE id = ?",
            ScheduleAction::Off => "UPDATE tunnels SET enabled = 0 WHERE id = ?",
            // 原子翻转：同一行内计算，提交顺序即最终顺序
            ScheduleAction::Toggle => "UPDATE tunnels SET enabled = 1 - enabled WHERE id = ?",
        };
        let applied = sqlx::query(sql)
            .bind(tunnel_id)
            .execute(&mut *tx)
            .await?
            .rows_affected();
        if applied == 0 {
            // 隧道行缺失（外键级联本应删掉规则，触发即意味着级联被绕过）。同上：不回滚、
            // 不重试——标 error 并滚动 next_run_at，让 UI 能看到而不是每 30s 静默空转
            sqlx::query(
                "UPDATE tunnel_schedules
                    SET next_run_at = ?, last_result = 'error', last_error = '隧道不存在', updated_at = ?
                  WHERE id = ? AND next_run_at = ?",
            )
            .bind(next)
            .bind(now)
            .bind(rule_id)
            .bind(expected)
            .execute(&mut *tx)
            .await?;
            tx.commit().await?;
            return Ok(FireOutcome::Errored);
        }
        let enabled: i64 = sqlx::query_scalar("SELECT enabled FROM tunnels WHERE id = ?")
            .bind(tunnel_id)
            .fetch_one(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(FireOutcome::Applied {
            enabled: enabled == 1,
        })
    }

    /// 原子应用到点动作（`on` / `off` 幂等，`toggle` 用单条 SQL 翻转）
    ///
    /// 不能「先读再写」：管理面 PATCH 与调度器可能同时改同一条隧道，读后写会把
    /// 人工操作覆盖掉。返回执行后的 `enabled`；隧道不存在返回 `None`。
    pub async fn set_tunnel_enabled_by_id(
        &self,
        tunnel_id: i64,
        action: ScheduleAction,
    ) -> Result<Option<bool>> {
        let sql = match action {
            ScheduleAction::On => "UPDATE tunnels SET enabled = 1 WHERE id = ?",
            ScheduleAction::Off => "UPDATE tunnels SET enabled = 0 WHERE id = ?",
            // 原子翻转：同一行内计算，提交顺序即最终顺序
            ScheduleAction::Toggle => "UPDATE tunnels SET enabled = 1 - enabled WHERE id = ?",
        };
        let affected = sqlx::query(sql)
            .bind(tunnel_id)
            .execute(&self.pool)
            .await?
            .rows_affected();
        if affected == 0 {
            return Ok(None);
        }
        let enabled: i64 = sqlx::query_scalar("SELECT enabled FROM tunnels WHERE id = ?")
            .bind(tunnel_id)
            .fetch_one(&self.pool)
            .await?;
        Ok(Some(enabled == 1))
    }
}
