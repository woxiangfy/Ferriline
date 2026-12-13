# tests/

集成 / e2e / 压测脚本与产物的统一落点（约定见根 `AGENTS.md` 4.3）。

## 放什么

| 内容 | 位置 | 说明 |
| --- | --- | --- |
| e2e 脚本 | `tests/e2e/` | `tcp-e2e.sh`（单方式 + 单隧道 + 字节校验 + 鉴权边界）、`access-point-e2e.sh`（单端口多方式 + 同端口 UDP quic + 多会话 + 热重建）、`geo-e2e.sh`（国家黑白名单）、`config-e2e.sh`（快照与回滚）、`admin-path-e2e.sh` / `admin-tls-e2e.sh`（管理面入口与 TLS）、`local-e2e.sh`（本机归属隧道）、`guard-e2e.sh`（限速 / fail2ban / 客户端策略）、`recovery-e2e.sh`（备份恢复 + 配置导入导出），用法见该目录 README |
| 管理面 UI 冒烟 | `tests/ui/` | Playwright 用例（登录 → 建客户端 → 建隧道 → 删除）；自己拉起 `target/debug/frl`，`npm ci` 后 `npx playwright test` |
| 压测脚本 | `tests/bench/` | 调用 `frl bench` / `frl udp-bench` 的封装（待补） |
| 运行产物 | `tests/**/out/`、`tests/**/.tmp/` | 临时库、日志、下载文件；**不入库**（已 gitignore） |

## 不放什么

- Rust 单元测试：留在各 crate 内 `#[cfg(test)]`（需要访问私有项），用临时目录建库、结束时删除。
- 长期数据：`frl.db`、证书、截图一律不进仓库。

## 写脚本的硬要求

1. **端口**：管理面 `18xxx`，接入点 `18xxx`，隧道 `100xx`，内网目标 `19xxx`；不得占用 8080 / 8024。
2. **自清理**：结束时停掉 `frl` / `frl-client`，删除本次创建的临时目录与数据库。
3. **可判定**：每步都要有明确断言（退出码、字节校验、HTTP 状态码），不要只打印日志。
4. **留证据**：关键数字（吞吐、连接数、重连次数）写回 `docs/changes/YYYY-MM-DD.md`。

验收步骤与期望结果见 `docs/milestone-acceptance.md`。
