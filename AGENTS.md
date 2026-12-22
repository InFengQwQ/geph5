# 维护约定

## 干净

- 干净 = 可维护，不是什么都不动；收尾清掉临时文件、死代码、死配置。
- 仓库不放二进制、大资源、构建产物；`geph5-client` 产物只进 GitHub Release。
- 不堆临时补丁、兜底脚本和过期文档；配置与数据分离，本地状态不入库。

## 资源

- 二进制走 GitHub Release，tag 为 `geph5-client-v<上游版本>-fork.<run_number>`；每个 release 附 `SHA256SUMS.txt`，资产名固定为 `geph5-client-windows-x86_64.exe`、`geph5-client-linux-x86_64`。
- 发布由 `Publish release` 在 push `geph5` 时自动构建；文档、工作流改动不触发无意义的发布。
- 安装包、日志、下载缓存都是本地状态，不进仓库。

## 文档与注释

- 注释写为什么，不写复述代码的无信息注释。
- 改上游代码前写清原契约，放在 commit 或代码旁；规则只写判断方法，具体分支、文件、提交用命令查。
- README 保持上游原样；fork 的维护规则放本文件，使用方式在 Release 说明里。

## 提交与分支

- 一次一个方向：上游同步、fork 自有修复、清理、配置各自独立；commit 用英文 conventional。
- `master` 只做上游镜像，每次同步由 Action fast-forward 到 `geph-official/geph5@master`，不放 fork 提交。
- fork 自有、直接发布的内容在 `geph5`（默认分支）；能上游接受的修复从 `upstream/master` 开主题分支，再 cherry-pick 回 `geph5`；同步用 merge，不改写历史。
- 分支在仓库外 worktree 开；提交前先读 diff，本地跑相关测试与 clippy。

## 依赖与来源

- 上游代码来自 `geph-official/geph5`；fork 发布与镜像为 `InFengQwQ/geph5`。
- 依赖升级随上游同步进入；fork 不私改 `Cargo.lock`，除非修复确实需要并在 PR/提交里说明。
- 不提交任何 token、私钥或上游 R2 凭据；发布只用仓库自带的 `GITHUB_TOKEN`。

## 同步与发布

- `Sync fork` 在 UTC 0 点和 12 点（北京时间 08:00、20:00）探测上游，有新提交才把 `upstream/master` merge 进 `chore/sync-fork` 并开/更新到 `geph5` 的 PR，不自动合 `geph5`；每次都把 `master` fast-forward 到上游。
- 同步遇到冲突时保留 fork 侧并在 PR 正文逐文件列出；合并前必须确认这些上游改动是否还需要人工移植。没有任何待同步内容时关闭陈旧 PR。
- 同步合并进 `geph5` 后，`Publish release` 自动编译 Windows x64 与 Linux x86_64(musl) 客户端并发布 GitHub Release；本地安装不自动发生。
- 发行资产只从 `geph5` 的提交构建；`workflow_dispatch` 可手动重发，`master` 镜像不触发发布。

## 更新源

- 对外分发源是 fork 的 GitHub Releases，不依赖上游 R2 secrets。
- 客户端内 `updates.rs` 仍校验上游 minisign 签名的清单，GUI 自动更新会安装上游完整安装包；在自己签名的清单、更新安装包和客户端更新路径落地前，不伪造官方清单，也不把官方公钥替换成无签名兜底。
- 需要 fork 自动更新时，先决定更新载体（完整安装包或仅 `geph5-client.exe`）、签名密钥托管与回滚方式，再改 `updates.rs` 和发布流水线。

## 验证与交流

- 能读代码、配置、网络定论的先读；不反复实测同一项，必须实测用真实流程；测完清现场。
- 合并同步 PR 前看构建结论；发布后以资产校验和与实际下载结果为准。
- 结论用事实和数字；先说明再做，没让做的不做；不确定先问，范围一次说全。
