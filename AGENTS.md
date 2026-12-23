# 维护约定

## 干净

- 干净 = 可维护，不是什么都不动；收尾清掉临时文件、死代码、死配置。
- 仓库不放二进制、大资源、构建产物；客户端与安装包产物只进 GitHub Release。
- 不堆临时补丁、兜底脚本和过期文档；配置与数据分离，本地状态不入库。

## 资源

- 二进制走 GitHub Release，tag 为 `geph5-client-v<上游版本>-fork.<fork 序号>`；fork 序号由已有 fork tag 最大值 +1 自动生成（没有 fork tag 时从 1 开始，重置后即 `fork.1`）；每个 release 附 `SHA256SUMS.txt` 与 `geph5-update-manifest.json`，资产名固定为 `geph5-client-windows-x86_64.exe`、`geph5-client-linux-x86_64`、`geph-windows-setup.exe`（完整 Windows 安装包：GUI + manager + client）。
- 发布由 `Publish release` 在 push `geph5` 时自动构建；`.github/**`、Markdown 文档和 `.gitignore` 改动不触发无意义的发布。
- 安装包、日志、下载缓存都是本地状态，不进仓库。

## 文档与注释

- 注释写为什么，不写复述代码的无信息注释。
- 改上游代码前写清原契约，放在 commit 或代码旁；规则只写判断方法，具体分支、文件、提交用命令查。
- README 保持上游原样；fork 的维护规则放本文件，使用方式在 Release 说明里。

## 提交与分支

- 一次一个方向：上游同步、fork 自有修复、清理、配置各自独立；commit 用英文 conventional。
- `master` 只做上游镜像，每次同步由 Action fast-forward 到 `geph-official/geph5@master`，不放 fork 提交。
- fork 自有、直接发布的内容在 `geph5`（默认分支）；能上游接受的修复从上游 `master` 开 `upstream/<主题>` 分支（同类修复追加原分支、长期保留；提 PR 前 rebase 到最新上游，默认不主动开 PR），再 cherry-pick 回 `geph5`；同步用 merge，不改写历史。
- 分支在仓库外 worktree 开；提交前先读 diff，本地跑相关测试与 clippy。

## 依赖与来源

- 上游代码来自 `geph-official/geph5`；fork 发布与镜像为 `InFengQwQ/geph5`。
- 依赖升级随上游同步进入；fork 不私改 `Cargo.lock`，除非修复确实需要并在 PR/提交里说明。
- 不提交任何 token、私钥或上游 R2 凭据；发布只用仓库自带的 `GITHUB_TOKEN`。

## 同步与发布

- `Sync fork` 在 UTC 0 点和 12 点（北京时间 08:00、20:00）探测上游，先把 `master` fast-forward 到上游，再把新提交 merge 进生成的 `chore/sync-fork` 并开/更新到 `geph5` 的 PR，不自动合 `geph5`、不改写历史。
- 同步遇到冲突时保留 fork 侧并在 PR 正文逐文件列出；解决后即使树与 `geph5` 相同也提交 merge commit 并开 PR 记录上游祖先，合并前必须确认被保留或丢弃的上游改动是否还需要人工移植。没有任何待同步内容时关闭陈旧 PR。
- 同步 PR 只用 merge commit 合入（仓库已关闭 squash/rebase）；`chore/sync-fork` 是生成分支，不在上面手改，工作流用 lease 保护避免覆盖手工提交。
- GUI 源码通过 `third_party/gephgui-pkg` submodule 锁定在已同步的上游稳定 tag（当前 `v5.9.4`），不复制源码进主树、不在构建时临时拉上游；`Sync fork` 会把该 submodule 更新到上游最新稳定 tag 并随同步 PR 审核合并。
- 同步合并进 `geph5` 后，`Publish release` 自动编译 Windows x64 与 Linux x86_64(musl) 客户端，并用该 submodule + `gephgui-wry` + fork 的 `geph5` 构建完整 Windows 安装包（GUI 版本由 submodule 所指 tag 自动派生为 `<上游版本>-fork.<fork 序号>`，当前为 `5.9.4-fork.<fork 序号>`），发布 GitHub Release；本地安装不自动发生。
- 发行资产只从 `geph5` 的提交构建；`workflow_dispatch` 也必须选 `geph5`，`master` 镜像不触发发布。fork 上上游自带的 `Build and Upload`、`TelegramNotifier` 保持 disabled；不删其文件，避免同步冲突。

## 更新源

- 手动下载与客户端内 Windows 自动更新的分发源都是 fork 的 GitHub Releases，不依赖上游 R2 secrets。
- `updates.rs` 从 fork 最新 Release 的 `geph5-update-manifest.json` 读取 `windows-stable` 清单（HTTPS + SHA256 校验，不使用上游签名密钥、不伪造上游清单）；GUI 按清单下载 `geph-windows-setup.exe` 并校验 SHA-256，随后运行安装包。
- 完整 Windows 安装包内置 GUI 5.9.4、manager 与 fork client；fork 安装包未做 Authenticode 签名（仅在上游 Trusted Signing 工具可用时才会签），旧 GUI（5.9.4 及更早）或非 Windows 平台仍走各自上游更新路径；回滚靠保留旧 Release 资产并重新安装旧完整包。版本是否更新以 `-fork.<序号>` 递增为准：同一上游基线下 semver 按 fork 序号比较；同步到新上游时 submodule/tag 变，前缀自然更新、fork 序号继续递增，不手改上游前缀。从旧上游 GUI 升级时旧 `%LOCALAPPDATA%\geph5-dl` 更新缓存必须清掉：semver 里同名上游 release 高于 `-fork.N` 预发布。

## 验证与交流

- 能读代码、配置、网络定论的先读；不反复实测同一项，必须实测用真实流程；测完清现场。
- 合并同步 PR 前先本地验证受影响改动；合并后由 `Publish release` 编译，发布后以资产校验和与实际下载结果为准。
- 结论用事实和数字；先说明再做，没让做的不做；不确定先问，范围一次说全。
