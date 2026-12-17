# Ferriline 里程碑验收手册

> 每个里程碑的可执行验收步骤（命令 + 期望结果 + 排障要点）。原文单文件已按里程碑拆分为以下分册；分册内容随 CLI / REST 变更同步更新。
>
> 通用门禁与环境模板在 `00-common.md`，**任何里程碑验收前都要先读它**。

## 分册索引

| 分册 | 覆盖范围 |
| --- | --- |
| [00-common.md](milestone-acceptance/00-common.md) | 通用门禁、e2e 环境模板、常用命令速查、日志与排障要点 |
| [01-m0-m2.md](milestone-acceptance/01-m0-m2.md) | M0 骨架 + 零配置接入、M1 单隧道 TCP、M2 多客户端 + DB + 热更新 |
| [02-m3-m5.md](milestone-acceptance/02-m3-m5.md) | M3 UDP 映射、M4 六承载矩阵、M5 Web 管理面 |
| [03-m6-m7.md](milestone-acceptance/03-m6-m7.md) | M6 安全策略引擎、M7 可观测性与运维交付 |
| [04-m8-m9.md](milestone-acceptance/04-m8-m9.md) | M8 压测与发布、M9 全面审查 |
| [05-appendix-a-m2-script.md](milestone-acceptance/05-appendix-a-m2-script.md) | 附录 A：M2 端到端脚本原文 |

## 使用约定

- 验收统一在仓库外临时目录（如 `$env:TEMP`，见 `00-common.md` 的环境模板）进行，结束后停进程、删目录。
- 端口一律用示例中的 18xxx / 19xxx 区间，避免与管理面 8080、默认接入点 8024 冲突。
- **建客户端与建隧道已收归管理面**：CLI 不再提供 `client add` / `tunnel add`，分册里的相关步骤已改为
  `POST /api/clients`（响应里的 `invite`）与 `POST /api/tunnels` 的说明，最小脚本见 `tests/e2e/lib/admin.sh`。
- 结论写回 `docs/changes/YYYY-MM-DD.md`，带数值（吞吐、时延、重连次数），不要只写「通过」。

同时参考：[方案与实施计划](implementation-plan.md)、[M8 压测结果](stress-test-m8.txt)、[审查与遗留清单](full-review.md)。
