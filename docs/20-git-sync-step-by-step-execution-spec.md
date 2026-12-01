# Mica Term GPUI（V4 Git 仓库云同步）：源码级分步实施与自动化验收手册（实施篇）

> [!NOTE]
> **使用说明**：本手册与 [17-原因篇](file:///home/wwwroot/mica-term-gpui/docs/17-git-sync-root-causes-and-tradeoffs.md)、[18-方案篇](file:///home/wwwroot/mica-term-gpui/docs/18-git-sync-architecture-design.md)、[19-计划篇](file:///home/wwwroot/mica-term-gpui/docs/19-git-sync-roadmap-plan.md) 配套，逐阶段落实到具体文件路径、`Cargo.toml` 锁定依赖声明、Rust 数据结构与函数签名、Git 线协议细节及自动化测试断言。待您审阅批准后严格按本手册执行。

---

## 零、模块拓扑与 `Cargo.toml` 锁定依赖声明

### 0.1 `src/sync/` 模块增补结构
保持现有 9 个子模块职责清晰，仅新增 **2 个高内聚子模块**（`git_pack.rs` 纯编解码 + `git.rs` 传输与后端）：
```text
src/sync/
 ├── mod.rs          # 新增导出 pub mod git; pub mod git_pack;
 ├── model.rs        # 扩展 SyncProviderKind (追加 4 个 Git 预设)、SyncConfig、SyncBackendSecret、SyncError
 ├── http_client.rs  # 补充默认 User-Agent、非自动跨域重定向读取及 is_same_sync_target Git 分发
 ├── git_pack.rs     # 纯函数无 I/O：GitOid(SHA-1)、pkt-line、side-band-64k、有界 Packfile v2 编解码、Git Tree 构造
 ├── git.rs          # NormalizedGitTarget、require_private() 双层门禁、Smart HTTP / russh 通道、GitBackend 与本地浅缓存
 ├── backend.rs      # ObjectBackend (WebDAV/S3) + GitBackend 统一封装、PublishView 暂存单笔提交与 retention_paths()
 ├── engine.rs       # 复用 PublishView 跑通配对、常规轮次、改密、回滚及单次锁定树时间线读取
 ├── crypto.rs       # 100% 原样复用（零改动）
 ├── merge.rs        # 100% 原样复用（零改动）
 ├── local_store.rs  # 100% 原样复用（零改动）
 ├── webdav.rs       # 100% 原样复用（零改动）
 └── s3.rs           # 100% 原样复用（零改动）
```

### 0.2 `Cargo.toml` 依赖增补（100% 命中 `Cargo.lock` 已锁定包，零网络下载、零 C 库）
在 [Cargo.toml](file:///home/wwwroot/mica-term-gpui/Cargo.toml#L51) 新增 1 行直接引用（已在 [Cargo.lock](file:///home/wwwroot/mica-term-gpui/Cargo.lock#L7013) 锁定，纯 Rust 零传递依赖，且与现有 `sha2 0.10` 无 `digest` 版本冲突）：
```toml
sha1_smol = "1.0.1"
```

---

## Stage 1：领域配置扩展、Git 线协议编解码与单一目标解析器

### 1.1 同步模型与错误类型扩展（[src/sync/model.rs](file:///home/wwwroot/mica-term-gpui/src/sync/model.rs)）
1. **在 `SyncProviderKind` 末尾追加 4 个 Git 预设**（确保旧索引 `0..=5` 与既有 JSON 反序列化完全兼容）：
   ```rust
   #[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
   pub enum SyncProviderKind {
       JianguoyunWebDav,
       GenericWebDav,
       TencentCos,
       AliyunOss,
       QiniuKodo,
       GenericS3,
       GitHub,
       GitLab,
       Gitee,
       GenericGit,
   }
   ```
   补充精确分类谓词（替换原代码中的 `!is_webdav()` 二元假设）：
   - `pub fn is_webdav(self) -> bool`
   - `pub fn is_s3(self) -> bool`（`TencentCos | AliyunOss | QiniuKodo | GenericS3`）
   - `pub fn is_git(self) -> bool`（`GitHub | GitLab | Gitee | GenericGit`）
   - `pub fn label(self) -> &'static str`（`"GitHub"` / `"GitLab"` / `"Gitee 码云"` / `"通用 Git"`）
2. **`SyncConfig` 与 `SyncBackendSecret` 向后兼容扩展**（全部加 `#[serde(default)]`）：
   ```rust
   pub struct SyncConfig {
       // ... 保持原有字段不变 ...
       #[serde(default)]
       pub git_branch: Option<String>,    // None 表示首次连接自动识别远端 HEAD 默认分支，配对后写回锁定
       #[serde(default)]
       pub git_web_base: Option<String>,  // 自建非标端口 SSH Git 可选指定 Web/API 根地址
   }

   #[derive(Default, Serialize, Deserialize, Zeroize, ZeroizeOnDrop)]
   pub struct SyncBackendSecret {
       #[serde(default)]
       pub password_or_secret_key: String, // WebDAV 密码 / S3 SecretKey / Git HTTPS PAT (或 SSH 可选只读 API Token)
       #[serde(default, skip_serializing_if = "Option::is_none")]
       pub ssh_private_key_pem: Option<String>,
       #[serde(default, skip_serializing_if = "Option::is_none")]
       pub ssh_passphrase: Option<String>,
   }
   ```
3. **`SyncError` 增补私有库门禁与传输中立文案**：
   - 新增 `RepositoryNotPrivate { visibility: String }`：展示为 `"安全策略拦截：检测到目标 Git 仓库为非私有状态（{visibility}），请先在托管平台将其设为私有（Private）仓库后再同步"`；
   - 新增 `UntrustedSshHost { host: String, port: u16, fingerprint: String }`：供后台静默同步遇到陌生主机密钥时明确引导用户前往同步设置确认指纹；
   - 将 `SyncError::PreconditionFailed` 的 `Display` 文案调整为 `"远端并发写入条件冲突（远端状态已更新）"`，同时兼容 HTTP `ETag` 与 Git 引用 CAS。

### 1.2 纯函数 Git 帧与有界 Packfile v2 编解码（`src/sync/git_pack.rs`）
1. **核心值类型**：
   ```rust
   #[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
   pub struct GitOid(pub [u8; 20]);

   #[derive(Clone, Debug, PartialEq, Eq)]
   pub struct GitTreeEntry {
       pub mode: Vec<u8>, // 如 b"100644", b"100755", b"120000", b"160000", b"40000"
       pub name: Vec<u8>, // 保留原始字节，兼容非 UTF-8 无关文件名
       pub oid: GitOid,
   }
   ```
2. **`pkt-line` 与 `side-band-64k` 帧读写**：
   - `encode_pkt_line(payload: &[u8]) -> Result<Vec<u8>, SyncError>`、常量 `PKT_FLUSH = b"0000"`；
   - 流式异步/切片帧读取器：精确校验 4 位十六进制长度（总长上限 `65,520` 字节，`0000` 为 `Flush`，`< 4` 且非 `0000..=0003` 报协议格式错误）；
   - `demux_sideband`: 通道 `1` 拼接 Pack 或嵌套 `report-status` 数据流，通道 `2` 记录调试进度，通道 `3` 立即抛出远端致命错误消息。
3. **有界 `Packfile v2` 解包与生成**：
   - 常量硬限额：`MAX_PACK_BYTES = 64 * 1024 * 1024`、`MAX_PACK_OBJECTS = 4_096`、`MAX_DELTA_DEPTH = 64`、`MAX_OBJECT_BYTES = 32 * 1024 * 1024`、`MAX_TOTAL_UNPACKED_BYTES = 128 * 1024 * 1024`；
   - `unpack_v2(pack: &[u8]) -> Result<BTreeMap<GitOid, (GitObjKind, Bytes)>, SyncError>`：
     1. 校验 `b"PACK"` 头、版本 `2`、对象数及末尾 20B SHA-1 校验和；
     2. 逐条目解析变长类型与目标大小，用 `flate2::Decompress::new(true)` 精确消费 Zlib 压缩流并推进游标；
     3. 支持 `Commit(1)`、`Tree(2)`、`Blob(3)`、`Tag(4)`、`OfsDelta(6)` 与 `RefDelta(7)`（两阶段解析包内前向 `RefDelta` 基准，拒绝包外未知基准与环路，还原后计算标准 `"{kind} {len}\0"` 头 + 内容 SHA-1 入表）；
   - `encode_pack_v2(objects: &[(GitObjKind, &[u8])]) -> Vec<u8>`：将新增 Blob/Tree/Commit 编码为标准 `PACK v2` 流并附带尾部 SHA-1；
   - `parse_tree` / `encode_tree`：严格实现 Git 树条目比较器 `git_tree_entry_cmp`（`mode == b"40000"` 的目录按名称末尾隐式追加 `b'/'` 参与字节序排序），并在给定原树快照基础上提供纯函数 `apply_prefix_mutations(...)`（仅替换 `<prefix>/manifest.json` 与 `<prefix>/snapshots/*`，原样保留其余所有模式与 `GitOid`，遇到同名文件阻塞建目录时明确报错）。

### 1.3 单一 Git 目标解析器 `NormalizedGitTarget`（`src/sync/git.rs` & [http_client.rs](file:///home/wwwroot/mica-term-gpui/src/sync/http_client.rs)）
```rust
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GitRemote {
    Https { clone_url: url::Url },
    Ssh { user: String, host: String, port: u16, repo_path: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NormalizedGitTarget {
    pub provider: SyncProviderKind,
    pub remote: GitRemote,
    pub repo_full_path: String,       // 去除了最多一个末尾 ".git" 的 "owner/repo" 或 "group/sub/repo"（保留原始大小写）
    pub web_base: Option<url::Url>,   // 供 REST API 校验私有性使用
    pub branch: Option<String>,       // 校验合法 Git 分支名（拒绝 ".."、控制字符、尾 ".lock" 等）
    pub key_prefix: String,           // "" 或 "MicaTerm/"
}
```
- 在 `http_client::is_same_sync_target(a, b)` 入口优先判断 `a.provider.is_git() || b.provider.is_git()`，两侧同为 Git 时比较 `a.provider == b.provider`、归一化后的 `NormalizedGitTarget`（忽略末尾 `.git` 差异与前缀斜杠差异）以及 HTTPS 下的有效认证用户名。

---

## Stage 2：HTTPS / SSH 双通道传输、私有仓库门禁与 `KnownHostsStore` 加固

### 2.1 `KnownHostsStore` 并发首信保护与 SSH 复用抽取（[known_hosts.rs](file:///home/wwwroot/mica-term-gpui/src/ssh/known_hosts.rs) & [client.rs](file:///home/wwwroot/mica-term-gpui/src/ssh/client.rs)）
1. 在 [known_hosts.rs](file:///home/wwwroot/mica-term-gpui/src/ssh/known_hosts.rs#L66-L98)：
   - 新增 `trust_if_absent_or_same(&self, host: &str, port: u16, openssh_key: &str) -> Result<()>`：在 `write_lock` 临界区内若发现同 `host:port` 已被并发写入不同公钥，返回错误而非静默覆盖；
   - `read_all` 中若命中目标 `host_pattern` 的行公钥格式损坏无法解析，返回明确解析错误而非静默跳过当成 `Unknown`。
2. 在 [client.rs](file:///home/wwwroot/mica-term-gpui/src/ssh/client.rs#L311)：
   - 公开内部已有的 `connect_authenticated_ssh_handle`（`pub(crate)`）供 `src/sync/git.rs` 直接复用，支持打开无 PTY 二进制通道执行 `git-upload-pack` / `git-receive-pack`（单参数 POSIX 单引号安全转义 `posix_sh_quote(&repo_path)`，30 秒超时保护）。
   - 支持两种主机指纹策略回调：
     - **交互模式**（传入前台 `event_tx`）：遇到 `Unknown` 发送 `SshSessionEvent::HostKeyPrompt` 弹出确认框，用户点击确认后调用 `trust_if_absent_or_same` 落盘；取消则中止；
     - **后台静默模式**（无前台窗口）：遇到 `Unknown` 立即返回 `SyncError::UntrustedSshHost`；
     - 两种模式遇到 `Changed` 均立即硬阻断返回 `SyncError::AuthFailed` 并展示新旧指纹对比。

### 2.2 私有仓库门禁 `require_private()`（`src/sync/git.rs`）
1. **平台认证 API 校验（HTTPS 模式及填了可选 API 令牌的 SSH 模式）**：
   - `GitHub`：`GET https://api.github.com/repos/{repo_full_path}`（非 `github.com` 域名走 `{web_base}/api/v3/repos/{repo_full_path}`），头 `Authorization: Bearer <token>`、`Accept: application/vnd.github+json`、`User-Agent: mica-term-gpui/0.2` $\rightarrow$ 解析 JSON，要求 `private == true` 且 `visibility`（若存在）等于 `"private"`；否则返回 `Err(SyncError::RepositoryNotPrivate { visibility })`；
   - `GitLab`：`GET {web_base}/api/v4/projects/{encode_component(&repo_full_path)}`，头 `PRIVATE-TOKEN: <token>` $\rightarrow$ 要求 `visibility == "private"`（`public` 与 `internal` 均报 `RepositoryNotPrivate`；若返回 `403` 且响应含 `insufficient_scope`，报 `SyncError::AuthFailed("GitLab 访问令牌缺少 read_api 权限，请同时勾选 read_api 与 write_repository")`）；
   - `Gitee`：`GET {web_base}/api/v5/repos/{repo_full_path}`，头 `Authorization: Bearer <token>` $\rightarrow$ 要求 `private == true && !public && !internal`。
2. **未认证公开暴露反向探针（纯 SSH Deploy Key 模式与 `GenericGit` 模式）**：
   - 对可推导的 `web_base` 发起**不带 `Authorization` 头**的探测（托管平台先探公开 REST API，再探 `GET {clone_https}/info/refs?service=git-upload-pack`）：
     - 若公开 API 返回 `200 OK` 且非私有，或匿名 `git-upload-pack` 返回 `200 OK` 且含有效 Git 引用/服务头 $\rightarrow$ **100% 确认为公开可匿名读取仓库，立即返回 `Err(SyncError::RepositoryNotPrivate { visibility: "public".into() })`**！
     - `GenericGit` HTTPS 模式下额外确保匿名请求返回 `401/403`（证明服务端强制鉴权）。

### 2.3 `GitBackend` 拉取、浅缓存与原子推送（`src/sync/git.rs`）
- 本地浅缓存路径：`<sync_dir>/git_cache/<sha256(normalized_target)>.bin`（仅存当前浅层 `tip_oid`、分支名及对应提交的 Git Tree 与加密快照 Blob，体积仅数百 KB，其中的快照本身已是 `XChaCha20-Poly1305` 密文）；
- **拉取流程 `fetch_pinned_tree(&self) -> Result<PinnedGitTree, SyncError>`**：
  1. 发现引用（拒绝 `object-format=sha256`），解析目标分支 `refs/heads/<branch>` 及其当前 `Option<GitOid>`；
  2. 若 `tip_oid == None`（全新空仓库），返回空树视图；
  3. 若 `tip_oid == cached.tip_oid`，直接返回已校验的本地缓存树视图（**0 字节 Pack 传输**）；
  4. 否则协商拉取（有前代缓存且代数未超限时发 `shallow <prev> + have <prev>` 增量拉取；冷启动发 `deepen 1`），解包校验后原子更新本地浅缓存并返回 `PinnedGitTree`。
- **推送流程 `push_atomic_commit(...)`**：
  1. **发包前第一行强制调用 `self.require_private().await?`**（若中途变公开，0 字节 Pack 发出即熔断）；
  2. 基于 `base_tree` 应用本次暂存的新快照、新 `manifest.json` 及 `removed_paths` 删除项，生成新 Tree 与 Commit（父提交设为观测到的 `old_tip_oid`，空仓首提无父提交），打包最小 `PACK v2`；
  3. 通过 `git-receive-pack` 发送 `<old_oid_or_40_zeros> <new_oid> refs/heads/<branch>\0report-status side-band-64k quiet` + `0000` + `pack`；
  4. 解析 `report-status`：
     - `unpack ok` 且 `ok refs/heads/<branch>` $\rightarrow$ 更新本地浅缓存 `tip_oid = new_oid`，返回成功；
     - `ng` 含 `non-fast-forward` / `fetch first` / `stale info` $\rightarrow$ 返回 `Err(SyncError::PreconditionFailed)`；
     - `ng` 含 `protected branch` / `GH006` / `hook declined` $\rightarrow$ 返回明确 `SyncError::Storage` 中文指引（提示分支受保护，建议填写独立同步分支如 `mica-sync`）；
     - 传输中断时先重新发现引用对账 `remote_oid == new_oid`，防丢包重复提交。

---

## Stage 3：`PublishView` 接入 `backend.rs` 与 `engine.rs`

### 3.1 统一对象存储与 Git 事务提交边界（[src/sync/backend.rs](file:///home/wwwroot/mica-term-gpui/src/sync/backend.rs)）
1. 将原 `WebDav(WebDavBackend)` 与 `S3(S3Backend)` 归入内部 `ObjectBackend`，顶层定义为：
   ```rust
   pub enum SyncRemoteClient {
       Objects(ObjectBackend),
       Git(GitBackend),
   }
   ```
2. 抽取操作级视图 `PublishView<'a>` 与共享淘汰计算 `retention_paths(...)`：
   - **WebDAV / S3 路径**：`stage_snapshot` 保持原有立即上传行为，维持无锁并发兄弟快照扫描与事后 `prune_snapshots` 100% 不变；
   - **Git 路径**：
     - `stage_snapshot` 将封包后的 `Snapshot` 写入 `PublishView::Git` 的内存暂存表（使同一轮内的 `CommitGraph` 与 `merge_branches` 可透明读取）；
     - 在写入 `manifest` 时，先调用共享 `retention_paths` 计算待清理旧快照列表，再一次性调用 `GitBackend::push_atomic_commit` 将「暂存快照 + 签名 `manifest.json` + 删除超期快照」作为 **1 个快进 Git Commit** 原子发布；
     - 若返回 `SyncError::PreconditionFailed`（另一台设备并发推进了分支）：在 `MAX_RETRIES` 预算内增量拉取远端新 `tip_oid`：
       - 若远端仅修改了无关文件（如 `README.md`）而 `manifest.json` 未变，直接在新树上复用已封包快照重推；
       - 若远端推进了加密金库，验签打开远端新 Head，复用 `merge_branches` / `merge_vault_payloads` 与公共祖先做内存三路合并，生成以双方 Mica `commit_id` 为父节点的新快照，在单次 Git Commit 中连同所需的父快照包一并快进提交！

### 3.2 历史时间线单次锁定树读取与分支绑定写回（[src/sync/engine.rs](file:///home/wwwroot/mica-term-gpui/src/sync/engine.rs)）
1. `load_snapshot_timeline` 在 `SyncRemoteClient::Git` 下先获取一次 `PinnedGitTree`，遍历预览历史快照直接从该锁定树内存中读取解密，**30 个历史快照仅触发 1 次网络交互**；且传输层/Pack 损坏错误直接上抛，不混入单文件旧密钥置灰逻辑。
2. `setup_or_pair_vault` 首次配对成功返回 `bound: SyncConfig` 时，若 `config.provider.is_git()` 且原 `git_branch` 为空，自动填入本次实际解析锁定的分支名（如 `"main"` 或 `"master"`）一并持久化。

---

## Stage 4：`SyncSettingsView` UI 扩展、全链路测试与打包测体

### 4.1 `SyncSettingsView` 与同步专用 SSH 密钥弹窗（[src/ui/modals.rs](file:///home/wwwroot/mica-term-gpui/src/ui/modals.rs) & [src/ui/workspace.rs](file:///home/wwwroot/mica-term-gpui/src/ui/workspace.rs)）
1. **预设按钮行扩展**：在 `presets` 数组追加 `GitHub, GitLab, Gitee, GenericGit`（ID 为 `("sync-provider", 6..=9)`，保持 `0..=5` 完全不变）。
2. **拆分非敏感配置读取与密钥读取**：
   - 将原 `values(&self, ws, cx)` 拆分为 `draft_config(&self, ws, cx) -> SyncConfig` 与 `draft_secret(&self, cx) -> SyncBackendSecret`；`desired_password_placeholder` 仅调用 `draft_config`，消除每次按键对 SSH 私钥大字符串的冗余克隆。
3. **Git 专属表单区（按 `draft_provider.is_git()` 动态展示）**：
   - 复用 `endpoint` 输入框作为「Git 仓库克隆地址」，下方附两个轻量格式辅助按钮（切换 `https://...` / `git@...` 模板时智能转换同仓库地址）；
   - 新增持久 `branch: Entity<InputState>`（「同步分支（选填，留空自动识别默认分支）」），复用 `prefix` 输入框作为「仓库内子目录（选填，留空存根目录）」；
   - 当克隆地址解析为 **HTTPS** 时：展示 `user`（GitHub/GitLab 提示可留空自动补全，Gitee 提示必填个人空间地址名）+ `secret`（「个人访问令牌 PAT」）；
   - 当克隆地址解析为 **SSH** 时：展示当前同步专用 SSH 密钥指纹摘要（通过 `ssh::keys::inspect_private_key` 实时校验计算）及 3 个紧凑操作按钮：
     - `[粘贴/导入私钥…]`：打开轻量模态框支持粘贴 PEM 或通过文件选择器读取本机私钥文件及口令；
     - `[一键生成同步专用密钥]`：调用 `generate_ssh_keypair(SshKeyAlgorithm::Ed25519, "mica-term-git-sync", None)` 直接写入同步草稿，并自动复制公钥；
     - `[复制公钥]`：一键将对应的 `ssh-ed25519 ...` 公钥复制到剪贴板，并在下方按预设显示精准指引（GitHub/GitLab 指引配置可写 Deploy Key；Gitee 明确提示需配个人账户 SSH 公钥）。
4. **前台 SSH 指纹弹窗桥接**：
   - `test_connection` 与 `pair_sync` / 手动 `trigger_sync(true, Some(window), cx)` 传入窗口事件桥接闭包（复用 [workspace.rs](file:///home/wwwroot/mica-term-gpui/src/ui/workspace.rs#L4639-L4667) 的 `open_confirm_dialog` 指纹确认逻辑），后台定时/防抖同步传 `None`（遇未知指纹非阻塞返回 `UntrustedSshHost`）。

### 4.2 自动化验收测试矩阵与发布体积实测
1. **协议与并发集成测试（`src/sync/git_pack.rs`、`src/sync/git.rs`、`src/sync/backend.rs`）**：
   - 真实系统 `git` CLI 互操作测试：临时目录 `git init --bare` 预置 `README.md`、`100755` 脚本、`120000` 软链接与子目录，执行首次配对、多轮快照发布、历史修剪后运行 `git fsck --full`，断言单轮同步只产生 **1 个 Commit**，且无关文件模式与 OID 100% 不变；
   - 双设备并发竞态测试：两台设备基于同一分支同时推送（含单改 `README` 与双改主机密码），验证非快进冲突 100% 自动三路合并收敛、生成 `conflict-guard` 本地加密备份，模拟网络丢包重试不产生重复 Commit；
   - 私有库门禁测试：验证 `public`、`internal`、GitLab 缺 `read_api`、重定向及“配对后中途改为公开仓库”均精确拦截且 **0 字节 Pack 上传**。
2. **GPUI `880×560` 交互回归测试（[tests/settings_ui.rs](file:///home/wwwroot/mica-term-gpui/tests/settings_ui.rs)）**：
   - 验证原有 `0..=5` 预设与新增 `6..=9` Git 预设切换、跨页签往返保焦点与凭据恢复、一键生成部署密钥、未知主机指纹取消与篡改拦截、端到端 Git 同步配对与改密回滚全绿。
3. **全量质量门禁与 Windows 构建体积核验**：
   - 依次通过 `cargo fmt --check`、`cargo clippy --all-targets --locked -- -D warnings`、`cargo test --locked`；
   - 执行 `bash build-win-64.sh --skip-publish`，实测对比集成前后 `mica-term-gpui.exe` 与便携 `.zip` 的精确字节变化并报告结果。
