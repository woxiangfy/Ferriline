# 发布清单（Release Checklist）

> 适用：`frl` / `frlc` 对外版本发布（三平台发行包 + 校验和）。配套脚本与工作流：
> `.github/workflows/release.yml`、`.github/workflows/gate.yml`；Linux 验收记录见
> [`linux-acceptance.md`](linux-acceptance.md)；升级 / 回滚步骤见 [`deployment.md`](deployment.md)「升级」「回滚」。
>
> 原则：版本号只有一个来源（`Cargo.toml` 的 `[workspace.package] version`）；标签 `vX.Y.Z` 必须与它一致；
> 同一版本号不重复发布，出问题就 bump 下一个 patch 版本。

## 1. 发版前检查

- [ ] 工作区干净（`git status` 无未提交改动），变更已按主题提交。
- [ ] `CHANGELOG.md` 的 `[Unreleased]` 已归并到 `## [X.Y.Z] - YYYY-MM-DD`（含破坏性变更、迁移与升级提示）。
- [ ] `docs/next-steps.md`、`docs/full-review.md`、`docs/implementation-plan.md`、`AGENTS.md` 的现状描述已同步；
      文档未超体积红线（单份 Markdown ≤ 30KB 且 ≤ 500 行，`docs/changes/` 除外）。
- [ ] `migrations/0001_init.sql` 字节未变；新增 schema 改动只以新编号迁移文件出现。
- [ ] 门禁全绿：`cargo fmt --all -- --check`、`cargo clippy --all-targets -- -D warnings`、
      `cargo test --all`（记录通过数，不得低于上一次基线）。
- [ ] 协议 / 客户端 / REST 的破坏性变更已在 `CHANGELOG.md` 与 Release 说明中写明升级步骤。
- [ ] 涉及升级 / 迁移的改动已过 `tests/e2e/upgrade-e2e.sh`；灾备改动已过 `recovery-e2e.sh`。

## 2. 版本号、提交与标签

```bash
# 1) 改 Cargo.toml 的 [workspace.package] version 为 X.Y.Z
# 2) 把 CHANGELOG 的 Unreleased 改为 [X.Y.Z] - YYYY-MM-DD 并补日期
git add Cargo.toml Cargo.lock CHANGELOG.md docs/changes/YYYY-MM-DD.md
git commit -m "chore(release): X.Y.Z"
git tag vX.Y.Z
git push origin HEAD --tags
```

- 必须走 `v*` 标签触发 `.github/workflows/release.yml`；手动 `workflow_dispatch` 同样按当前
  `Cargo.toml` 版本建标签并发布（不再需要输入）。
- 不要移动 / 删除已推送的标签，不要在同一版本号上覆盖产物。

## 3. 工作流预期

`release.yml` 依次执行（任一失败即不出包）：

1. **gate**：复用 `gate.yml`（fmt / clippy / 两平台测试 / MSRV / e2e 脚本语法）。
2. **version**：从 `Cargo.toml` 解析版本并校验 `v*` 标签一致。
3. **geoip**：下载当月 DB-IP Lite 并拆分为 `country-v4.csv.gz` / `country-v6.csv.gz`（当月未发布自动回退上个月）。
4. **build**：三目标发布构建并打包：
   - `frl-X.Y.Z-x86_64-unknown-linux-gnu.tar.gz`（动态链接 glibc）
   - `frl-X.Y.Z-x86_64-unknown-linux-musl.tar.gz`（全静态；校验产物非动态链接）
   - `frl-X.Y.Z-x86_64-pc-windows-msvc.tar.gz`
   构建阶段还会校验 `frl --version` / `frlc --version` 与 `Cargo.toml` 版本一致
   （`frl X.Y.Z (<短 commit>)`，前缀必须逐字匹配）。
5. **publish**：校验三份产物齐全 → 生成 `SHA256SUMS` → 创建 GitHub Release 并上传产物与校验和。

## 4. 发布后验证

- [ ] Release 页面三份 `.tar.gz`、`SHA256SUMS` 与自动生成的 Release notes 都在；人工补「主要变更 /
  破坏性变更 / 升级提示 / 产物说明」。
- [ ] 选一台干净机器下载并校验：

  ```bash
  sha256sum -c SHA256SUMS
  tar -xzf frl-X.Y.Z-x86_64-unknown-linux-musl.tar.gz
  ./frl-X.Y.Z-x86_64-unknown-linux-musl/frl --version   # 应为 frl X.Y.Z (<短 commit>)
  ./frl-X.Y.Z-x86_64-unknown-linux-musl/frlc --version  # 应为 frlc X.Y.Z (<短 commit>)
  ./frl-X.Y.Z-x86_64-unknown-linux-musl/frl --config frl.toml --check-config
  ```

- [ ] 用默认配置启动一次服务端：`<前缀>/v1/healthz` 带 Bearer 令牌返回 200；`/` 返回管理面登录页。
- [ ] `docs/linux-acceptance.md` 记录本次 Linux 验收（CI 运行号、产物清单、已知缺口）；
      `docs/next-steps.md` 与 `docs/changes/YYYY-MM-DD.md` 写入发版记录。
- [ ] 若为破坏性版本：确认 `CHANGELOG.md`、Release 说明、`README.md` 升级提示三处一致。

## 5. 回滚与补发

- 产物有问题：不删除已发布标签，直接 bump patch 版本重新发版，并在 Release 说明标注替代关系。
- 用户侧回滚：先停服 → `frl db restore` 恢复升级前备份 → 换回旧二进制 → 启动
  （新版迁移是单向的，旧二进制不能直接打开已升级的库；步骤见 `docs/deployment.md`「回滚」）。
