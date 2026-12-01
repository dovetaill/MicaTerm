# Mica Term GPUI（V4 Git 仓库云同步）：四阶段正交实施路线图、AGY × Codex 协作准则与风险防护矩阵（计划篇）

> [!NOTE]
> **编排策略**：遵循 **AGY × Codex** 联合审定的 **「Git 线协议与对象打包纯函数先行 $\rightarrow$ HTTPS/SSH 双通道传输与私有库强门禁 $\rightarrow$ `PublishView` 单笔提交合并发布集成 $\rightarrow$ GPUI 设置交互、真实 Git 互操作测试与打包体积实测」** 四阶段演进顺序。每个阶段均可独立编译、独立单测验收，**100% 复用 `Cargo.lock` 已有依赖，严禁过度防御式编程**。
>
> 配套文档：[17-原因篇](file:///home/wwwroot/mica-term-gpui/docs/17-git-sync-root-causes-and-tradeoffs.md) · [18-方案篇](file:///home/wwwroot/mica-term-gpui/docs/18-git-sync-architecture-design.md) · [20-实施篇](file:///home/wwwroot/mica-term-gpui/docs/20-git-sync-step-by-step-execution-spec.md)

---

## 一、四阶段里程碑总览

```mermaid
flowchart LR
    S1["Stage 1\nGit 线协议·Packfile v2 编解码\n与单一 URL 归一化解析器"] --> S2["Stage 2\nSmart HTTPS & russh 双通道传输\n私有仓库硬门禁与 KnownHosts 加固"]
    S2 --> S3["Stage 3\nPublishView 暂存与单笔原子提交\n并发非快进自动三路合并重试"]
    S3 --> S4["Stage 4\nSyncSettingsView 四大 Git 预设\n专用部署密钥弹窗·全链路回归与测体"]
```

| 阶段 | 里程碑名称 | 解决的核心问题 | 涉及核心文件 / 模块 | 阶段独立验收标准 |
| :---: | :--- | :--- | :--- | :--- |
| **Stage 1** | **Git 对象、Pkt-Line、Packfile v2 编解码与目标解析器** | 零外部 `git` 实现标准 `pkt-line` 帧、`side-band-64k` 解复用、有界 `PACK v2` 解包（含包内前向 `REF_DELTA` / `OFS_DELTA` 与解压上限）、Git Tree 目录 `'/'` 排序与最小推送包编码，以及 `NormalizedGitTarget` 单一 URL 解析器 | `Cargo.toml`<br>`src/sync/mod.rs`<br>`src/sync/model.rs`<br>`src/sync/http_client.rs`<br>`src/sync/git_pack.rs` | 纯函数单元测试全绿：真实 `git` 生成的含 Delta 压缩包可 100% 还原并校验 SHA-1；我方编码的 Commit/Tree/Blob Pack 包经系统 `git index-pack --strict` 与 `git fsck --full` 零警告通过；GitHub / GitLab 多级子群组 / Gitee / SCP / `ssh://` 端口与 IPv6 地址解析准确无误 |
| **Stage 2** | **Smart HTTPS / SSH 双传输栈、私有仓库门禁与 `KnownHostsStore` 加固** | 打通基于 `SyncHttpClient` 的 Smart HTTP 与基于 `russh` 的二进制无 PTY `git-upload-pack` / `git-receive-pack` 通道；实现 GitHub / GitLab / Gitee 认证 API 肯定性私有校验 + 匿名反向探针；加固并发 `KnownHostsStore` 首次信任锁与前后台指纹确认 | `src/sync/git.rs`<br>`src/ssh/known_hosts.rs`<br>`src/ssh/client.rs` | 本地真实 `git-http-backend` / 模拟 Forge 服务器与 `russh` 测试服务端互操作通过：公开仓库与企业 `internal` 仓库均返回 `RepositoryNotPrivate` 且 **0 字节 Pack 上传**；GitLab 缺 `read_api` 权限精准提示；空闲轮询引用未变时 0 Pack 下载；未知/篡改 SSH 指纹前后台行为严格符合契约 |
| **Stage 3** | **`PublishView` 事务暂存、单笔快进提交与引擎无缝集成** | 重构 `backend.rs` 抽出 `ObjectBackend` 与操作级 `PublishView`，使单轮同步（含多分支收敛与超期快照修剪）严格合并为 **1 个快进 Git Commit**，原样保留仓库中 `README.md`/可执行文件/软链接/子模块，闭环并发非快进自动合并重试、丢包对账与单次拉取历史时间线 | `src/sync/backend.rs`<br>`src/sync/engine.rs` | 双客户端对同一裸 Git 仓库并发抢写（含单改 `README` 与双改加密金库）：全程自动三路合并收敛，零丢数据、零多余碎提交、受保护分支钩子拒绝不死循环重试；`README.md`、`100755` 脚本、`120000` 软链接与子目录在多次同步与修剪后模式与 OID 100% 不变；原有 WebDAV / S3 全部回归测试零退化 |
| **Stage 4** | **`SyncSettingsView` Git 交互、部署密钥辅助与跨平台打包测体** | 新增 `GitHub` / `GitLab` / `Gitee` / `通用 Git` 预设（索引 `6..=9`），实现 HTTPS/SSH 自适应表单、一键生成/导入同步专用 Ed25519 密钥与公钥复制、前台 SSH 指纹弹窗桥接、草稿凭据防串泄恢复，并完成 `880×560` 交互回归与 Windows 便携包体积对比 | `src/ui/modals.rs`<br>`src/ui/workspace.rs`<br>`tests/settings_ui.rs`<br>`build-win-64.sh` | `880×560` 最小窗口下切换 10 个预设不丢输入焦点与已有凭据，修改输入框不触发私钥冗余拷贝；一键生成部署密钥、取消未知主机指纹、拦截篡改指纹、配对与改密回滚全链路 Headless UI 测试全绿；`cargo clippy`、`cargo test --locked` 与 `build-win-64.sh --skip-publish` 构建通过并记录真实体积增量 |

---

## 二、AGY × Codex 互补协作与反过度防御硬约束

为确保代码精炼、可靠且不滑向“过度防御面条代码”，实施期严格执行以下共同纪律：

1. **零新增 `Cargo.lock` 之外的第三方依赖，零外部可执行程序**：
   - 仅在 `Cargo.toml` 中将 [Cargo.lock](file:///home/wwwroot/mica-term-gpui/Cargo.lock#L7013) 已锁定的纯 Rust 零依赖包 `sha1_smol = "1.0.1"`（或 `sha1 = "0.11.0"`）提升为直接依赖，避免拖入数十个 `gix-*` 子包或 `libgit2` C 库，也绝不调用系统 `std::process::Command::new("git")`。
2. **严格单一事实源（Single Source of Truth）**：
   - **唯一封包与唯一合并器**：Git 后端 100% 复用 `MICASYNC\x01` 二进制快照封包、`RemoteManifest` 签名校验与 `merge_vault_payloads` 合并纯函数，绝不为 Git 另起炉灶定义第二套 JSON/密文格式；
   - **唯一协议推导源**：HTTPS 令牌模式与 SSH 私钥模式**唯一由 `NormalizedGitTarget` 解析出的 `GitRemote`（`Https` vs `Ssh`）决定**，不在 `SyncConfig` 中冗余存储可能与 URL 互相矛盾的 `git_auth_mode` 字段；
   - **唯一快照淘汰规则**：抽出 `retention_paths(...)` 纯计算辅助函数，WebDAV/S3 事后删除与 Git 提交前同树裁剪共用同一套保留最少 5 份、保护当前 Head 与未合并分支的判定逻辑；
   - **唯一目标判等入口**：扩展 `is_same_sync_target` 统一委派 `NormalizedGitTarget::parse` 与 `NormalizedSyncTarget::new`，UI 凭据自动回填与工作区换绑检测共用同一判等结果。
3. **严禁静默吞错与失真兜底**：
   - 严禁在 `git-receive-pack` 未返回明确 `unpack ok` + `ok <ref>` 时仅凭 HTTP `200` 判定推送成功；
   - 严禁在私有仓库校验遇到 `401/403`、令牌缺 `read_api` 权限或网络超时时 `.unwrap_or(())` 静默放行；更严禁把受保护分支钩子拒绝当成普通并发冲突盲目循环重推；
   - 严禁将损坏的 Git Pack 协议包吞入历史时间线的“旧密钥无法预览”分支，传输层损坏必须原样报出明确错误。
4. **AGY 监督复审闭环**：
   - 向 `codex` 下发编码或专项核查任务时，显式附带最小完整改动与反过度防御指令；
   - 每一阶段合入前，由 AGY 逐行复审 `git diff`，清理任何无用包装层、冗余二次校验与临时测试残留，并独立执行全套编译、Clippy 与集成测试验收。

---

## 三、关键风险与确定性防护矩阵

| 风险场景 | 潜在后果 | 确定性防护设计 |
| :--- | :--- | :--- |
| **用户误建了 Public 公开仓库，或企业 GitLab 建成了全公司可见的 `internal` 仓库** | 密文快照与 KDF 盐被外部爬虫或全司员工克隆，面临离线暴力破解风险 | `require_private()` 在连接测试、首次配对以及**每次上传推送前**强制执行：认证 API 严格要求 `private == true` / `visibility == "private"`，SSH/通用模式叠加未认证公开暴露反向探针，一旦非私有立即阻断且 **0 字节上传**。 |
| **配对时是私有仓库，半年后用户在网页端手滑把仓库改成了 Public** | 后台 5 秒防抖自动同步把新改的服务器密码继续推上公开仓库 | 将 `require_private()` 置于 `GitBackend` 每次写操作发包之前（覆盖日常推送、改密、回滚推送），仓库变公开后首次推送立即熔断拦截并在状态栏与设置页亮红告警，同时保留本地备份恢复能力不受影响。 |
| **用户勾选“Add a README”初始化了非空仓库，或仓库内有其他脚本/软链接** | 粗暴重写根目录 Tree 会把用户的 `README.md`、`.gitignore` 或可执行权限全部抹除 | `PublishView::Git` 基于远端当前分支 `tip_oid` 的原树按路径增量替换 `<prefix>/manifest.json` 与 `<prefix>/snapshots/*`，其余所有树条目按原始字节名、原始 `mode` 与原始 `GitOid` 100% 无损保留。 |
| **Gitee 用户尝试配置仓库「部署公钥（Deploy Key）」进行同步** | 拉取测试成功，但首次推送时永远报权限拒绝（因 Gitee 部署公钥仅只读） | 选择 `Gitee` 预设且检测到 SSH 地址时，UI 内联提示直接点明「Gitee 仓库部署公钥仅支持只读，SSH 同步请将公钥添加至个人账户 SSH 公钥，或切换为 HTTPS 私人令牌」，并在推送被拒时给出同源排障提示。 |
| **两台电脑离线修改后同秒推送，或服务端分支开启了禁止直接 Push 的受保护规则** | 非快进冲突若不自动处理会逼用户手解冲突；受保护分支若误当冲突会无意义重试 | 精确解析 `report-status`：仅非快进旧引用冲突（`non-fast-forward`）自动重拉最新提交并在内存跑 `merge_vault_payloads` 合出快进新提交；遇到 `protected branch` / `hook declined` 立即停止重试并提示改用独立分支（如 `mica-sync`）。 |
| **恶意或异常 Git 远端返回超大 Delta 压缩炸弹或 SHA-256 实验仓库** | 客户端内存暴涨 OOM 崩溃或 20B/32B OID 解析错位 | 引用发现阶段显式拒绝 `object-format=sha256`；Pack 解码器硬性限制最大网络包 `64 MiB`、对象数 `<= 4,096`、Delta 链深 `<= 64`、单对象 `<= 32 MiB`、整包累计解压 `<= 128 MiB`。 |
| **后台自动同步期间远端 SSH Git 服务器主机密钥首次出现或发生变更** | 后台无窗口挂死等待确认，或被中间人攻击窃取传输流量 | 前台测试/保存通过现有模态框展示 SHA-256 指纹由用户确认信任；后台无界面同步遇到未知指纹立即返回待确认提示，遇到指纹变更（`Changed`）在前后台一律硬阻断告警。 |
