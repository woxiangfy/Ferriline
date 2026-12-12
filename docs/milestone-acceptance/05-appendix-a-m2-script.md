# 里程碑验收手册 · 附录 A：M2 端到端脚本

> 本文件是 [里程碑验收手册](../milestone-acceptance.md) 的分册；正文按章节拆出，并随 CLI / REST 变更同步更新。

## 附录 A：M2 端到端脚本

脚本来源：`%TEMP%\frl-m2-e2e.ps1`（按需重建，逻辑如下）。

1. 建临时目录与 `frl.toml`，启用 `tls` 承载（127.0.0.1:18024）。
2. `POST /api/clients` 两次，从响应 `invite` 字段取两条 `frl1://...` 接入码（CLI 已无 `client add`）。
3. `POST /api/tunnels` 三条：客户端 -a → 19001/19002，客户端 -b → 19003，端口 10001/10002/10003（CLI 已无 `tunnel add`）。
4. 启动 3 个 `frl echo`、1 个 `frl server`、2 个 `frl-client`。
5. 轮询 `/api/overview` 直到 `sessions_online=2 且 tunnels_running=3`。
6. 对 10001/10002/10003 各做一次「写 4 字节读回 4 字节」校验。
7. `/api/clients`、`/api/tunnels`、`/api/tunnels/1/stats` 断言字段完整。
8. `POST /api/tunnels` 复用 10001 断言 409；不带端口新建断言 201 且端口落在区间内，随后删除。
9. PATCH 隧道 1 目标到未监听端口 → 1.5s 后新连接必须失败；再 PATCH 回 19002 → 连接恢复且隧道 2 不受影响。
   用服务端/客户端日志同 revision 时间差计算生效耗时，断言 < 500ms。
10. 杀 客户端 -a → 10001 失败；重启 → 恢复。
11. 杀服务端 → 10001 失败；重启 → 隧道恢复。
12. `/api/logs/connections` 至少 1 条。
13. PATCH 客户端 1 `{"enabled":false}` → 10s 内 `sessions_online=1`。
14. 清理进程与临时目录。

失败排查顺序：先看 `server.out` 是否有「隧道已监听公网端口」，
再看 `客户端 -*.out` 是否有「配置快照已应用」，最后看 `frl bench`/回环是否通过。
