# Mica Term GPUI（V3 云同步）：源码级分步实施与自动化验收手册（实施篇）

> [!NOTE]
> **使用说明**：本手册与 [09-原因篇](file:///home/wwwroot/mica-term-gpui/docs/09-cloud-sync-root-causes-and-industry-analysis.md)、[10-方案篇](file:///home/wwwroot/mica-term-gpui/docs/10-termius-e2ee-sync-architecture-design.md)、[11-计划篇](file:///home/wwwroot/mica-term-gpui/docs/11-cloud-sync-roadmap-plan.md) 配套，逐阶段落实到具体文件、模块结构、`Cargo.toml` 锁定依赖声明、Rust 数据结构与函数签名、状态流转及测试断言。待您审阅确认后，将严格按本手册执行编码与 AGY × Codex 交叉复审。

---

## 零、模块拓扑与 `Cargo.toml` 锁定依赖声明

### 0.1 新增内聚模块目录结构
在 `src/lib.rs` 注册 `pub mod sync;`，内部按单一职责划分为 8 个紧凑子模块：
```text
src/sync/
 ├── mod.rs          # 模块导出与公共常量
 ├── model.rs        # SyncConfig、ProviderPreset、Manifest、SyncVaultPayload、Tombstone、SyncStatus
 ├── crypto.rs       # Argon2id 派生、HKDF 子密钥、EncryptedSnapshotEnvelope (Gzip + XChaCha20-Poly1305 + HMAC)
 ├── merge.rs        # 纯函数：内置片段归一、无 Base 并集合并、有 Base 三路合并、目录树断环与引用自愈
 ├── local_store.rs  # 本地快照投影提取、原子落盘顺序控制、加密 Base 与 sync_backups 滚动管理
 ├── http_client.rs  # 基于 hyper-rustls (aws-lc-rs + native-certs) 的轻量 HTTPS 客户端与单一 URL 归一化器
 ├── backend.rs      # SyncBackend trait、统一 SyncError 错误分类、远端提交与兄弟快照收敛协议
 ├── webdav.rs       # WebDavBackend (Basic Auth、逐级 MKCOL、GET/PUT/DELETE、PROPFIND 207 roxmltree 解析)
 ├── s3.rs           # S3Backend (AWS4-HMAC-SHA256 签名、Virtual-Hosted / Path-Style、四云预设参数映射)
 └── engine.rs       # 单飞后台同步调度器 (启动拉取、5s 防抖推送、定时轮询、飞行期编辑重合并、历史恢复)
```

### 0.2 `Cargo.toml` 依赖增补（100% 命中 `Cargo.lock` 已有包，零网络下载、零新增 C 库）
```toml
argon2 = { version = "0.6.0", default-features = false, features = ["alloc"] }
base64 = "0.22.1"
bytes = "1.12.2"
flate2 = "1.1.11"
hex = "0.4.3"
hkdf = "0.12.4"
hmac = "0.12.1"
http = "1.5.0"
http-body-util = "0.1.5"
hyper = { version = "1.12.0", features = ["client", "http1", "http2"] }
hyper-rustls = { version = "0.27.10", default-features = false, features = ["http1", "http2", "native-tokio", "tls12", "ring"] }
hyper-util = { version = "0.1.21", features = ["client", "client-legacy", "http1", "http2", "tokio"] }
percent-encoding = "2.3.2"
roxmltree = "0.21.2"
rustls = { version = "0.23.46", default-features = false, features = ["std", "tls12", "ring"] }
rustls-native-certs = "0.8.5"
url = "2.5.9"
```

---

## Stage 1：领域同步投影、E2EE 密码学封包与三路合并引擎

### 1.1 内置初始片段固定 ID 归一（[src/storage/store.rs](file:///home/wwwroot/mica-term-gpui/src/storage/store.rs) & [src/domain/models.rs](file:///home/wwwroot/mica-term-gpui/src/domain/models.rs)）
1. 将 `default_starter_snippets()` 中的 3 条默认片段改为固定确定性 ID：
   - `"builtin-snippet-sys-overview"`（`系统资源概览`）
   - `"builtin-snippet-listen-ports"`（`查看监听端口`）
   - `"builtin-snippet-docker-ps"`（`Docker 容器状态`）
2. 在 `WorkspaceSnapshot` 中增加 `pub snippets_initialized: bool`（当 `KEY_SNIPPETS` 在 `redb` 中存在键时为 `true`，为 `None` 时为 `false`），准确区分「全新未初始化」与「用户主动删空片段 `Some([])`」。
3. 提供纯函数 `canonicalize_legacy_starter_snippets(snippets: &mut Vec<SnippetItem>) -> bool`：升级旧库首次启用同步时，仅当某条随机 UUID 片段的四元组 `(title, group, command, auto_enter)` 与内置默认项逐字完全相等且新固定 ID 尚未存在时，将其 ID 原地归一为对应 `builtin-snippet-*`。

### 1.2 同步配置与加密载荷模型（`src/sync/model.rs`）
```rust
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub enum SyncProviderKind {
    JianguoyunWebDav,
    GenericWebDav,
    TencentCos,
    AliyunOss,
    QiniuKodo,
    GenericS3,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SyncScopeConfig {
    pub hosts: bool,          // 默认 true：主机、分组文件夹及登录密码/内联私钥/代理密码
    pub keychain: bool,       // 默认 true：身份与 SSH 密钥库
    pub snippets: bool,       // 默认 true：命令片段
    pub settings_themes: bool,// 默认 true：白名单外观/终端设置与自定义导入主题文件
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SyncConfig {
    pub enabled: bool,
    pub auto_sync: bool,              // 默认 true：启动拉取 + 5s 本地修改防抖 + 定时轮询
    pub poll_interval_secs: u64,      // 默认 600 (10 分钟)，最小 60
    pub snapshot_retention: usize,    // 默认 30，范围 5..=100
    pub device_id: String,            // 本机首次生成的稳定 UUID
    pub device_name: String,          // 本机可读标识（如 hostname，仅写入加密载荷内）
    pub vault_id: Option<String>,     // 绑定成功后的远端金库 UUID
    pub provider: SyncProviderKind,
    pub endpoint: String,
    pub region: String,
    pub bucket: String,
    pub remote_prefix: String,        // 默认 "MicaTerm"
    pub path_style: bool,             // S3 Path-Style 开关（COS/OSS/Kodo 预设默认 false）
    pub scopes: SyncScopeConfig,
}
```
- **原子记录包装 `SyncedRecord<T>`**：
  ```rust
  #[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
  pub struct SyncedRecord<T> {
      pub id: String,
      pub updated_at_ms: i64,
      pub updated_by: String, // device_id
      pub value: T,
  }
  ```
  - `HostRecord`：打包 `{ parent_id, name, kind_without_ui_expanded, secrets: SecretPayload }`（主机折叠态 `expanded` 留在本地 `HostTree`，合并落盘时保留本机已有文件夹的 `expanded` 值，新同步来的文件夹默认 `true`）；
  - `KeychainRecord`：打包 `{ entry: KeychainEntry, secrets: SecretPayload }`；
  - `CustomThemeBlob`：`{ file_name: String, content_utf8: String }`；
  - `SyncableSettings`：包含深浅模式、主题 ID、字体族、回滚行数、SFTP 跟随、语义/代码高亮、鼠标双击/右键动作，以及按平台隔离的快捷键覆盖表 `{ windows_linux_overrides, macos_overrides }`。

### 1.3 加密封包与 `manifest.json` 校验（`src/sync/crypto.rs`）
1. **`KdfParams`**：`{ salt_b64: String, m_cost_kib: u32 (65536), t_cost: u32 (3), p_cost: u32 (4) }`，解密前强制检查 `m_cost_kib <= 262_144 && t_cost <= 10 && p_cost <= 16`。
2. **`DerivedSyncKeys`（`ZeroizeOnDrop`）**：
   - `derive_from_password(password: &str, kdf: &KdfParams) -> Result<MasterSyncKey>`（`argon2::Argon2::new(Algorithm::Argon2id, Version::V0x13, params).hash_password_into`）；
   - `expand_subkeys(master: &MasterSyncKey, vault_id: &str) -> SyncSubkeys`（派生 `vault_aead_key`、`manifest_mac_key`、`key_verifier`）。
3. **单一快照二进制信封 `EncryptedSnapshotEnvelope`**：
   - 头部魔数 `b"MICASYNC\x01"` (9B) + `24B XNonce` + `XChaCha20Poly1305` 密文（明文为 `flate2::write::GzEncoder` 压缩后的 `SyncSnapshotBundle` JSON，AAD 绑定 `format!("mica-sync/v1/{vault_id}/{commit_id}")`）；
   - 解密时先验 AEAD Tag（篡改立报 `SyncError::CorruptedSnapshot`），通过后再用 `GzDecoder` 配合 `.take(32 * 1024 * 1024)` 解压反序列化。
4. **`RemoteManifest`（`manifest.json`）**：
   - 字段：`schema_version: 1`、`vault_id`、`kdf: KdfParams`、`key_verifier_b64`、`head_revision: u64`、`head_commit_id`、`head_snapshot_key`、`head_sha256_hex`、`recent_commits: Vec<String>`、`mac_b64`（使用 `manifest_mac_key` 对除 `mac_b64` 外的规范化字段计算 HMAC-SHA256）。
   - 验证顺序：先常量时间比对 `key_verifier`（失败报 `SyncError::InvalidMasterPassword`），再验 `mac_b64`（失败报 `SyncError::ManifestTampered`）。

### 1.4 确定性合并纯函数与树自愈（`src/sync/merge.rs`）
- **统一入口**：
  ```rust
  pub fn merge_vault_payloads(
      base: Option<&SyncVaultPayload>,
      local: &SyncVaultPayload,
      remote: &SyncVaultPayload,
      scopes: &SyncScopeConfig,
      now_ms: i64,
  ) -> MergeOutcome
  ```
  `MergeOutcome` 返回：`{ merged: SyncVaultPayload, local_changed_vs_remote: bool, remote_changed_vs_local: bool, overwrote_unpushed_local: bool, summary: MergeSummary }`。
- **核心规则**：
  1. **`base == None`（首次配对）**：
     - 若 `local.is_effectively_clean_install()` $\rightarrow$ 直接采用 `remote`，`local_changed_vs_remote = false`（只拉不推）；
     - 否则对每类实体集合执行 ID 并集：仅一方存在的存活项若另一方墓碑时间戳更新则删除，否则保留；双方同 ID 异内容时，保留较新一方，若为主机或片段且核心连接/命令不同，将另一方追加为新 UUID 副本 `"{name} (同步副本)"`，`overwrote_unpushed_local = true`。
  2. **`base == Some(b)`（日常三路合并）**：
     - 对所有出现在 `b ∪ local ∪ remote`（含各自墓碑）中的 `id` 逐一计算当前状态 `State ∈ { Alive(Record), Deleted(Tombstone), Absent }`：
       - `local_state == remote_state` $\rightarrow$ 保持一致；
       - `local_state == base_state` $\rightarrow$ 采纳 `remote_state`；
       - `remote_state == base_state` $\rightarrow$ 采纳 `local_state`；
       - 双边均相对 `base_state` 发生变化且不相等 $\rightarrow$ 比较双方的 `(effective_timestamp_ms, device_id)` 选出胜者，同时若 `local_state != winner` 标记 `overwrote_unpushed_local = true`。
  3. **树与引用自愈 `heal_merged_payload(&mut SyncVaultPayload)`**：
     - 检查所有 `HostRecord` 的 `parent_id`：若指向不存在的节点或非 `Folder` 节点，重置为 `None`；
     - 对文件夹父指针图执行拓扑环检测：若存在环（如双端互移 `F1 <-> F2`），将环上字典序最小节点的 `parent_id` 重置为 `None`；
     - 检查 `KeychainEntry` 的 `key_id`：若指向不存在或非 `SshKey` 类型的条目，将 `key_id` 置 `None`（与现有 `delete_keychain` 行为严格一致）。

---

## Stage 2：本地原子持久化、凭据库修复与加密保护快照

### 2.1 修复 `FallbackCredentialStore` 与建钥互斥（[src/domain/credentials.rs](file:///home/wwwroot/mica-term-gpui/src/domain/credentials.rs)）
1. 在 `EncryptedFileCredentialStore::master_key` 中，全程持有 `let mut guard = self.cached_key.lock();` 完成「读取 `.vault_master_key` $\rightarrow$ 若文件存在但长度异常则明确报错（绝不重新生成覆盖旧钥匙！） $\rightarrow$ 若不存在则写临时文件 `0600` 并原子 `rename`」。
2. 在 `FallbackCredentialStore::get_raw` 中，调整读取优先级为：`cache` $\rightarrow$ **`fallback`（本地 XChaCha20-Poly1305 权威库）** $\rightarrow$ `primary`（仅当旧条目尚未落入 `fallback` 时兜底读取并回填 `fallback`），彻底消除 Windows Keyring 2560B 截断或残留导致的重启读回旧密码 Bug。
3. 在 `FallbackCredentialStore::delete` 中，先确保 `fallback.delete(key)?` 成功，再尽力清理 `primary`。

### 2.2 `WorkspaceStore` 单事务批量提交与本地同步元数据（[src/storage/store.rs](file:///home/wwwroot/mica-term-gpui/src/storage/store.rs)）
1. 在 `KV_TABLE` 新增两个键（均不含任何明文密码/私钥）：
   - `KEY_SYNC_CONFIG = "sync_config_v1"`（保存 `SyncConfig`）；
   - `KEY_SYNC_META = "sync_meta_v1"`（保存 `LocalSyncMeta`：`last_commit_id`、`last_revision`、每实体的 `(updated_at_ms, updated_by, digest_hex)` 与本地待传 `tombstones`）。
2. 在 `AppPaths`（`store.rs:26`）新增：
   - `pub sync_dir: PathBuf`（`<root_dir>/sync`，存放加密基准 `base_snapshot.mica.enc`）；
   - `pub sync_backups_dir: PathBuf`（`<root_dir>/sync_backups`，存放本机 `pre-first-sync-*.mica.enc` 与 `conflict-guard-*.mica.enc`，保留最近 20 份）。
3. 新增 `WorkspaceStore::commit_workspace_batch(&self, batch: WorkspaceWriteBatch) -> Result<()>`：在**同一个 `db.begin_write()?` 事务**内一次性更新涉及的 `hosts`、`keychain`、`snippets`、`settings`、`sync_config`、`sync_meta` 并 `commit()`。

### 2.3 确定性无锁落盘顺序（`src/sync/local_store.rs`）
应用合并结果 `apply_merged_to_local` 严格按以下 4 步执行：
1. 若 `is_first_sync_merge || outcome.overwrote_unpushed_local`，先将合并前本机完整载荷加密写入 `sync_backups/<kind>-<timestamp>.mica.enc`（临时文件 + `rename`）；
2. 写入所有新增/变更的自定义主题文件（临时文件 + `rename`，拒绝含 `/`、`\`、`..` 的非法文件名并做大小写不敏感碰撞检查）及新增/变更的 `CredentialStore::put_payload`；
3. 调用 `store.commit_workspace_batch(...)` 在单笔 `redb` 写事务内原子提交全部元数据，并将最新确认的远端快照密文原子 `rename` 到 `sync/base_snapshot.mica.enc`；
4. 最后删除本次被移除的 `CredentialStore` 键与被删除的自定义主题文件。

---

## Stage 3：WebDAV & S3 SigV4 统一传输后端与四云预设

### 3.1 HTTPS 客户端与 URL 单一归一化器（`src/sync/http_client.rs`）
1. 使用 `rustls::ClientConfig` 加载 `rustls_native_certs::load_native_certs()`，构建全局可复用的 `hyper_util::client::legacy::Client`，设置连接超时 `10s`、单次请求超时 `30s`。
2. 实现 `NormalizedEndpoint` 纯函数（单一事实源）：
   - 对腾讯云 COS / 阿里云 OSS / 七牛云 Kodo 预设自动补全标准 HTTPS 域名，若用户输入的 `endpoint` Host 前缀已包含 `{bucket}.`，自动识别剥离，防止双重拼接；
   - 统一负责 RFC 3986 路径分段编码（正确处理中文目录名、空格与特殊符号），确保 SigV4 Canonical URI 与实际发出的 HTTP Request URI 字节级 100% 一致。

### 3.2 `WebDavBackend` 与 `S3Backend`（`src/sync/webdav.rs` & `src/sync/s3.rs`）
- **`WebDavBackend`**：
  - `ensure_ready()`：对 `remote_prefix`（如 `MicaTerm`、`MicaTerm/snapshots`）逐级发送 `MKCOL`，将 `201 Created`、`405 Method Not Allowed`、`301/302`（目录已存在）视为成功；对 `401` 且域名含 `jianguoyun.com` 附加“请使用坚果云第三方应用密码”提示；
  - `list_objects()`：发送 `PROPFIND`（`Depth: 1`），用 `roxmltree::Document::parse` 解析 `<d:response>`，逐条检查子项 `<d:status>` 为 `200` 后提取文件名、大小与 `getetag`。
- **`S3Backend`**：
  - 纯 Rust 实现 `sign_s3_v4`（`AWS4-HMAC-SHA256`）：计算 `x-amz-content-sha256`（Payload SHA-256 十六进制）、`x-amz-date`，规范化 Header（`host`、`x-amz-content-sha256`、`x-amz-date` 及可选条件头 `if-match` / `if-none-match`），绝不附加非标 `x-amz-checksum-*` 头；
  - `list_objects()`：调用 `GET ?list-type=2&prefix=...`（处理 `<IsTruncated>true</IsTruncated>` 与 `NextContinuationToken` 分页）。

### 3.3 远端发布与无锁分支收敛（`src/sync/backend.rs`）
执行 Push 发布新提交 `C_new` 时：
1. 先 `PUT snapshots/<ts>-r<rev>-<commit_id>.mica.enc`（幂等唯一键）；
2. 列举 `snapshots/`，检查是否存在既不在当前已知 `recent_commits` 祖先链中、又不是 `C_new` 的其他设备并发快照 `C_sibling`：
   - 若存在 `C_sibling`：下载解密 `C_sibling`，与当前载荷再次调用 `merge_vault_payloads` 产出合并提交 `C_merged`（`parents` 同时纳入双方 `commit_id`）并上传；
3. 更新 `manifest.json`（若上次读取 `manifest` 拿到了强 `ETag` 且非已知不支持条件覆盖的端点，携带 `If-Match`；若返回 `412/409` 则自动回到第 2 步重读收敛，最多重试 3 次）。

---

## Stage 4：单飞调度器、运行时热刷新与 GPUI 云同步交互

### 4.1 后台单飞同步引擎与飞行期竞态闭环（`src/sync/engine.rs` & [src/ui/workspace.rs](file:///home/wwwroot/mica-term-gpui/src/ui/workspace.rs)）
1. **统一本地资产提交钩子**：
   - 在 `MicaWorkspace` 增加 `local_mutation_seq: u64` 与 `sync_controller: Entity<SyncController>`；
   - 将 `save_host_node`、`clone_host`、`delete_host_node`、`confirm_delete_multiple_hosts`、`deploy_public_key_to_hosts`（当 `switch_host_auth == true` 时）、`save_keychain`、`delete_keychain`、`save_snippet`、`delete_snippet`、可同步偏好修改与自定义主题导入/删除统一走 `record_syncable_mutation(cx)`：递增 `local_mutation_seq`，更新对应实体的 `updated_at_ms`，并在 `auto_sync == true` 时重置 `5s` 防抖计时器；
   - `toggle_folder`（目录折叠）与 `push_recent_host` **不调用** `record_syncable_mutation`。
2. **网络飞行期并发编辑保护**：
   - 同步任务在 UI 线程采样起始状态 `(L0, seq_0)` 后交由 `tokio_handle` 在后台线程完成网络拉取、解密、KDF 与上传；
   - 后台完成后回到 GPUI 窗口上下文：
     - 若 `self.local_mutation_seq == seq_0`：直接将 `merged` 应用至内存与本地存储；
     - 若 `self.local_mutation_seq > seq_0`（网络传输期间用户又改了资产）：采样当前最新内存态 `L_now`，以 `L0` 为基准在内存执行 `<1ms` 的 `merge_vault_payloads(Some(&L0), &L_now, &remote_confirmed)`，更新内存与本地存储，并自动触发下一轮 `5s` 防抖推送，**确保飞行期内的任何新建/改密 100% 保留**！
3. **运行时无损热刷新细节**：
   - **自定义主题热刷新**：先落盘 `themes/` 文件并调用 `ThemeRegistry::global().reload(&self.paths.themes_dir)`，再执行 `reconcile_settings` 与 `apply_workspace_theme`，最后同步刷新所有已打开终端面板的配色方案；
   - **SSH 会话重连刷新（[src/terminal/session.rs](file:///home/wwwroot/mica-term-gpui/src/terminal/session.rs) & `terminal_view.rs`）**：同步落盘绝不断开已连接会话；为 `TerminalSessionEntity` 增加 `update_ssh_config(ResolvedSshConfig)`，在触发重连前若 `host_id` 存在，先从最新 `MicaWorkspace` 重新解析 `ResolvedSshConfig`，使新同步的密码/密钥在重连时立即生效；
   - **编辑弹窗防覆盖检查（[src/ui/modals.rs](file:///home/wwwroot/mica-term-gpui/src/ui/modals.rs)）**：`open_ssh_host_modal`、`open_keychain_modal`、`open_snippet_modal` 记录打开时的实体摘要；若保存时检测到该实体已被后台同步改动或删除，弹窗内提示确认后再覆盖保存。

### 4.2 GPUI 界面接入点（零顶栏膨胀）
1. **顶栏 `[⋯]` 工作区菜单（`src/ui/workspace.rs:5199`）**：
   - 新增菜单项 `立即云同步`（仅当 `sync_config.enabled` 时显示，附上次同步简短状态）与 `数据云同步设置…`（调用 `open_settings_modal_at(..., SettingsTab::Sync, ...)`）。
2. **资产库状态胶囊（`src/ui/vault_view.rs:2583`）**：
   - 在搜索框右侧操作栏、`vault-open-local-btn` 左侧放置紧凑按钮 `vault-sync-status-btn`：展示 `未开启同步` / `同步中…` / `已同步` / `同步需处理` 四态微标，单击在已启用时支持快捷同步或直达同步设置页；
   - 在 `open_ssh_host_modal` 的「私钥文件 (`PrivateKeyPath`)」标签页下增加一键辅助按钮 **`[读取并存入同步密钥库]`**，方便用户将本机路径私钥转为可跨机端到端加密同步的密钥库凭据。
3. **偏好设置 `SettingsTab::Sync`（`src/ui/modals.rs:3420`）**：
   - 左侧导航栏增加第 4 项 `(SettingsTab::Sync, "数据云同步", LucideIcon::Cloud)`；
   - 右侧分四组卡片渲染：① **同步状态与快捷操作**（立即同步、修改主密码、断开设备）；② **存储后端配置**（坚果云 / 通用 WebDAV / 腾讯云 COS / 阿里云 OSS / 七牛云 Kodo / 通用 S3 预设切换、Endpoint/Bucket/目录输入、`[测试连接]` 与首次绑定预览提示）；③ **同步策略与范围勾选**（自动同步开关、4 类资产范围勾选）；④ **时间节点历史快照列表**（展示云端 `snapshots/` 与本机 `sync_backups/` 时间线，每行提供 `[合并找回缺失项]` 与带变更数量确认框的 `[完整回滚到此节点…]`）。

---

## 五、全阶段自动化测试与跨平台构建验收清单

1. **核心单元与集成测试（`cargo test --locked`）**：
   - `sync::crypto::tests`：Argon2id 派生一致性、正确密码往返、错误主密码返回 `InvalidMasterPassword`、密文翻转 1 bit 返回 `CorruptedSnapshot`、Manifest 篡改返回 `ManifestTampered`、超限解压拦截；
   - `sync::merge::tests`：
     - 用例 1：新设备空库（含默认 3 条初始片段）接入有数据云端 $\rightarrow$ 纯拉取，片段仍为 3 条不翻倍；
     - 用例 2：老设备 A（主机 A + 分组 P）与老设备 B（主机 B + 密钥 K）首次无 Base 合并 $\rightarrow$ 精确合出 `{主机 A, 主机 B, 分组 P, 密钥 K}`；
     - 用例 3：日常有 Base 三路合并（设备 B 系统时钟慢 10 分钟但单边修改了主机 IP） $\rightarrow$ 设备 B 的单边修改 100% 胜出不被旧时间戳回滚；
     - 用例 4：双端离线同改同一主机密码 $\rightarrow$ LWW 确定性收敛且标记 `overwrote_unpushed_local == true` 触发本机保护快照；
     - 用例 5：一端删分组文件夹、另一端往该文件夹新增子主机 + 双端互移文件夹成环 $\rightarrow$ 新增主机自动挂回根目录不丢失、环路自动断开；
   - `sync::s3::tests` & `sync::webdav::tests`：AWS SigV4 官方标准向量断言、COS/OSS/Kodo 桶域名防重归一化断言、坚果云 207 多状态 XML 解析断言、本地回环 HTTP Mock Server 双客户端忽略 `If-Match` 同秒并发推送无丢包合并测试；
   - `tests/settings_ui.rs`：新增 `SettingsTab::Sync` 在 `880×560` 最小窗口尺寸下的完整渲染无溢出测试，并保持既有顶栏零跳动与焦点测试 100% 通过。
2. **依赖纯净度与 Windows 交叉编译验收**：
   - 运行 `cargo tree --locked -d` 核验无意外重复引入重型网络/密码栈；
   - 运行 `bash build-win-64.sh --skip-publish` 验证 `x86_64-pc-windows-msvc` Release 交叉编译与打包一次通过。
