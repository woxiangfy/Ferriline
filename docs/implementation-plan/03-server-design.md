# 方案与实施计划 · 服务端设计

> 本文件是 [方案与实施计划](../implementation-plan.md)（v4）的分册；正文按章节拆出，并随实现修订回写，与代码不符时以代码为准。

## 分册索引

| 分册 | 覆盖范围 |
| --- | --- |
| [分册一：模块划分与数据模型（§6.1–§6.4）](03-server-design/01-module-and-data-model.md) | §6.1–§6.4 · 模块划分、数据模型与流量聚合、端口分配器、监听器与承载生命周期 |
| [分册二：转发、管理面与可观测性（§6.5–§6.8）](03-server-design/02-forwarding-api-and-observability.md) | §6.5–§6.8 · TCP 转发与多会话注册表、本机归属、管理 REST API、Web UI、可观测性 |

## 阅读顺序

按 § 编号顺序阅读；各分册保留原章节编号，正文里的「见 §x」可按下表定位到分册：

1. [模块划分与数据模型（§6.1–§6.4）](03-server-design/01-module-and-data-model.md)
2. [转发、管理面与可观测性（§6.5–§6.8）](03-server-design/02-forwarding-api-and-observability.md)
