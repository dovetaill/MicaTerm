# Mica Term GPUI（云同步专项修复）：源码级分步实施与自动化回归测试手册（实施篇）

> [!NOTE]
> **使用说明**：本手册与 [13-原因篇](file:///home/wwwroot/mica-term-gpui/docs/13-cloud-sync-ui-and-state-root-causes.md)、[14-方案篇](file:///home/wwwroot/mica-term-gpui/docs/14-cloud-sync-interaction-and-consistency-design.md)、[15-计划篇](file:///home/wwwroot/mica-term-gpui/docs/15-cloud-sync-bugfix-roadmap-plan.md) 配套，逐文件列出精确改动点、数据结构、函数签名、状态流转与测试断言。待您审阅批准后严格按本手册执行。

---

## Stage 1：同步协议校验、跨金库隔离与工作区状态机修复

### 1.1 目标等价判等与协议前置校验（[src/sync/http_client.rs](file:///home/wwwroot/mica-term-gpui/src/sync/http_client.rs)、[src/sync/backend.rs](file:///home/wwwroot/mica-term-gpui/src/sync/backend.rs)、[src/sync/webdav.rs](file:///home/wwwroot/mica-term-gpui/src/sync/webdav.rs)、[src/sync/crypto.rs](file:///home/wwwroot/mica-term-gpui/src/sync/crypto.rs)）

1. **`NormalizedSyncTarget` 派生 `PartialEq, Eq` 并新增单一目标判等函数**（[http_client.rs](file:///home/wwwroot/mica-term-gpui/src/sync/http_client.rs#L168)）：
   ```rust
   #[derive(Debug, Clone, PartialEq, Eq)]
   pub struct NormalizedSyncTarget { /* base, key_prefix, region, webdav, jianguoyun */ }

   pub fn is_same_sync_target(a: &SyncConfig, b: &SyncConfig) -> bool {
       if a.provider != b.provider
           || a.username_or_access_key.trim() != b.username_or_access_key.trim()
           || (a.provider == SyncProviderKind::GenericS3 && a.path_style != b.path_style)
       {
           return false;
       }
       match (NormalizedSyncTarget::new(a), NormalizedSyncTarget::new(b)) {
           (Ok(ta), Ok(tb)) => ta == tb,
           _ => {
               a.endpoint.trim().trim_end_matches('/') == b.endpoint.trim().trim_end_matches('/')
                   && a.remote_prefix.trim_matches('/') == b.remote_prefix.trim_matches('/')
                   && a.region.trim() == b.region.trim()
                   && a.bucket.trim() == b.bucket.trim()
           }
       }
   }
   ```
2. **`build_sync_client` 空凭据前置校验**（[backend.rs](file:///home/wwwroot/mica-term-gpui/src/sync/backend.rs#L60-L73)）：
   - 构建 `NormalizedSyncTarget::new(config)?` 后检查：
     - `SyncProviderKind::JianguoyunWebDav`：若 `user.trim().is_empty() || password.is_empty()`，返回 `Err(SyncError::AuthFailed("请填写坚果云账号邮箱与第三方应用密码".into()))`；
     - `SyncProviderKind::GenericWebDav`：若 `user.trim().is_empty() && !password.is_empty()`，返回 `Err(SyncError::AuthFailed("填写 WebDAV 访问密码时请一并填写用户名".into()))`；
     - S3 预设（`!config.provider.is_webdav()`）：若 `user.trim().is_empty() || password.is_empty()`，返回 `Err(SyncError::AuthFailed("请填写对象存储 AccessKey ID 与 SecretAccessKey".into()))`。
3. **`WebDavBackend::list_objects` 透传目标目录自身的鉴权/访问错误**（[webdav.rs](file:///home/wwwroot/mica-term-gpui/src/sync/webdav.rs#L174-L205)）：
   - 新增目录自身匹配辅助（当 `response` 的 `href` 规范化路径等于查询目录 `base` 自身时）：若其响应级 `<d:status>` 或唯一 `<d:propstat>` 返回 `401/403` 等非 `200` 错误，调用 `HttpResponse { status, .. }.require(&self.target, &[StatusCode::OK])?` 直接映射为 `SyncError::AuthFailed` / `SyncError::Storage`，不再跳过返回伪空列表 `Ok(vec![])`。
4. **`crypto.rs` 补齐 `schema_version` 门禁**（[crypto.rs](file:///home/wwwroot/mica-term-gpui/src/sync/crypto.rs#L216-L261)）：
   - 在 `verify_manifest`（验完 MAC 后）与 `open_snapshot_bundle`（AEAD 解密反序列化后）检查 `schema_version == SCHEMA_VERSION`，不匹配时返回明确 `SyncError::Storage(format!("不支持的云同步数据格式版本 v{}（当前支持 v{SCHEMA_VERSION}），请升级客户端", ver))`。

---

### 1.2 跨金库隔离、纯拉取修复、时间线容错与零分叉落盘（[src/sync/local_store.rs](file:///home/wwwroot/mica-term-gpui/src/sync/local_store.rs) & [src/sync/engine.rs](file:///home/wwwroot/mica-term-gpui/src/sync/engine.rs)）

1. **`apply_merged_payload_to_local` 拆分提交后清理警告**（[local_store.rs](file:///home/wwwroot/mica-term-gpui/src/sync/local_store.rs#L331-L535)）：
   - 返回签名更新为：
     ```rust
     pub fn apply_merged_payload_to_local(
         /* 原参数保持不变 */
     ) -> Result<(WorkspaceSnapshot, Option<anyhow::Error>)>
     ```
   - `store.commit_kv_batch(...)` 与 `*meta = next;` 执行完毕后：
     ```rust
     let cleanup_err = remove_obsolete_assets(old, merged, credentials, &paths.themes_dir)
         .context("工作区数据已提交，但清理已移除的本地凭据或旧主题文件失败")
         .err();
     Ok((snapshot, cleanup_err))
     ```
2. **`SyncRound` 与 `setup_or_pair_vault` 跨金库墓碑隔离 & 防静默换绑**（[engine.rs](file:///home/wwwroot/mica-term-gpui/src/sync/engine.rs#L61-L68)、[L247-L337](file:///home/wwwroot/mica-term-gpui/src/sync/engine.rs#L247-L337)）：
   - 为 `setup_or_pair_vault` 增加参数 `clean_local_if_new_vault: &LocalSyncState`（当本机 `meta.vault_id.is_some()` 时由 `MicaWorkspace` 以 `LocalSyncMeta::default()` 提取传入；若 `meta.vault_id.is_none()` 直接复用 `round.local`）及 `require_existing_manifest: bool`（当 `ws.sync_config.enabled && is_same_sync_target(&ws.sync_config, config) && config.vault_id.is_some()` 时为 `true`）：
     - 若远端 `manifest` 为 `None` 且 `require_existing_manifest == true`：返回 `Err(SyncError::NotFound("远端同步清单 manifest.json 不存在；若需在空目录重新初始化金库，请先点击「在此设备停用同步」后再开启".into()))`；
     - 若远端 `manifest` 为 `Some` 且 `round.meta_vault_id.is_some_and(|old| old != manifest.vault_id)`（切到了另一个已有金库），或远端为 `None` 新建金库且 `round.meta_vault_id.is_some()`：使用 `clean_local_if_new_vault` 与 `last_commit_id = None`、`base = None` 执行合并，**彻底切断旧金库墓碑与提交链污染新金库的路径**；
   - 新增辅助函数 `has_cached_master_key(config: &SyncConfig, credentials: &dyn CredentialStore) -> bool`（供 UI 与 `report_sync_error` 单一事实源查询当前绑定金库是否已有有效本机缓存密钥）。
3. **`execute_sync_round` 修复纯拉取短路 & `rotate_vault_master_password` 调换写盘顺序**（[engine.rs](file:///home/wwwroot/mica-term-gpui/src/sync/engine.rs#L348-L355)、[L417-L423](file:///home/wwwroot/mica-term-gpui/src/sync/engine.rs#L417-L423)）：
   - `execute_sync_round`：仅当 `!merged.needs_push && merged.local_merged == round.local.payload` 时才返回 `SyncRoundOutcome::UpToDate`；
   - `rotate_vault_master_password`：先执行 `atomic_write(&round.paths.sync_dir.join("base_snapshot.mica.enc"), &published.head.raw_head_bytes)`，成功后再调用 `cache_master(round.credentials, id, &master)?`。
4. **`load_snapshot_timeline` 单快照容错不连坐整表**（[engine.rs](file:///home/wwwroot/mica-term-gpui/src/sync/engine.rs#L481-L552)）：
   - 遍历 `files` 打开单份快照预览时：
     - `Ok(b)` $\rightarrow$ 正常生成详情标签，`can_restore = true`；
     - `Err(SyncError::CorruptedSnapshot(_) | SyncError::ResourceLimitExceeded(_) | SyncError::Storage(_))` $\rightarrow$ 记录 `preview = None`，`can_restore = false`，在 `label` 中附注 `"(旧密钥或快照无法解析)"`，**继续加载其余正常快照**；
     - 仅网络断连或鉴权拒绝（`SyncError::Network` / `SyncError::AuthFailed`）在拉取远端时返回 `Err` 交由工作区回退本机保护点。

---

### 1.3 `MicaWorkspace` 同步状态机、世代协调与本机偏好即时持久化（[src/ui/workspace.rs](file:///home/wwwroot/mica-term-gpui/src/ui/workspace.rs#L1075-L1890)）

1. **新增紧凑状态字段**：
   ```rust
   #[derive(Debug, Clone, PartialEq, Eq, Default)]
   pub enum SyncTimelineState {
       #[default]
       Uninitialized,
       Loading,
       Ready,
       Warning(String), // 云端读取失败，已回退展示本机保护点
       Error(String),   // 读取失败
   }
   ```
   在 `MicaWorkspace` 中：
   - 增加 `sync_epoch: u64`（每次 `disable_sync`、`pair_sync`、目标变更时递增）；
   - 将原 `sync_timeline_loading: bool` 升级为 `pub sync_timeline_state: SyncTimelineState`（提供 `is_loading()` 方法）；
   - 增加 `pub last_sync_action_error: Option<String>`（供设置页卡片 1 / 卡片 3 就地展示最近一次手动同步、配对或恢复错误；同步成功或主动清除时置 `None`）；
   - 增加 `sync_password_clear_seq: u64`（每当 `Pair` 或 `Rotate` 成功完成时递增，供 `SyncSettingsView` 感知并清空已消费的提交密码框）。
2. **启动读取 `KEY_SYNC_CONFIG` / `KEY_SYNC_META` 独立保活**（[workspace.rs](file:///home/wwwroot/mica-term-gpui/src/ui/workspace.rs#L1279-L1304)）：
   - 分别处理两者的 `Result`，若其中一侧读取成功则保留成功侧数据（尤其是已有的 `device_id` 与 `vault_id`），仅对损坏侧报错置 `SyncUiStatus::Error`，避免一侧损坏把另一侧连坐重置为新随机 `device_id`。
3. **新增 `set_sync_auto(&mut self, auto_sync: bool, window: &mut Window, cx: &mut Context<Self>)`**：
   - 即时更新 `self.sync_config.auto_sync = auto_sync` 并写入 `KEY_SYNC_CONFIG`；
   - 若 `!auto_sync`：清空 `self.sync_poll_task = None` 与 `self.sync_debounce_task = None`；若当前为 `PendingPush` 且已解锁则恢复为 `Idle { last_sync_ms: None, revision: self.sync_meta.last_revision }`；
   - 若 `auto_sync && self.sync_config.enabled`：调用 `self.start_sync_poll(false, cx)`；
   - 调用 `cx.notify()`，**全程零网络依赖，离线秒生效**。
4. **修正 `report_sync_error`、`schedule_sync`、`disable_sync` 与 `run_sync_operation` 完成分支**：
   - `report_sync_error`：
     - 记录 `self.last_sync_action_error = Some(err.to_string())`；
     - 若 `!self.sync_config.enabled`：保持 `self.sync_status = SyncUiStatus::Disabled`（绝不标为 `Locked`！）；
     - 若 `self.sync_config.enabled`：仅当 `!engine::has_cached_master_key(&self.sync_config, self.credentials.as_ref())` 或常规非配对操作遇到 `MissingMasterKey | InvalidMasterPassword` 时置 `SyncUiStatus::Locked`；若本机已有有效缓存密钥、仅表单配对试错了新填密码，则置 `SyncUiStatus::Error(err.to_string())` 或恢复原解锁态并在表单内联报错；
   - `schedule_sync`：仅在 `!self.sync_in_flight && !matches!(self.sync_status, SyncUiStatus::Locked | SyncUiStatus::Error(_))` 时置 `PendingPush`，并在末尾补上 `cx.notify()`；
   - `disable_sync`：递增 `self.sync_epoch += 1`，置 `enabled = false`（保留 `vault_id` 供本地备份解密），清空 `last_sync_action_error`；若本地仍有保护快照或已加载则刷新本地时间线状态；
   - `run_sync_operation` 完成回调：
     - 核对 `op_epoch`：若中途用户执行了 `disable_sync`（`!ws.sync_config.enabled` 且本次不是新一轮 `Pair`），跳过覆盖 `ws.sync_config.enabled`；
     - 接收 `apply_merged_payload_to_local` 返回的 `(snap, cleanup_err)`：无条件先更新工作区内存快照与主题，再将 `cleanup_err` 拼入 `warning`；
     - 当 `Pair` 或 `Rotate` 成功时：递增 `ws.sync_password_clear_seq += 1`，并自动调用 `ws.refresh_sync_timeline(window, cx)` 刷新快照列表；
     - 飞行期发生编辑 `edited == true` 时：仅当 `ws.sync_config.auto_sync || queued_manual || restored` 时才自动触发下一轮防抖/立即同步（`auto_sync == false` 时只保留为待手动同步状态）。
5. **收口本地资产持久化写失败处理**：检查 `MicaWorkspace` 中 `save_host_node`、`save_snippet` 等写库点，若 `self.store.save_*` 返回 `Err`，弹错并拒绝推进 `record_syncable_mutation`。

---

## Stage 2：持久 `SyncSettingsView` 子视图与弹窗键盘/反馈闭环（[src/ui/modals.rs](file:///home/wwwroot/mica-term-gpui/src/ui/modals.rs)）

### 2.1 新建 `SyncSettingsView` 持久视图实体，替换 `SyncSettingsForm` + `OnceCell`

1. **结构体定义**（替换原 [modals.rs](file:///home/wwwroot/mica-term-gpui/src/ui/modals.rs#L3624-L4002)）：
   ```rust
   struct SavedProviderSecret {
       provider: SyncProviderKind,
       endpoint: String,
       user: String,
       secret: Zeroizing<String>,
   }

   struct SyncSettingsView {
       workspace: Entity<MicaWorkspace>,
       device: Entity<InputState>,
       endpoint: Entity<InputState>,
       prefix: Entity<InputState>,
       region: Entity<InputState>,
       bucket: Entity<InputState>,
       user: Entity<InputState>,
       secret: Entity<InputState>,
       password: Entity<InputState>,
       draft_provider: SyncProviderKind,
       draft_path_style: bool,
       draft_scopes: SyncScopeConfig,
       saved_secret: Option<SavedProviderSecret>,
       submitted_password: Option<Zeroizing<String>>,
       observed_clear_seq: u64,
       probe_seq: u64,
       probing: bool,
       probe_feedback: Option<Result<String, String>>,
   }
   ```
2. **创建与观察机制（在 `open_settings_modal_at` 中）**：
   - 将原 `let sync_form = std::cell::OnceCell::new();` 替换为 **`let sync_view: Rc<std::cell::OnceCell<Entity<SyncSettingsView>>> = Rc::new(std::cell::OnceCell::new());`**；
   - 若 `initial_tab == SettingsTab::Sync`，在调用 `window.open_dialog` **之前**直接初始化：`sync_view.get_or_init(|| cx.new(|cx| SyncSettingsView::new(workspace.clone(), window, cx)))`；
   - 若从其他页签点击左侧导航切到 `SettingsTab::Sync`，在左侧按钮的 **`on_click` 事件回调中**（而非渲染闭包内！）调用 `sync_view.get_or_init(...)` 完成一次性创建；兜底在分支中也通过同一个 `Rc<OnceCell<Entity<SyncSettingsView>>>` 读取并渲染 `.clone().into_any_element()`！
   - 在 `SyncSettingsView::new` 内：
     - 创建全部 8 个 `Entity<InputState>`；
     - 订阅各连接输入框 `InputEvent::Change`：当连接参数改动时自动失效过期的 `probe_feedback` 并递增 `probe_seq`；
     - 注册 `cx.observe_in(&workspace, window, |this, ws, window, cx| { ...; cx.notify(); })`：
       - 当检测到 `ws.read(cx).sync_password_clear_seq != this.observed_clear_seq`（配对或改密刚刚成功）时：同步更新 `this.observed_clear_seq`、刷新 `this.saved_secret` 快照，且若当前 `this.password` 的值仍等于刚才提交的 `submitted_password`，调用 `this.password.update(cx, |s, cx| s.set_value("", window, cx))` 安全清空旧密码；
     - 若 `ws.sync_timeline_state == SyncTimelineState::Uninitialized && (ws.sync_config.enabled || ws.paths.sync_backups_dir.exists())`，在 `new` 中仅触发**唯一一次** `ws.refresh_sync_timeline(window, cx)`（由于状态随即变为 `Loading -> Ready/Warning/Error`，绝不再循环触发！）。
3. **预设切换与主密码动态提示**：
   - 切换预设按钮 `select_provider(kind, window, cx)`：
     - 若 `kind == ws.sync_config.provider`：回填 `ws.sync_config.endpoint`、`ws.sync_config.path_style`、`ws.sync_config.username_or_access_key` 及匹配的 `saved_secret`；
     - 若 `kind != ws.sync_config.provider`：设置 `kind.default_endpoint()`、`kind.default_path_style()`，清空 `user` 与 `secret`；
   - 在 `Render::render` 中根据 `(ws.sync_config.vault_id.is_some(), engine::has_cached_master_key(...), &ws.sync_status)` 动态更新 `password` 输入框 placeholder（或字段副标题），清晰提示“首次必填 / 解锁必填 / 已解锁可留空”。
4. **四张卡片布局与就地反馈渲染**：
   - 按 [14-方案篇 §2.1](file:///home/wwwroot/mica-term-gpui/docs/14-cloud-sync-interaction-and-consistency-design.md) 渲染四张卡片：
     - 卡片 1（状态与快捷操作）：展示状态描述、当 `ws.last_sync_action_error` 存在且非配对表单错误时就地展示 `error_banner_el`；`[修改同步主密码…]` 在 `busy || !enabled || matches!(ws.sync_status, SyncUiStatus::Locked)` 时禁用；
     - 卡片 2（本机自动同步偏好）：`Switch::new("sync-auto")` 直接绑定 `ws.sync_config.auto_sync`，`on_change` 调用 `ws.set_sync_auto(*v, window, cx)`；
     - 卡片 3（云存储服务、数据范围与端到端加密配置）：包含 6 预设、`本机设备名`、动态连接字段、主密码、4 个 `Checkbox("sync-scope", ix)`，底部放置 `[测试连接]` 与 `[保存并开启云同步 / 保存配置并立即同步]`，下方就地渲染 `probe_feedback` 或 `ws.last_sync_action_error`；
     - 卡片 4（时间节点历史快照）：根据 `ws.sync_timeline_state` 展示加载中、内联 `Warning/Error` 横幅、空状态文案及快照列表操作行。

### 2.2 修复三类模态框键盘 `Enter` 与改密子弹窗闭环（[src/ui/modals.rs](file:///home/wwwroot/mica-term-gpui/src/ui/modals.rs)）

1. **`open_settings_modal_at`**（[modals.rs](file:///home/wwwroot/mica-term-gpui/src/ui/modals.rs#L5369-L5378)）：链式增加 `.on_ok(|_, _, _| false)`。
2. **`open_confirm_dialog`**（[modals.rs](file:///home/wwwroot/mica-term-gpui/src/ui/modals.rs#L143-L173)）：链式增加 `.on_ok(|_, _, _| false)`。
3. **`open_rotate_sync_password`**（[modals.rs](file:///home/wwwroot/mica-term-gpui/src/ui/modals.rs#L4004-L4051)）：
   - 增加 `first_focus = Cell::new(true)` 首帧聚焦 `input`；
   - 增加 `submitting = Rc::new(Cell::new(false))` 与 `error_msg = Rc::new(RefCell::new(None))`；
   - 为 `MicaWorkspace::rotate_sync_password` 提供结果回调（或 oneshot 通知）：提交时置 `submitting = true`、不提前关窗；成功后 `window.close_dialog(cx)` 并提示成功；失败后置 `submitting = false` 并在子窗顶部渲染 `error_banner_el(err.to_string(), cx)`，保留已输入内容；
   - 同时订阅 `input` 的 `InputEvent::PressEnter` 触发同一提交函数，并在 `Dialog` 上设置 `.on_ok(|_, _, _| false)` 防双重触发与误关。

---

## Stage 3：端到端交互级测试矩阵与构建验收（[tests/settings_ui.rs](file:///home/wwwroot/mica-term-gpui/tests/settings_ui.rs)）

### 3.1 新增真实动画与真实指针/键盘集成测试 `sync_settings_inputs_buttons_pairing_and_modals_work_end_to_end`

在 [tests/settings_ui.rs](file:///home/wwwroot/mica-term-gpui/tests/settings_ui.rs) 中新增专门的 Headless GPUI + 内存 Mock WebDAV 端到端 UI 交互测试，**显式覆盖默认动画开启（`reduce_motion = false`）与最小窗口（`880×560`）场景**：

1. **入口与焦点持久性断言**：
   - 打开偏好设置（默认在 `Themes` 页），真实点击左侧「数据云同步」页签切入，驱动多帧 `window.refresh() + window.draw(cx)` 模拟 250ms 入场动画过程；
   - 真实鼠标点击 `endpoint`、`user`、`secret`、`password`、`device` 输入框，发送键盘字符事件（`Keystroke` / 文本输入），重绘多帧后断言：
     - 当前聚焦句柄仍指向同一个 `Entity<InputState>`（`EntityId` 未发生跳变）；
     - 输入框文本 100% 完整保留，无任何字符丢失或清空；
     - 点击密码框右侧显隐眼睛按钮后，遮罩状态正确翻转且跨帧保持。
2. **预设切换、开关、复选框与切页保草稿断言**：
   - 依次点击「腾讯云 COS」「阿里云 OSS」「通用 S3」预设按钮：断言 `draft_provider` 立即切换、`Region` / `Bucket` / `Path-Style` 控件正确显隐且跨刷新不回弹；
   - 勾选/取消勾选 4 个数据范围 `Checkbox`，切换到「快捷键」页签再切回「数据云同步」：断言未提交草稿与输入框内容完整保留；
   - 在偏好设置焦点位于左侧页签时按 `Enter`：断言偏好设置弹窗**不会误关闭**（`window.has_active_dialog(cx) == true`）。
3. **空历史防死循环、探测、首次缺密码与真实配对闭环断言**：
   - 空备份目录下打开同步页并驱动异步任务：断言历史快照请求仅执行 1 次，不会发生串行无限重拉；
   - 不填主密码直接点击 `[保存并开启云同步]`：断言 `ws.sync_status` 保持 `SyncUiStatus::Disabled`（未污染为 `Locked`），且弹窗内就地显示错误提示；
   - 填入本地内存 `Dav` 测试服务端点、账号密码与主密码，点击 `[测试连接]` $\rightarrow$ 断言探测成功提示就地展示；再点击 `[保存并开启云同步]` $\rightarrow$ 断言同步成功、`ws.sync_config.enabled == true`、`password` 输入框被自动清空、历史时间线自动加载出 `r1` 快照；
   - 切回预填的已保存预设再切去其他预设再切回：断言已保存账号与密钥自动恢复不丢失；
   - 离线状态下点击卡片 2 的 `自动同步` 开关关闭自动同步：断言无需网络请求立即落盘 `auto_sync == false`。
4. **改密子弹窗与回滚确认弹窗键盘/点击断言**：
   - 点击 `[修改同步主密码…]` 打开子弹窗：断言新密码输入框自动获得焦点；空密码按 `Enter` 不关窗且显示内联错误；输入新主密码按 `Enter` 提交一次，成功后子窗关闭、父设置窗仍保持打开且远端已升级为 `r2`；
   - 点击历史快照行的 `[完整回滚…]` 打开确认弹窗：按 `Enter` 断言不误关、不误回滚；点击「取消」断言 0 次回滚；再次打开点击「备份并完整回滚」断言回滚成功执行 1 次。

### 3.2 全量回归命令清单

实施完成后依次执行以下独立验收命令：
1. `cargo test --locked`（验证全部密码学、三路合并、WebDAV/S3 协议、跨金库隔离、零分叉落盘及新增 GPUI 真实交互测试 100% 通过）；
2. `cargo clippy --all-targets --locked -- -D warnings`（验证零编译警告、零死代码）；
3. `bash build-win-64.sh --skip-publish`（验证 Windows `x86_64-pc-windows-msvc` Release 交叉编译与安装包构建零报错通过）。
