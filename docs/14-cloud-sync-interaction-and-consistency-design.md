# Mica Term GPUI（云同步专项修复）：持久响应式子视图、就地反馈与跨金库一致性修复设计（方案篇）

> [!NOTE]
> **设计准则**：**「持久 `Entity` 接管表单身份 $\times$ 就地内联反馈替代遮挡吐司 $\times$ 本机偏好与远端配对清晰分界 $\times$ 跨金库与提交后状态零分叉」**。全程 **零新增第三方依赖、零新增数据库表、零复杂 WAL 状态机**，100% 复用代码库现有 GPUI 组件与同步原语。
>
> 配套文档：[13-原因篇](file:///home/wwwroot/mica-term-gpui/docs/13-cloud-sync-ui-and-state-root-causes.md) · [15-计划篇](file:///home/wwwroot/mica-term-gpui/docs/15-cloud-sync-bugfix-roadmap-plan.md) · [16-实施篇](file:///home/wwwroot/mica-term-gpui/docs/16-cloud-sync-bugfix-execution-spec.md)

---

## 一、UI 生命周期与状态归属重构：用 `Entity<SyncSettingsView>` 根治失焦与回弹（R1 + R2）

### 1.1 彻底移除 `OnceCell` + `Rc<SyncSettingsForm>`，升级为标准 GPUI 视图实体

参照偏好设置中已稳定运行的 `Entity<ShortcutRecorder>`（[modals.rs](file:///home/wwwroot/mica-term-gpui/src/ui/modals.rs#L4077)）与 `TerminalPaneView` 的实体观察模式（[terminal_view.rs](file:///home/wwwroot/mica-term-gpui/src/ui/terminal_view.rs#L289)），将云同步设置页重构为独立持久视图实体 `SyncSettingsView`（`impl Render for SyncSettingsView`）：

```mermaid
flowchart LR
    Open["open_settings_modal_at\n(打开设置弹窗前)"] --> CreateOnce["一次性创建 Entity&lt;SyncSettingsView&gt;\n(或首次切到 Sync 页签点击事件中创建)"]
    CreateOnce --> Inputs["持久持有 8 个 Entity&lt;InputState&gt;\n跨重绘/动画帧 EntityId 与 FocusHandle 恒定不变"]
    CreateOnce --> Observe["cx.observe(&workspace, ...)\n工作区同步状态/时间线变更自动通知子视图重绘"]
    DialogRebuild["WindowState::dialog_layer 任意次重建\n(250ms入场动画 / 聚焦刷新 / 开关动画)"] --> MountEntity["仅挂载 sync_view.clone().into_any_element()\n绝不重建 InputState，绝不覆盖用户正在输入的草稿!"]
```

### 1.2 `SyncSettingsView` 状态边界（单一事实源，零 `RefCell` / `Cell`）

由于 `SyncSettingsView` 是标准 GPUI `Entity`，所有交互回调通过 `cx.listener(|this, ..., window, cx| { ...; cx.notify(); })` 获得独占 `&mut Self`，**彻底删除原有的 `RefCell`、`Cell` 与 `OnceCell`**：

| 状态归属方 | 持有的具体状态 | 职责边界 |
| :--- | :--- | :--- |
| **`MicaWorkspace`**<br>（全局权威运行时态） | `sync_config`、`sync_meta`、`sync_status`、`sync_in_flight`、`sync_epoch`、`sync_timeline`、`sync_timeline_state`（含未加载 / 加载中 / 已加载 / 错误消息）、`last_sync_action_error` | 负责单飞同步任务调度、定时轮询、防抖上传、远端历史快照加载与本地原子持久化。 |
| **`SyncSettingsView`**<br>（弹窗期表单草稿态） | `workspace: Entity<MicaWorkspace>`<br>8 个持久 `Entity<InputState>`（`device`、`endpoint`、`prefix`、`region`、`bucket`、`user`、`secret`、`password`）<br>`draft_provider: SyncProviderKind`<br>`draft_path_style: bool`<br>`draft_scopes: SyncScopeConfig`<br>`saved_secret_cache: Option<(SyncProviderKind, String, String, String)>`（记录初始已保存服务的 `(provider, endpoint, user, secret)`）<br>`probe_seq: u64`、`probing: bool`、`probe_feedback: Option<Result<String, String>>`<br>`form_feedback: Option<Result<String, String>>` | 负责表单编辑保持、预设切换智能回填、连接探测世代防串写，以及在按钮旁就地渲染成功/错误横幅。视图渲染期**绝对零 I/O、零异步触发**！ |

### 1.3 预设切换、凭据隔离与密码框安全清理细则（解决 R5）

1. **预设切换不丢已保存凭据、跨服务不串泄凭据**：
   - 初始化 `SyncSettingsView`（首次进入同步页时在事件/构造上下文执行一次，不在 `render` 中执行）读取一次 `cached_backend_secret`，将其与当前已保存的 `(provider, endpoint, username_or_access_key)` 绑定记入 `saved_secret_cache`；
   - 当用户点击 6 个云厂商预设按钮切换 `kind` 时：
     - 若 `kind == saved_config.provider`：自动恢复已保存的 `endpoint`、`path_style`、`user` 与对应的 `saved_secret`（用户去别的预设看一眼再点回来，原配置毫发无损！）；
     - 若 `kind != saved_config.provider`：填充 `kind.default_endpoint()` 与 `kind.default_path_style()`，并将 `user` 与 `secret` 置空，防止原服务凭据误发往其他云厂商；
   - 若用户在 WebDAV 模式下手动修改了 `endpoint`（规范化后不再指向原已保存服务端点）或修改了 `user`，当其未重新输入 `secret` 时，若 `secret` 仍等于原自动回填旧值，在切换服务目标时提醒或要求确认，避免 Basic Auth 凭据发往未知第三方地址（同一归一化目标内微调尾斜杠则正常保留）。
2. **探测请求世代号 `probe_seq` 防旧结果覆盖**：
   - 每次点击 `[测试连接]` 或切换预设/编辑关键连接字段时递增 `this.probe_seq`；
   - 异步探测完成回到 `WeakEntity<SyncSettingsView>` 时，仅当 `this.probe_seq == req_seq` 才更新 `this.probing = false` 与 `this.probe_feedback`，杜绝旧慢请求把新草稿标为“连接成功”，且关闭设置弹窗后 `WeakEntity` 自动失效不再乱弹通知。
3. **配对/改密成功后安全清理提交密码 & 刷新历史时间线**：
   - 当 `pair_sync` 或 `rotate_sync_password` 成功完成时：清空父表单中与本次提交一致的 `password` 输入框（若用户在飞行期内没有正在改写新字符），更新 `saved_secret_cache`，并将 `sync_timeline_state` 标记为需刷新（若设置页正打开则自动重拉一次最新时间线），彻底杜绝“改密后父表单残留旧密码导致下次保存触发 `InvalidMasterPassword`”。

---

## 二、信息架构、保存边界与弹窗键盘/反馈闭环设计（R3 + R4 + R6）

### 2.1 四张卡片职责重排：消除“改了开关不生效、断网没法关自动同步”

将原先上下割裂的控件重组为语义一目了然的 4 张卡片：

```text
┌─ 1. 同步状态与快捷操作 ──────────────────────────────────────────────────────────┐
│  [状态图标] 已同步 · r12 · 11-30 00:40:15                     金库 8f3a91c2       │
│  (若最近一次同步异常：就地渲染红色 error_banner_el 完整错误原因，不被遮罩挡住)    │
│  [立即同步]  [刷新历史快照]  [修改同步主密码…]  [在此设备停用同步]                │
└──────────────────────────────────────────────────────────────────────────────────┘

┌─ 2. 本机自动同步偏好（即时生效，离线可随时开关） ────────────────────────────────┐
│  自动同步                                                              [ 开关 ]  │
│  开启后启动时自动拉取，本地修改 5 秒后防抖上传，后台每 600 秒轻量检查一次。       │
└──────────────────────────────────────────────────────────────────────────────────┘

┌─ 3. 云存储服务、数据范围与端到端加密配置 ────────────────────────────────────────┐
│  [坚果云 WebDAV] [通用 WebDAV] [腾讯云 COS] [阿里云 OSS] [七牛云 Kodo] [通用 S3]  │
│  本机设备标识名称：[ Input: device ]                                              │
│  (按 WebDAV / S3 动态展示 Region / Bucket / Endpoint / 同步目录 / 账号 / 密钥)    │
│  同步加密主密码：[ Input: password (按当前是否已有可用解锁密钥动态提示必填/选填) ]│
│  ── 参与同步的数据范围 ──                                                        │
│  [✓] 主机与分组（含密码与内联私钥）    [✓] 身份与 SSH 密钥库                     │
│  [✓] 快捷命令片段                      [✓] 外观偏好与自定义主题                  │
│  [测试连接]  [保存并开启云同步 / 保存配置并立即同步]                              │
│  (就地展示测试连接结果横幅 或 本次保存配对错误横幅 error_banner_el)               │
└──────────────────────────────────────────────────────────────────────────────────┘

┌─ 4. 时间节点历史快照 ────────────────────────────────────────────────────────────┐
│  (明确区分：未加载 / 正在读取… / 暂无快照记录 / 内联读取错误横幅 + 可用本地保护点)│
│  云端 · 2026-11-30 00:30:00 · MacBook · r12 · 8 主机 / 2 密钥 / 5 片段           │
│  [合并找回缺失项]  [完整回滚…]                                                   │
└──────────────────────────────────────────────────────────────────────────────────┘
```

- **本机即时生效项**：卡片 2 的 `自动同步` 开关点击后立即调用 `ws.set_sync_auto(enabled, window, cx)`，直接持久化 `KEY_SYNC_CONFIG` 并启停后台轮询/取消待发防抖任务，**无需联网，离线亦可立即关停**。
- **配对提交项**：卡片 3 内的 `本机设备名`、连接参数、主密码与 `4 个数据范围复选框` 全部位于 `[保存配置并立即同步]` 按钮**正上方**，一次点击原子完成远端校验、范围基线裁剪与落盘。
- **按钮可用态精确约束**：
  - `[修改同步主密码…]`：仅当 `bound.is_some() && enabled && !busy && !matches!(ws.sync_status, SyncUiStatus::Locked)` 时可点（锁定时提示先在下方输入当前主密码解锁）；
  - `[保存…]` 与 `[测试连接]`：在 `busy` 或 `probing` 期间互锁防并发冲突。

### 2.2 精准区分 `Disabled` / `Locked` / `Error` 与主密码动态提示（解决 R3）

1. **修正 `report_sync_error` 状态归类**：
   - 当 `!self.sync_config.enabled`（此设备尚未开启云同步）时，配对失败保持全局 `self.sync_status = SyncUiStatus::Disabled`，并将具体 `SyncError` 原文写入就地错误反馈，**绝不把未开启同步的设备污染成 `Locked`（“同步待处理”）**！
   - 当 `self.sync_config.enabled == true` 时：
     - 仅当**本机确实缺失该金库缓存主密钥**（`MissingMasterKey`），或**常规同步/时间线/改密用当前缓存密钥验签远端 `manifest` 返回 `InvalidMasterPassword`**（说明其他设备已轮换了主密码，本机缓存密钥确已过期）时，才置 `SyncUiStatus::Locked`；
     - 若本机原本已有有效缓存密钥，仅用户在设置表单里手动填错了一次新试探密码导致 `pair_sync` 返回 `InvalidMasterPassword`，不破坏既有缓存密钥，表单就地报错“同步主密码不匹配”，工作区状态按既有缓存密钥真实状态恢复！
2. **主密码输入框动态语义化 Placeholder**：
   - 未绑定金库（`vault_id.is_none()`）：`"请设置同步加密主密码（必填，多台设备需输入同一密码）"`；
   - 已绑定但本机未解锁（`Locked` 或无缓存密钥）：`"请输入当前同步主密码以解锁此设备（必填）"`；
   - 已绑定且本机已有缓存密钥：`"已在此设备解锁，不修改可留空"`。

### 2.3 根除 3 类弹窗 `Enter` 键误关陷阱（解决 R6）

1. **`open_settings_modal_at`（偏好设置主弹窗）**：在 `modal_shell(dialog, cx)` 链上显式添加 `.on_ok(|_, _, _| false)`，确保焦点位于弹窗壳、左侧导航页签或开关时按 `Enter` 绝不会把设置窗口关掉。
2. **`open_rotate_sync_password`（修改同步主密码弹窗）**：
   - 增加 `first_focus = Cell::new(true)`，打开首帧自动聚焦新密码 `InputState`；
   - 增加内联 `error_msg: Rc<RefCell<Option<String>>>` + `rotating: Rc<Cell<bool>>`；
   - 抽出唯一提交闭包同时绑定至底部 `[修改主密码]` 按钮与 `InputEvent::PressEnter`，并设置 `.on_ok(|_, _, _| false)` 防止双重触发或空关窗；
   - **关键交互改进**：点击提交后置 `rotating = true` 禁用按钮显示 `"修改中…"`，待 `rotate_sync_password` 异步结果返回：`Ok` 时关闭子窗并提示成功，`Err` 时留在子窗内用 `error_banner_el` 展示具体错误，保留用户输入以便重试！
3. **`open_confirm_dialog`（通用危险操作确认弹窗，含“完整回滚到此节点”）**：显式添加 `.on_ok(|_, _, _| false)`，要求危险删除/完整回滚必须显式点击确认按钮（或聚焦到确认按钮激活），杜绝“打开确认框随手按回车窗口消失却什么都没执行”的假确认假象。

---

## 三、同步引擎、跨金库隔离与本地持久化一致性修复（R7 + R8 + R9 + R10）

### 3.1 目标归一化判等与跨金库零串扰（解决 R7）

1. **单一事实源目标判等 `is_same_sync_target(a: &SyncConfig, b: &SyncConfig) -> bool`**：
   - 在 `http_client.rs` / `model.rs` 提供共享辅助函数：先比较 `a.provider == b.provider`、`a.username_or_access_key.trim() == b.username_or_access_key.trim()` 及（通用 S3 下的 `a.path_style == b.path_style`），再对两侧调用 `NormalizedSyncTarget::new` 比对归一化后的 `(base, key_prefix, region)`（若任一侧输入尚不完整无法归一化则回退字段 trim 比对）。
   - 这样 `"https://dav.jianguoyun.com/dav/"` 与 `"https://dav.jianguoyun.com/dav"` 被准确识别为**同一目标**（保留 `vault_id`），而切换账号、Bucket、前缀或 Path-Style 则准确识别为**新目标**（清空草稿 `vault_id`）。
2. **跨金库配对自动隔离旧库基线与墓碑**：
   - 在 `MicaWorkspace` 发起 `Pair` 时同时携带一份干净提取快照（基于 `LocalSyncMeta::default()` 提取的当前本机存活资产，不含旧库墓碑）；
   - 在 `setup_or_pair_vault` 中：一旦确认远端 `manifest.vault_id` 与本机 `sync_meta.vault_id` 不同（或远端为空新建全新金库且本机曾绑定过其他旧金库），立即选用**干净本机提取态**与 `base = None` 参与合并！旧金库的 `last_commit_id` 与删除墓碑绝不带入新金库。
3. **防静默换绑保护（兼容停用重绑与本地备份解密）**：
   - `disable_sync` 继续保留 `sync_config.vault_id`（确保停用同步后，本机 `sync_backups/*.mica.enc` 仍能通过 `vault_id` 查找缓存密钥解密恢复）；
   - 在 `setup_or_pair_vault` 中：当 `round.preserve_active_vault` 为真（即 `ws.sync_config.enabled == true` 且新草稿指向同一目标、`config.vault_id.is_some()`）而远端 `manifest.json` 返回 `None`（`404`）时，**拒绝静默生成新 UUID 金库**，直接返回明确错误提示用户检查远端路径或先停用同步再重新初始化。

### 3.2 消除提交后分叉、修复纯拉取短路与改密落盘顺序（解决 R8）

1. **`apply_merged_payload_to_local` 区分“提交前错误”与“提交后清理警告”**：
   - 返回类型调整为 `Result<(WorkspaceSnapshot, Option<anyhow::Error>)>`；
   - `store.commit_kv_batch(...)` 之前发生任何错误：数据库未提交，原样返回 `Err`；
   - `store.commit_kv_batch(...)` 成功提交之后：`*meta = next` 已生效，紧随其后的 `remove_obsolete_assets` 若返回 `Err(cleanup_err)`，**不再丢弃已提交的 `snapshot`**，而是返回 `Ok((snapshot, Some(cleanup_err)))`！
   - `MicaWorkspace::apply_sync_result` 始终先用 `snapshot` 更新内存中的 `hosts / keychain / snippets / settings` 与主题，再将 `cleanup_err` 合并进 `warning` 提示用户，彻底根除“数据库已删、内存还留着旧主机导致下轮同步死灰复燃”的分叉漏洞！
2. **`execute_sync_round` 纯拉取条件补全**：
   - 将 [engine.rs](file:///home/wwwroot/mica-term-gpui/src/sync/engine.rs#L351) 的提前返回条件由 `if !merged.needs_push` 修正为：
     ```rust
     if !merged.needs_push && merged.local_merged == round.local.payload {
         return Ok(SyncRoundOutcome::UpToDate {
             revision: manifest.head_revision,
         });
     }
     ```
   - 同时提取统一的祖先范围裁剪辅助函数供配对与常规轮次复用，确保当远端无需上传但本机缺少新启用范围条目时，照常返回 `Confirmed` 将 `local_merged` 落盘到本机。
3. **`rotate_vault_master_password` 原子落盘顺序调优**：
   - 在远端新快照与新 `manifest` 发布确认后，**先 `atomic_write` 写入新密钥加密的 `base_snapshot.mica.enc`，成功后再调用 `cache_master` 更新本机缓存密钥**（2 行顺序对调，零额外状态机，彻底避免写盘失败留下新钥配旧基线）。
   - 同时在 `crypto.rs` 的 `verify_manifest` 与 `open_snapshot_bundle` 入口补上 `schema_version == SCHEMA_VERSION` 校验（若大于当前版本返回明确的 `SyncError::Storage("远端同步金库版本高于当前客户端，请升级软件")`）。

### 3.3 单飞世代协调、时间线单文件容错与协议前置校验（解决 R9 + R10）

1. **`MicaWorkspace` 增加轻量 `sync_epoch: u64` 与调度守卫**：
   - `disable_sync`、`set_sync_auto(false)` 或换绑目标时递增 `self.sync_epoch`；
   - `run_sync_operation` 捕获起始 `op_epoch = self.sync_epoch`：若异步返回时 `ws.sync_epoch != op_epoch` 且当前已被用户主动停用（`!ws.sync_config.enabled` 且非本次 `Pair` 操作），绝不用旧 `config` 把 `enabled` 重新写回 `true`；
   - 完成回调仅在 `ws.sync_config.enabled && ws.sync_config.auto_sync` 时因 `edited` 自动调用 `schedule_sync`；若 `auto_sync == false`，本地飞行期编辑照常通过 `(before, live, target)` 内存重合并保留在本机，但不偷偷启动后台自动上传；
   - `schedule_sync` 仅在 `!self.sync_in_flight && !matches!(self.sync_status, SyncUiStatus::Locked | SyncUiStatus::Error(_))` 时更新状态为 `PendingPush`，防止盖掉 `Locked` 告警；失败分支若 `rerun` 为真且为手动排队，保留状态清晰提示。
2. **历史时间线局部容错与四态模型**：
   - `load_snapshot_timeline` 打开单份快照预览时，若遇到 `CorruptedSnapshot` / `ResourceLimitExceeded` 等单文件解码错误，仅将该条目记为 `can_restore = false` 并在 `label` 中附注不可预览原因，**绝不因一份坏旧快照清空整张历史列表**（仅鉴权/网络级致命错误才中断远端读取并回退展示本机保护点 + 内联警告）。
   - `MicaWorkspace` 用枚举 `SyncTimelineState`（`Idle` / `Loading` / `Loaded` / `Warning(String)` / `Error(String)`）精确表达时间线状态，彻底消除“空列表反复自动重拉”与“报错后界面毫无痕迹”。
3. **客户端建连空凭据校验 & WebDAV 目录级 `403` 透传**：
   - 在唯一入口 `build_sync_client`（[backend.rs](file:///home/wwwroot/mica-term-gpui/src/sync/backend.rs#L60)）校验：
     - `JianguoyunWebDav`：要求用户名与应用密码均非空；
     - S3 四种模式（`TencentCos` / `AliyunOss` / `QiniuKodo` / `GenericS3`）：要求 `AccessKey ID` 与 `SecretAccessKey` 均非空；
     - `GenericWebDav`：若填写了密码但用户名为空则报错（保留用户名密码均为空的免认证内网 WebDAV 兼容能力）；
   - 在 `WebDavBackend::list_objects`（[webdav.rs](file:///home/wwwroot/mica-term-gpui/src/sync/webdav.rs#L179)）中：当响应 `href` 指向被查询目录自身且其 `<d:status>` 或 `<d:propstat>` 为 `401/403` 鉴权拒绝时，直接通过 `HttpResponse::require` 抛出 `SyncError::AuthFailed`，绝不静默返回空数组；
   - 将探测成功 `EmptyReady` 提示文案修正为准确的 `"连接成功，远端同步目录可访问且尚无同步清单，保存后将初始化加密金库。"`。
