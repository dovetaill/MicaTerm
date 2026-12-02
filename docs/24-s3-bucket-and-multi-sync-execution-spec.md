# Mica Term GPUI（V5 对象存储自动建桶与多同步源管理）：源码级分步实施与自动化验收手册（实施篇）

> [!NOTE]
> **使用说明**：本手册与 [21-原因篇](file:///home/wwwroot/mica-term-gpui/docs/21-s3-bucket-and-multi-sync-root-causes.md)、[22-方案篇](file:///home/wwwroot/mica-term-gpui/docs/22-s3-bucket-and-multi-sync-architecture-design.md)、[23-计划篇](file:///home/wwwroot/mica-term-gpui/docs/23-s3-bucket-and-multi-sync-roadmap-plan.md) 配套，逐阶段落实到具体文件路径、Rust 数据结构与函数签名、线上报文规范、固定签名测试向量及回归测试断言。待您审阅批准后严格按本手册执行。

---

## Stage 1：S3 桶级 URI 规范化、`CreateBucket` 签名原语与错误拆分

### 1.1 错误模型与预设键标识扩展（[src/sync/model.rs](file:///home/wwwroot/mica-term-gpui/src/sync/model.rs)）
1. **为 `SyncProviderKind` 增加稳定存储键标识 `storage_key(self) -> &'static str`**（用于凭据分槽与档案索引，不依赖可变中文显示名）：
   ```rust
   impl SyncProviderKind {
       pub const ALL: [Self; 10] = [
           Self::JianguoyunWebDav,
           Self::GenericWebDav,
           Self::TencentCos,
           Self::AliyunOss,
           Self::QiniuKodo,
           Self::GenericS3,
           Self::GitHub,
           Self::GitLab,
           Self::Gitee,
           Self::GenericGit,
       ];

       pub fn storage_key(self) -> &'static str {
           match self {
               Self::JianguoyunWebDav => "jianguoyun_webdav",
               Self::GenericWebDav => "generic_webdav",
               Self::TencentCos => "tencent_cos",
               Self::AliyunOss => "aliyun_oss",
               Self::QiniuKodo => "qiniu_kodo",
               Self::GenericS3 => "generic_s3",
               Self::GitHub => "github",
               Self::GitLab => "gitlab",
               Self::Gitee => "gitee",
               Self::GenericGit => "generic_git",
           }
       }
   }
   ```
2. **在 `SyncError` 中新增 `BucketNotFound(String)` 变体**：
   ```rust
   pub enum SyncError {
       // ... 保持既有变体不变 ...
       BucketNotFound(String),
       NotFound(String),
       Network(String),
       Storage(String),
   }
   ```
   `Display` 实现：
   - `Self::BucketNotFound(msg) => write!(f, "未找到远端存储桶：{msg}")`（与 `Self::NotFound` 的 `"未找到远端同步对象：{msg}"` 明确区分）。

### 1.2 桶级 URI 精确构造与 S3 错误单点解析（[src/sync/http_client.rs](file:///home/wwwroot/mica-term-gpui/src/sync/http_client.rs)）
1. **在 `NormalizedSyncTarget` 中保留 `pub provider: SyncProviderKind` 与 `pub bucket: String`**，并修正 `bucket_uri` 与 `uri` 的路径拼接：
   - 抽出查询串追加纯辅助函数 `append_sorted_query(mut value: String, query: &[(&str, &str)]) -> Result<Uri, SyncError>`；
   - `object_uri` / 非空 `key` 继续拼接 `format!("{}/{}", self.base, encode_uri_path_segments(&segments))`；
   - **`bucket_uri(&self, query: &[(&str, &str)])`**：直接基于 `self.base` 构造（当 `self.base` 为 Virtual-Hosted 根域名如 `"https://examplebucket.s3.amazonaws.com"` 且无路径段时补 `"/"`；当 `self.base` 已含路径段如 `"https://s3.stored.cloud/my-first-bucket"` 或 `"https://nas.example.com/s3/my-first-bucket"` 时**不追加尾斜杠**），再拼入排序后的 `query`：
     - Path-Style 无查询：`https://s3.stored.cloud/my-first-bucket`（`uri.path() == "/my-first-bucket"`）；
     - Path-Style 列举：`https://s3.stored.cloud/my-first-bucket?list-type=2&max-keys=1&prefix=...`；
     - Virtual-Hosted 无查询/列举：`https://examplebucket.s3.amazonaws.com/` 与 `https://examplebucket.s3.amazonaws.com/?max-keys=2&prefix=J`（与现有 AWS 官方测试向量 100% 一致）。
2. **扩展 `HttpFailure` 与 `HttpResponse::require`（唯一错误分类入口）**：
   ```rust
   pub(super) enum HttpFailure {
       MissingObject(String),
       BucketAlreadyOwnedByYou,
       UnsupportedCondition(String),
       Other(SyncError),
   }
   ```
   在 `HttpResponse::require` 的 S3 分支中精确匹配：
   - `(404, "NoSuchBucket") | (_, "NoSuchBucket") => SyncError::BucketNotFound(message)`；
   - `(409, "BucketAlreadyOwnedByYou") | (_, "BucketAlreadyOwnedByYou") => return Err(HttpFailure::BucketAlreadyOwnedByYou)`；
   - `(409, "BucketAlreadyExists") | (_, "BucketAlreadyExists") => SyncError::Storage(format!("该存储桶名称已被其他账号占用（对象存储桶名全局唯一），请更换更具唯一性的名称：{message}"))`；
   - `(404, "" | "NoSuchKey" | "NotFound") => return Err(HttpFailure::MissingObject(message))`（仅对象 GET/DELETE 消费为 `None` / 已删除；`list` 遇到裸 `404` 仍转为 `SyncError::NotFound` 报错，绝不误触发建桶）。

### 1.3 `S3Backend::create_bucket` 签名与地域 XML 构造（[src/sync/s3.rs](file:///home/wwwroot/mica-term-gpui/src/sync/s3.rs) & [backend.rs](file:///home/wwwroot/mica-term-gpui/src/sync/backend.rs)）
1. **扩展 `sign_s3_v4_request` 支持额外签名头 `extra_headers: &[(HeaderName, HeaderValue)]`**：
   - 将 `extra_headers` 在排序与生成 `CanonicalHeaders` / `SignedHeaders` **之前**合入 `headers`（常规读写传 `&[]`，零行为变化）。
2. **实现 `create_bucket_payload(target: &NormalizedSyncTarget) -> (Bytes, Vec<(HeaderName, HeaderValue)>)`**：
   - 当 `matches!(target.provider, SyncProviderKind::GenericS3 | SyncProviderKind::QiniuKodo)` 且 `!target.region.is_empty()` 且 `!target.region.eq_ignore_ascii_case("us-east-1")` 且 `!target.region.eq_ignore_ascii_case("auto")` 时：
     - 对 `target.region` 执行最小 XML 文本转义（`&`, `<`, `>`, `"`, `'`）；
     - 构造 Body：
       ```xml
       <CreateBucketConfiguration xmlns="http://s3.amazonaws.com/doc/2006-03-01/"><LocationConstraint>{escaped_region}</LocationConstraint></CreateBucketConfiguration>
       ```
     - 返回 `(Bytes::from(xml), vec![(header::CONTENT_TYPE, HeaderValue::from_static("application/xml"))])`；
   - 其余情况（`GenericS3` 的 `us-east-1` / `auto`，以及虚拟主机地域端点的 `TencentCos` / `AliyunOss`）：返回 `(Bytes::new(), Vec::new())`。
3. **实现 `S3Backend::create_bucket(&self) -> Result<(), SyncError>`**：
   - 发送签名 `Method::PUT`（`object = None`, `query = &[]`, `condition = &PutCondition::Any`）；
   - 调用 `response.require(&self.target, &[StatusCode::OK, StatusCode::CREATED, StatusCode::NO_CONTENT])`：
     - `Ok(()) | Err(HttpFailure::BucketAlreadyOwnedByYou) => Ok(())`；
     - `Err(HttpFailure::Other(SyncError::AuthFailed(msg))) => Err(SyncError::AuthFailed(format!("存储桶「{}」不存在，且自动创建存储桶被拒绝（请确认密钥具备 CreateBucket 权限，或该桶名未被其他账号占用）：{msg}", self.target.bucket)))`；
     - 其他错误原样转为 `SyncError`（若请求本身因 `SyncError::Network` 超时/断连，先调一次只读 `self.ensure_ready().await` 对账：若返回 `Ok(())` 说明服务端已建桶成功，否则返回原网络错误）。
4. **在 [backend.rs](file:///home/wwwroot/mica-term-gpui/src/sync/backend.rs) 的 `publish_with_kdf`（L1018 附近）补充 `SyncError::BucketNotFound(_)` 早退分支**：与 `NotFound` / `AuthFailed` 一致直接返回，不在桶不存在时尝试无意义的清单回读或清理。

### 1.4 Stage 1 必过单测断言
- **固定签名测试向量**（`src/sync/s3.rs`）：沿用公开测试密钥 `AKIAIOSFODNN7EXAMPLE` 与时间 `2013-05-24T00:00:00Z`，对 `endpoint = "https://s3.stored.cloud"`, `bucket = "my-first-bucket"`, `region = "us-east-1"`, `path_style = true` 计算 `Method::PUT`（`object = None`, 空 Body）：
  - 断言 `signed.uri == "https://s3.stored.cloud/my-first-bucket"`（无尾斜杠）；
  - 断言最终 `Signature` 精确等于 **`15a5da993256ecec52991b2723bed33ef08868c557043d6315bc62cd3a5e941d`**！
- **非 `us-east-1` XML 建桶测试**：验证 `GenericS3`（`eu-west-1`）与 `QiniuKodo`（`cn-east-1`）携带 `content-type: application/xml` 纳入 `SignedHeaders` 且 XML Body 精确匹配；验证 `TencentCos` / `AliyunOss` / `GenericS3(auto)` 发送空 Body。
- **错误分类单测**：更新 `s3.rs:519` 断言 `NoSuchBucket` 映射为 `SyncError::BucketNotFound`；验证 `409 BucketAlreadyOwnedByYou` 幂等通过、`409 BucketAlreadyExists` 返回重名提示、`403 AccessDenied` 返回权限/占用提示。

---

## Stage 2：只读探测反馈、配对按需自动建桶门禁与基线读取修复

### 2.1 探测结果扩展与只读契约（[src/sync/engine.rs](file:///home/wwwroot/mica-term-gpui/src/sync/engine.rs)）
1. **扩展 `RemoteProbeOutcome`**：
   ```rust
   #[derive(Debug, PartialEq, Eq)]
   pub enum RemoteProbeOutcome {
       EmptyReady,
       BucketMissing {
           bucket: String,
       },
       ExistingVault {
           vault_id: String,
           head_revision: u64,
       },
   }
   ```
2. **更新 `probe_remote_target_with_context`**：
   - 调用 `client.ready_view().await`：
     - 若返回 `Err(SyncError::BucketNotFound(_))` 且 `config.provider.is_s3()`：直接返回 `Ok(RemoteProbeOutcome::BucketMissing { bucket: config.bucket.trim().to_owned() })`（**全程 0 次桶级 `PUT`**）；
     - 其余分支保持原有逻辑不变。

### 2.2 `setup_or_pair_vault` 按需自动建桶与前置校验（[src/sync/engine.rs](file:///home/wwwroot/mica-term-gpui/src/sync/engine.rs) & [backend.rs](file:///home/wwwroot/mica-term-gpui/src/sync/backend.rs)）
1. **在 `SyncRemoteClient` 上增加受控方法 `create_s3_bucket_if_supported(&self) -> Result<bool, SyncError>`**（仅 `SyncRemoteClient::Objects(ObjectBackend::S3(s3))` 执行 `s3.create_bucket().await.map(|()| true)`，其余返回 `Ok(false)`）。
2. **在 `setup_or_pair_vault` 中实现唯一建桶门禁**：
   ```rust
   let view = match client.ready_view().await {
       Ok(view) => view,
       Err(SyncError::BucketNotFound(detail))
           if !require_existing_manifest && config.provider.is_s3() =>
       {
           if password.trim().is_empty() {
               return Err(SyncError::MissingMasterKey);
           }
           client.create_s3_bucket_if_supported().await?;
           client.ready_view().await?
       }
       Err(err) => return Err(err),
   };
   ```
   - 当 `require_existing_manifest == false` 时，不因 `config.vault_id` 残留已停用旧 ID 而误拒远端并发刚建出的新清单（仅当 `require_existing_manifest == true` 时强制校验 `expected == &id`）。
3. **修复 `SyncRound::base` 草稿 `vault_id` 读取缺陷**：
   - 将签名改为 `async fn base(&self, keys: &SyncSubkeys, expected_vault_id: &str) -> Result<Option<(SyncSnapshotBundle, Bytes)>, SyncError>`，内部调用 `open_snapshot_bundle(&raw, keys, expected_vault_id, None)`；
   - 在 `setup_or_pair_vault`（L347）、`execute_sync_round`（L422）与 `rotate_vault_master_password`（L482）中统一传入已确认的 `id`；
   - 在 `setup_or_pair_vault` 跨库分支（`switching_vault == true` 或新建异库）中，若调用方未传 `clean_local_if_new_vault` 但 `round.local.payload.tombstones` 非空，构造去除旧墓碑的净荷，杜绝 `unwrap_or(round.local)` 偷带旧库墓碑。

### 2.3 Stage 2 必过单测断言
- 新建模拟 S3 服务端（初始 `bucket_exists = false`）：
  1. `probe_remote_target` 返回 `Ok(RemoteProbeOutcome::BucketMissing { bucket })` 且服务端收到的 `PUT` 请求数为 `0`；
  2. 空主密码调用 `setup_or_pair_vault(..., require_existing_manifest = false)` 返回 `Err(SyncError::MissingMasterKey)` 且服务端 `PUT` 请求数为 `0`；
  3. 填写主密码调用 `setup_or_pair_vault(..., require_existing_manifest = false)`：服务端精确收到 `1` 次 `PUT /my-first-bucket` 建桶请求，随后写入快照与 `manifest.json`，返回 `r1`；
  4. 随后模拟后台误删存储桶（`bucket_exists = false`）：调用 `execute_sync_round`、`rotate_vault_master_password`、`load_snapshot_timeline` 及 `setup_or_pair_vault(..., require_existing_manifest = true)` 均返回 `Err(SyncError::BucketNotFound(_))`，且桶级 `PUT` 请求数严格为 `0`！

---

## Stage 3：多同步源本地档案持久化、分槽凭据兼容与原子提交

### 3.1 分槽凭据键与向后兼容读取（[src/domain/credentials.rs](file:///home/wwwroot/mica-term-gpui/src/domain/credentials.rs) & [src/sync/engine.rs](file:///home/wwwroot/mica-term-gpui/src/sync/engine.rs)）
1. **在 `credentials.rs` 新增按预设静态键函数**（保留原 `sync_backend_secret_key()` 供旧版回退兼容与测试夹具读取）：
   ```rust
   pub fn sync_backend_secret_key_for(provider_storage_key: &str) -> String {
       format!("sync/backend_credentials/{provider_storage_key}")
   }
   ```
2. **在 `engine.rs` 提供统一读写入口**：
   - `pub fn cached_backend_secret_for(credentials: &dyn CredentialStore, provider: SyncProviderKind, fallback_legacy: bool) -> Result<Option<SyncBackendSecret>, SyncError>`：
     1. 先读 `sync_backend_secret_key_for(provider.storage_key())`；
     2. 若为 `None` 且 `fallback_legacy == true`，回退读取旧版 `sync_backend_secret_key()`；
   - `pub fn save_backend_secret_for(credentials: &dyn CredentialStore, provider: SyncProviderKind, secret: &SyncBackendSecret) -> Result<(), SyncError>`：序列化 `Zeroizing<String>` 写入 `sync_backend_secret_key_for(provider.storage_key())`；
   - `pub fn delete_backend_secret_for(credentials: &dyn CredentialStore, provider: SyncProviderKind) -> Result<(), SyncError>`：删除对应分槽键（当 `provider` 为旧兼容源时一并清理旧全局键）。
   - `cached_client(...)` 统一调用 `cached_backend_secret_for(credentials, config.provider, true)`。

### 3.2 多预设配置档案模型与 `redb` 同批持久化（[src/sync/model.rs](file:///home/wwwroot/mica-term-gpui/src/sync/model.rs)、[store.rs](file:///home/wwwroot/mica-term-gpui/src/storage/store.rs)、[local_store.rs](file:///home/wwwroot/mica-term-gpui/src/sync/local_store.rs)）
1. **新增 `KEY_SYNC_PROFILES`（`"sync_profiles_v1"`）与 `SyncSavedProfile`**：
   ```rust
   #[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
   pub struct SyncSavedProfile {
       pub provider: SyncProviderKind,
       pub endpoint: String,
       pub region: String,
       pub bucket: String,
       pub remote_prefix: String,
       pub path_style: bool,
       pub username_or_access_key: String,
       #[serde(default)]
       pub git_branch: Option<String>,
       #[serde(default)]
       pub git_web_base: Option<String>,
       #[serde(default)]
       pub vault_id: Option<String>,
       pub scopes: SyncScopeConfig,
   }

   #[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
   pub struct SyncSavedProfiles {
       #[serde(default)]
       pub by_provider: BTreeMap<String, SyncSavedProfile>, // key = provider.storage_key()
   }
   ```
   提供纯转换方法：
   - `SyncSavedProfile::from_config(config: &SyncConfig) -> Self`
   - `SyncSavedProfile::apply_to_config(&self, base_device_config: &SyncConfig) -> SyncConfig`（保留本机全局 `device_id / device_name / auto_sync / poll_interval_secs / snapshot_retention`，覆盖目标后端字段、`vault_id` 与 `scopes`）。
2. **调整提交流程，消除提前覆盖凭据问题**：
   - 从 `setup_or_pair_vault` 尾部移除直接写 `sync_backend_secret_key()` 的逻辑（单元测试辅助函数按需调用 `save_backend_secret_for`）；
   - 在 `MicaWorkspace` 收到 `Pair` 远端成功结果后、调用 `apply_sync_result` 时：
     1. 先将本次 `secret` 写入目标预设专属槽 `save_backend_secret_for(credentials, config.provider, &secret)?`（若旧配置来自未迁移的旧版且正在切换到其他预设，先把旧预设秘密补写入原预设专属槽，确保旧预设凭据永不丢失！）；
     2. 更新 `next_profiles = self.sync_profiles.clone()`（将原已绑定配置与新绑定 `config` 均记入 `by_provider`）；
     3. 在 `apply_merged_payload_to_local` 的同一笔 `store.commit_kv_batch` 事务中原子写入 `KEY_SYNC_CONFIG`、`KEY_SYNC_PROFILES`、`KEY_SYNC_META` 与工作区快照！

### 3.3 Stage 3 必过单测断言
- **旧版无缝迁移与多云往返切换单测**：
  1. 用旧版格式初始化 `KEY_SYNC_CONFIG`（坚果云 `vault_id = V_dav`）+ 旧全局键 `sync/backend_credentials`（无 `KEY_SYNC_PROFILES`）；
  2. 切换配对至通用 S3（空桶自动建桶，生成 `vault_id = V_s3`）并提交：断言 `KEY_SYNC_PROFILES` 同时保有 `jianguoyun_webdav`（`V_dav`）与 `generic_s3`（`V_s3`），且两个分槽凭据各自独立可读；
  3. 模拟重启重新加载工作区，再读取坚果云档案切回配对（主密码传空串 `""`，依赖本机已缓存的 `sync/vault_key/{V_dav}`）：一键重连成功，合并期间新增主机并入坚果云，全程无需重填坚果云地址、账号、应用密码或主密码！

---

## Stage 4：`SyncSettingsView` 状态透明化、档案回填与全链路 UI 回归

### 4.1 工作区状态与错误隔离（[src/ui/workspace.rs](file:///home/wwwroot/mica-term-gpui/src/ui/workspace.rs)）
1. `MicaWorkspace` 持有 `pub sync_profiles: SyncSavedProfiles`（启动时从 `KEY_SYNC_PROFILES` 读取，若为空且当前 `sync_config` 已配置过账号/端点或 `vault_id.is_some()`，在内存补齐当前活动预设档案）。
2. **精准计算 `require_existing_manifest` 与继承 `vault_id`**：
   - 在 `run_sync_operation` 处理 `SyncOperation::Pair` 时：
     - 若 `same_target`（与当前 `self.sync_config` 同一目标）：继承 `self.sync_config.vault_id`，`require_existing_manifest = self.sync_config.enabled && config.vault_id.is_some()`；
     - 若 `!same_target`，检查 `self.sync_profiles.get(config.provider)`：若存在已保存档案且与草稿指向同一归一化目标（`is_same_sync_target`），继承该历史档案的 `vault_id`，且当 `vault_id.is_some()` 时置 `require_existing_manifest = true`！
3. **提供 `reset_saved_sync_profile(provider: SyncProviderKind, window: &mut Window, cx: &mut Context<Self>)`**：
   - 允许用户显式清除某个非当前启用预设（或已停用预设）的历史保存档案与分槽凭据（清空其旧 `vault_id` 绑定，以便用户在删桶后主动重新初始化）。
4. **候选切换失败不污染当前生效源状态**：
   - 在 `report_sync_error` 中：当 `is_pair && !same_target && self.sync_config.enabled` 时，仅记录 `self.last_sync_action_error = Some(err.to_string())` 并弹出手动错误通知，**保持 `self.sync_status` 原活动源状态不变**！

### 4.2 `SyncSettingsView` 交互闭环（[src/ui/modals.rs](file:///home/wwwroot/mica-term-gpui/src/ui/modals.rs)）
1. **顶部卡片 1 显式展示当前权威同步源**：
   - 当 `enabled` 为真时，状态文案前缀固定显示 `当前生效：{ws.sync_config.provider.label()} · `（如 `当前生效：坚果云 WebDAV · 已同步 · r12 · 12-01 21:30`）。
2. **预设切换 `select_provider` 完整读取 `ws.sync_profiles` 或干净初始化**：
   - 切换预设时清空未提交的 `self.password` 输入框；
   - 若目标预设为当前 `ws.sync_config.provider` 或在 `ws.sync_profiles` 中有已保存档案：完整回填全部字段（`endpoint / prefix / region / bucket / user / branch / web_base / path_style / scopes`）并按目标匹配回填对应分槽凭据；
   - 若目标预设从未保存过：将 `region = ""`、`bucket = ""`、`prefix = if kind.is_git() { "" } else { "MicaTerm" }`、`endpoint = kind.default_endpoint()`、`path_style = kind.default_path_style()`、`user = ""`、`secret = ""`、`branch = ""`、`web_base = ""` 全部干净重置；
   - 修复 `draft_secret`：即使 `self.secret_edited` 曾置真，切换预设时归零；在同一预设内将 `endpoint` 或 `user` 改为与已存档案不匹配的新接收方时，唯有用户在改完端点后主动输入的秘密才发送，绝不把旧接收方秘密带往新域名。
   - 更新 `GenericS3` 的 Endpoint 标签提示为 `"自定义 Endpoint（如 https://s3.stored.cloud，无需附带桶名；留空按地域生成 AWS 地址）"`。
3. **琥珀色 `BucketMissing` 探测反馈 & 切换源明确提示**：
   - `test_connection` 收到 `RemoteProbeOutcome::BucketMissing { bucket }` 时：若目标关联了已有 `vault_id`，展示错误提示 `"远端存储桶「{bucket}」不存在，请检查桶名/地域或在云端恢复该桶"`；若为新目标，展示醒目琥珀色提示横幅：`"端点返回存储桶「{bucket}」尚不存在：若为首次初始化，直接点击下方保存按钮将自动创建该存储桶；若要接入已有金库，请核对桶名与地域拼写。"`
   - 当 `enabled && !is_same_sync_target(&ws.sync_config, &draft)` 时：
     - 主保存按钮文案显示为 **`format!("切换至 {} 并立即同步", provider.label())`**；
     - 按钮上方渲染切换提示：`当前正在使用「{active}」同步。保存后将切换以「{draft}」为唯一同步源（原「{active}」配置与凭据仍保留在本机，可随时切回）。`
   - 当当前选中的预设存在历史保存档案且未处于运行中（`!enabled || provider != ws.sync_config.provider`）时，在操作行提供次级按钮 `「清除此预设已存配置」`。

### 4.3 全量构建与自动化验收清单
1. `cargo test --locked` 全量单元测试与集成测试 100% 通过：
   - 新增 Headless GPUI 集成测试 `s3_auto_create_bucket_and_multi_provider_profile_switch`（`880×560` 视口）：
     1. 先配好坚果云模拟服务并开启同步（`r1`）；
     2. 切到 `通用 S3`（模拟 `s3.stored.cloud`，初始桶不存在）：断言 `region/bucket` 初始为空无残留 $\rightarrow$ 填入配置点「测试连接」，断言显示缺桶琥珀色提示且服务端 `PUT == 0` $\rightarrow$ 填入主密码点「切换至 通用 S3 并立即同步」，断言自动建桶成功、顶部状态变为 `当前生效：通用 S3 · 已同步 · r1`；
     3. 点选另一个未配置预设故意点保存触发鉴权失败：断言错误仅显示在下方配置卡，顶部 `当前生效：通用 S3` 仍保持 `已同步`；
     4. 再点击 `坚果云 WebDAV` 预设按钮：断言原坚果云 Endpoint、目录、账号、应用密码 100% 自动回填，且主密码框显示 `"本机已解锁，不换绑金库可留空"`，直接点击「切换至 坚果云 WebDAV 并立即同步」无需重输任何密码即切换成功！
2. `cargo clippy --all-targets --locked -- -D warnings` 零警告通过。
