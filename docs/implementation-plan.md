# Ferriline 方案与实施计划（v4）

> Rust 实现的反向代理 / 端口映射系统，架构对标 [nps](https://github.com/yisier/nps)：客户端主动连接服务端，服务端集中定义端口映射，一个服务端管理多个客户端，对外统一提供服务。
> 原文单文件已按章节拆分为以下分册，本文件仅作导航索引；分册内容随实现修订回写，与代码不符时以代码为准。
>
> 基线：v4（2026-12-09）。实现进展与偏差以「实现修订」两册为准。

## 分册索引

| 分册 | 内容 | 何时读 |
| --- | --- | --- |
| [00-overview.md](implementation-plan/00-overview.md) | 定位、目标与非目标、与 nps / frp / sing-box 的对标结论 | 接手项目时先读 |
| [01-architecture.md](implementation-plan/01-architecture.md) | 三段式职责边界、拓扑与接入时序、ADR-001~018 全部理由 | 改动前确认约束来源 |
| [02-protocol.md](implementation-plan/02-protocol.md) | 分层、帧格式、消息集、错误码、承载一致性契约 | 改协议 / 加承载前必读 |
| [03-server-design.md](implementation-plan/03-server-design.md) | 模块划分、端口分配、隧道 supervisor、管理面与数据模型 | 改服务端前必读 |
| [04-client-design.md](implementation-plan/04-client-design.md) | 零配置接入码、端点回退、重连与本地目标校验 | 改客户端前必读 |
| [05-security.md](implementation-plan/05-security.md) | 三层策略合并、预设、有效期、fail2ban、审计 | 动安全相关代码前必读 |
| [06-nonfunctional-and-engineering.md](implementation-plan/06-nonfunctional-and-engineering.md) | 容量与性能目标、目录结构、工程约束与 CI 门禁 | 定性能目标时读 |
| [07-delivery-plan.md](implementation-plan/07-delivery-plan.md) | M0–M8 里程碑验收点、测试分层、风险对策 | 排期与验收时读 |
| [08-revisions-m0-m4.md](implementation-plan/08-revisions-m0-m4.md) | M0–M4 已实现内容、与正文的偏差 | 查「实际怎么做的」 |
| [09-revisions-m5-m8.md](implementation-plan/09-revisions-m5-m8.md) | M5–M8 实现补充与 M8 后全面审查结论 | 查现状与遗留问题 |
| [10-tier2-design.md](implementation-plan/10-tier2-design.md) | 第二梯队（0.2 之后）五项能力的设计：多客户端主备、承载择优、配置回滚、管理面自签 TLS、管理面随机入口路径 | 排 0.2 之后的工作时读（C/D/E 已实现，A/B 待做） |
| [11-geo-ip-acl.md](implementation-plan/11-geo-ip-acl.md) | 第三梯队：**数据面**来源 IP 国家黑白名单（per-tunnel）、本地库选型、失败语义与验收；接入面 Geo 暂不做 | 排 Geo / 来源治理工作时读（已实施） |
| [12-client-config-and-rename.md](implementation-plan/12-client-config-and-rename.md) | 客户端配置化（`frlc.toml`）+ 二进制改名（`frl-client` → `frlc`）：来源优先级、`service install` 零参数、改名影响面与实施顺序 | 动客户端启动参数 / 服务安装流程前读（已实施，ADR-017） |
| [13-global-geo-acl.md](implementation-plan/13-global-geo-acl.md) | 第四梯队：全局 + 隧道两级的来源国家黑白名单（AND 合成、比特集与代际缓存、拒绝日志节流、交集为空的告警口径） | 动国家名单 / 数据面准入顺序 / 被拒可观测性前读（已实施） |
| [14-command-channel.md](implementation-plan/14-command-channel.md) | 第五梯队：命令通道（服务端 → 客户端重启 / 具名脚本）的协议设计——`caps` 能力协商、`Command`/`CommandResult` 与关联 id、**最多一次**语义、仅加密承载与客户端本地开关 | 做「服务端要求客户端做事」的任何能力前读（**设计稿，未实施**，ADR-018） |

## 阅读顺序建议

1. 先读 `00` + `01`：知道做什么、为什么这么分层。
2. 再看与手头任务相关的设计分册（`02`~`05`）。
3. `08` / `09` 是「实现修订」的历史轨迹（哪一轮改了什么、为什么）；**设计分册已于 2026-12-09 按代码实测回写**（UI 方案、心跳方向、承载重启语义、指标与 API 清单等），两者若仍有出入，以代码为准并顺手修正 `08`/`09` 之外的正文。
4. `10` / `11` 是梯队设计：`10` 的 C/D/E 已实现、A/B 待做；`11` 的数据面 Geo 能力已实现（本地库 + per-tunnel 国家黑白名单）。
5. `12` 是客户端配置化与改名的实现记录：`frl-client` → `frlc`、`frlc.toml` 默认配置、`service install` 零参数（ADR-017）。
6. `13` 是第四梯队（全局 + 隧道两级国家名单，已实施）；`14` 是第五梯队（命令通道）的协议设计，**尚未实现**——先读它是为了在实现「服务端要求客户端做事」的能力时不要重造协商与语义，落地顺序见该册 §4。

相关文档：[里程碑验收手册](milestone-acceptance.md)、[全面审查报告](full-review.md)、[M8 压测结果](stress-test-m8.txt)。
