# Mica Term GPUI（云同步专项修复）：输入框失焦、按钮点击失效、反馈遮挡与状态一致性根因诊断（原因篇）

> [!IMPORTANT]
> **文档定位**：本文档由 **Antigravity (AGY) × Codex (`gpt-6.2-astra`)** 基于当前工作区代码基线（`HEAD 1827098`）及已安装锁定依赖（`gpui-kit 0.10.0` / `gpui-component 0.10.0` / `gpui-base 0.10.0` / `gpui-pre 0.3.12`）通过纯只读联合审查产出。**当前阶段未修改任何业务代码**，待您审阅确认后再按实施篇推进。
>
> 配套文档：
> - 方案篇：[14-cloud-sync-interaction-and-consistency-design.md](file:///home/wwwroot/mica-term-gpui/docs/14-cloud-sync-interaction-and-consistency-design.md)
> - 计划篇：[15-cloud-sync-bugfix-roadmap-plan.md](file:///home/wwwroot/mica-term-gpui/docs/15-cloud-sync-bugfix-roadmap-plan.md)
> - 实施篇：[16-cloud-sync-bugfix-execution-spec.md](file:///home/wwwroot/mica-term-gpui/docs/16-cloud-sync-bugfix-execution-spec.md)

---

## 一、核心故障直击：为什么“很多按钮没法点击、input 输入框没法输入、整个功能没法用”？

经逐行追踪 [modals.rs](file:///home/wwwroot/mica-term-gpui/src/ui/modals.rs#L3624-L4245) 与 [modals.rs](file:///home/wwwroot/mica-term-gpui/src/ui/modals.rs#L5369-L5378)，并对照 `gpui-component 0.10.0` 的 `WindowExt::open_dialog` / `WindowState::dialog_layer` / `Input` / `Switch` / `Checkbox` 源码，造成整个「设置 $\rightarrow$ 数据云同步」界面瘫痪的**头号致命主因（R1）**可由源码 100% 确定性复现：

### R1（致命主因）：`std::cell::OnceCell` 按值捕获并每轮克隆空实例，导致弹窗每次重建都销毁并重造整张表单

在 [modals.rs](file:///home/wwwroot/mica-term-gpui/src/ui/modals.rs#L4121-L4122)、[L4240-L4244](file:///home/wwwroot/mica-term-gpui/src/ui/modals.rs#L4240-L4244) 与 [L5369-L5378](file:///home/wwwroot/mica-term-gpui/src/ui/modals.rs#L5369-L5378) 中：

```rust
// src/ui/modals.rs:4121 — 注意：这里是裸值类型 OnceCell，既没有包 Rc，也不是 GPUI Entity！
let sync_form = std::cell::OnceCell::new();
let settings_content = move |content: DialogContent, window: &mut Window, cx: &mut App| {
    // ...
    match current {
        SettingsTab::Sync => {
            let form = sync_form
                .get_or_init(|| Rc::new(SyncSettingsForm::new(&workspace, window, cx)));
            return page(form.render(&workspace, cx).into_any_element());
        }
        // ...
    }
};

// src/ui/modals.rs:5369 — open_dialog 的 builder 是一次性注册、多次重跑的渲染闭包！
window.open_dialog(cx, move |dialog, window, cx| {
    let view = window.viewport_size();
    modal_shell(dialog, cx)
        // ...
        .content(settings_content.clone()) // <-- 灾难发生点：每次重建弹窗层都 clone 一份空的 OnceCell！
});
```

#### 完整崩坏链路推演

```mermaid
sequenceDiagram
    participant User as 用户鼠标/键盘
    participant Dialog as WindowState::dialog_layer
    participant Closure as settings_content (原件: OnceCell=None)
    participant Clone as settings_content.clone() (临时副本)
    participant Form as SyncSettingsForm::new()

    Dialog->>Closure: 重建弹窗层，执行 settings_content.clone()
    Closure-->>Clone: 克隆出 OnceCell::new() (仍为空 None!)
    Dialog->>Clone: 执行 DialogContent 渲染闭包
    Clone->>Form: get_or_init 触发 SyncSettingsForm::new()
    Form-->>Dialog: 新建 InputState #1..#8 + 全新 draft_1 (从 ws.sync_config 读取)
    User->>Dialog: 点击任意 Input 输入框 或 点击云厂商预设/开关/复选框
    Note over User,Dialog: Input 聚焦触发 GPUI window.refresh()<br/>或按钮/开关回调修改 draft_1 后调用 window.refresh()
    Dialog->>Closure: 下一帧重建弹窗层，再次执行 settings_content.clone()
    Closure-->>Clone: 再次克隆出空的 OnceCell (原件从未被初始化!)
    Clone->>Form: 再次执行 SyncSettingsForm::new()!
    Form-->>Dialog: 新建 InputState #9..#16 + 全新 draft_2 (回退为 ws.sync_config!)
    Note over User,Dialog: 旧 InputState #1 被卸载失焦 (敲键盘无任何反应)<br/>旧 draft_1 被丢弃 (预设按钮/开关/复选框瞬间回弹原样!)
```

1. **为什么全部 8 个 `Input` 输入框完全无法输入、连密码显隐眼睛按钮都失效？**
   - `SyncSettingsForm::new`（[modals.rs](file:///home/wwwroot/mica-term-gpui/src/ui/modals.rs#L3639-L3680)）内部通过 `cx.new(|cx| InputState::new(...))` 动态创建了 `device`、`endpoint`、`prefix`、`region`、`bucket`、`user`、`secret`、`password` 共 **8 个 `Entity<InputState>`**。
   - 在 `gpui-component` 中，`Input` 默认以 `("input", state.entity_id())` 作为元素身份，内部持有独立 `FocusHandle`；当鼠标左键点击任一输入框将焦点移入该 `InputState` 时，GPUI 焦点变更立即触发 `window.refresh()`。
   - 紧随其后的弹窗层重建再次调用 `settings_content.clone()`，克隆出**未初始化的空 `OnceCell`**，重新跑一遍 `SyncSettingsForm::new`，生成 **8 个全新 `EntityId` 与全新 `FocusHandle` 的 `InputState`**，刚拿到焦点的旧 `InputState` 当场从视图树卸载！
   - `WindowExt::focused_input` 检测到旧 `FocusHandle` 已不在树中聚焦，将其懒清理丢弃；此时用户敲击任何按键、粘贴文本或点击密码显隐切换按钮（`toggle-mask` 修改旧实体后重绘换新回 `masked(true)`），全部石沉大海。
   - 对比项目内正常的 `open_ssh_host_modal`（[modals.rs](file:///home/wwwroot/mica-term-gpui/src/ui/modals.rs#L1456)）与 `theme_search_in`（[modals.rs](file:///home/wwwroot/mica-term-gpui/src/ui/modals.rs#L4083)）：它们均遵循 `WindowExt::open_dialog` 文档铁律，**在 `open_dialog` 外部提前创建一次 `Entity<InputState>`**，因此跨重绘身份恒定。

2. **为什么绝大多数按钮、云厂商切换、开关（`Switch`）和复选框（`Checkbox`）看起来“完全点不动”？**
   - **6 个云存储预设按钮**（`坚果云 WebDAV` / `通用 WebDAV` / `腾讯云 COS` / `阿里云 OSS` / `七牛云 Kodo` / `通用 S3`，[modals.rs](file:///home/wwwroot/mica-term-gpui/src/ui/modals.rs#L3884-L3901)）、**`Path-Style` 开关**（[L3915](file:///home/wwwroot/mica-term-gpui/src/ui/modals.rs#L3915)）、**`自动同步` 开关**（[L3940](file:///home/wwwroot/mica-term-gpui/src/ui/modals.rs#L3940)）、**4 个数据范围复选框**（[L3958](file:///home/wwwroot/mica-term-gpui/src/ui/modals.rs#L3958)）：点击回调确实触发了，但它们修改的是**上一轮临时克隆出来的 `form.draft`**，随后调用 `window.refresh()`——下一帧立刻从尚未保存的 `ws.sync_config` 重新构造出一张全新 `SyncSettingsForm`，所有选中态、显隐字段（如切到腾讯云 COS 本应出现的 `Region` / `Bucket` 输入框）在 1 帧之内全部被打回默认的「坚果云 WebDAV」！
   - **`[测试连接]` 按钮**（[modals.rs](file:///home/wwwroot/mica-term-gpui/src/ui/modals.rs#L3719-L3762)）：点击后将旧 `form.testing` 置为 `true` 并 `window.refresh()`，重绘出的新表单 `testing` 又是 `false`（按钮连 `"测试中…"` 都不会保持）；更隐蔽的是，后台异步探测任务持有旧 `Rc<SyncSettingsForm>` 继续跑完后，把 `probe_result` 写进了**早已不在屏幕上的孤儿旧表单**，界面内联横幅永远不显示！
   - **`[保存并开启云同步]` 与 `[立即同步]` 按钮**：初始状态下 `enabled == false`，`[立即同步]` 被 `.disabled(!enabled)` 置灰不可点；`[修改同步主密码…]` 与 `[在此设备停用同步]` 被条件隐藏；而点 `[保存并开启云同步]` 时，由于输入框无法输入且每次重绘将 `password` 重置为 `""`，永远只会拿空主密码去调 `pair_sync` 报错失败。

3. **附带恶果：空历史快照或读取失败时的串行循环请求风暴**
   - `SyncSettingsForm::new` 末尾（[modals.rs](file:///home/wwwroot/mica-term-gpui/src/ui/modals.rs#L3673-L3678)）在渲染期间直接带副作用：只要 `sync_timeline.is_empty()` 且（`sync_config.enabled` 或 `sync_backups_dir.exists()`），就调用 `ws.refresh_sync_timeline`。
   - 当云端或本地保护点确实为空，或远端读取失败导致 `sync_timeline` 仍为空时，`refresh_sync_timeline` 结束回调执行 `window.refresh()` $\rightarrow$ 弹窗重建再次跑 `SyncSettingsForm::new` $\rightarrow$ 再次看到 `sync_timeline.is_empty()` $\rightarrow$ **再次发起下一轮本地/云端列表请求**，形成串行死循环！

---

## 二、深层全链路排查：仅修好 `OnceCell` 还不够！另外 9 项联动缺陷（R2～R10）

如果只把 `OnceCell` 套一层 `Rc<OnceCell<_>>`，表面能打字了，但紧接着就会撞上以下 **9 处由 AGY × Codex 联合核实的真实缺陷**：

| 编号 | 严重度 | 病灶模块与精确位置 | 根因机制与真实故障表现 |
| :---: | :---: | :--- | :--- |
| **R2** | **高** | **非持久组件模型与工作区状态通知断层**<br>[modals.rs](file:///home/wwwroot/mica-term-gpui/src/ui/modals.rs#L3624-L3636)<br>[workspace.rs](file:///home/wwwroot/mica-term-gpui/src/ui/workspace.rs#L1402-L1414)<br>[workspace.rs](file:///home/wwwroot/mica-term-gpui/src/ui/workspace.rs#L1568-L1571)<br>[workspace.rs](file:///home/wwwroot/mica-term-gpui/src/ui/workspace.rs#L1834-L1888) | ① `gpui_base::Root` 中 `MicaWorkspace` 与承载弹窗层的 `WindowState` 是并列兄弟视图；`SyncSettingsForm` 不是独立的 GPUI `Entity`（未实现 `Render`、未 `cx.observe(&workspace)`）。<br>② `run_sync_operation` 启动置 `Syncing`、`refresh_sync_timeline` 启动置 `sync_timeline_loading = true`、`report_sync_error` 报错等路径仅调用了 `MicaWorkspace` 的 `cx.notify()`（`schedule_sync` 自身甚至未调 `notify`），未直接驱动弹窗子视图刷新，极易出现点击后按钮不切“进行中/正在读取”状态。<br>③ 将渲染期 I/O（读凭据库、拉取历史快照）塞在渲染闭包惰性初始化中违反了 `WindowExt::open_dialog` “保持 builder 纯净幂等”的契约。 |
| **R3** | **高** | **模态框 `deferred` 层级遮挡吐司通知 + `Locked` 状态误判污染**<br>[workspace.rs](file:///home/wwwroot/mica-term-gpui/src/ui/workspace.rs#L1519-L1534)<br>[modals.rs](file:///home/wwwroot/mica-term-gpui/src/ui/modals.rs#L3668)<br>[modals.rs](file:///home/wwwroot/mica-term-gpui/src/ui/modals.rs#L4004-L4050) | ① 核查 `gpui-base/src/dialog.rs:653` 与 `gpui-component/src/notification.rs:1058`：`Dialog` 走 `deferred(...).with_priority(10 + layer)`（GPUI 在全部普通层画完后才绘制 deferred 层），而 `NotificationList` 在普通层绘制——设置大弹窗（最高 `1080×688` + 全屏半透明遮罩）打开期间，`window.push_notification` 弹出的错误提示会被弹窗表面遮挡或压在暗色遮罩下！<br>② `report_sync_error` 把 `MissingMasterKey` 与 `InvalidMasterPassword` 一刀切映射为全局 `SyncUiStatus::Locked`（固定文案“同步已锁定，请填写当前主密码并保存以解锁”）：导致**从未启用同步的新用户**漏填密码点保存后，未启用的工作区也被污染成 `Locked`（资产库胶囊长期挂着黄牌“同步待处理”）；**已解锁设备**在设置页试错密码也会覆盖掉原本健康的缓存状态，且吞掉了“主密码不匹配”的精确报错！<br>③ 主密码输入框硬编码 placeholder `"已解锁的设备可留空"`，在首次未绑定设备及真正 `Locked` 设备上严重误导用户留空。<br>④ `保存同步`、`刷新历史快照` 与 `修改同步主密码` 弹窗均缺少按钮旁就地 `error_banner_el` 错误展示；`open_rotate_sync_password` 甚至在密码非空时**先 `close_dialog` 关窗再发起可能失败的异步改密**。 |
| **R4** | **高** | **保存语义与卡片布局上下倒置，离线无法关闭自动同步**<br>[modals.rs](file:///home/wwwroot/mica-term-gpui/src/ui/modals.rs#L3831)<br>[modals.rs](file:///home/wwwroot/mica-term-gpui/src/ui/modals.rs#L3920-L3972) | ① 偏好设置的“外观与主题”“通用与终端”两页中，所有 `Switch` / `Checkbox` 均为点击即时落盘生效；唯独云同步页把卡片 3「同步策略与数据范围」（`自动同步` 开关 + 4 个范围勾选）放在卡片 2 `[保存并开启云同步]` 按钮**下方**，且卡片 3 没有任何保存按钮——用户切换后关窗即丢失。<br>② 当前唯一保存入口是走网络的 `pair_sync`（`setup_or_pair_vault`），仅在远端请求 `Ok` 后才更新 `ws.sync_config`（[workspace.rs](file:///home/wwwroot/mica-term-gpui/src/ui/workspace.rs#L1667)），导致**断网/云端故障时用户连关闭“自动同步”轮询都做不到**！<br>③ `本机设备名` 输入框放在卡片 1「同步状态与快捷操作」内，紧挨其下的 `[立即同步]` 却只读 `ws.sync_config` 旧配置，改完设备名点立即同步完全无效。 |
| **R5** | **中高** | **预设切换误清凭据、旧探测串写与密码残留锁死**<br>[modals.rs](file:///home/wwwroot/mica-term-gpui/src/ui/modals.rs#L3719-L3762)<br>[modals.rs](file:///home/wwwroot/mica-term-gpui/src/ui/modals.rs#L3888-L3900)<br>[engine.rs](file:///home/wwwroot/mica-term-gpui/src/sync/engine.rs#L267-L275) | ① 切换云厂商预设时直接将 `user` 与 `secret` 置空：已配置好腾讯云 COS 的用户点一下阿里云 OSS 看一眼字段再点回腾讯云 COS，原有的 AccessKey / SecretKey 和自定义 Endpoint 就全被清空了；反之若在 WebDAV 下直接把 Endpoint 改成第三方新地址，自动回填的原服务 `secret` 仍留在输入框里可能随探测发往新地址。<br>② `test_connection` 异步回写时未比对请求发起时的配置快照/世代号，慢请求返回会覆盖新目标的状态。<br>③ `pair_sync` 或 `rotate_sync_password` 成功后未清空父表单 `password` 输入框、也未自动刷新 `sync_timeline`：一旦用户先填 `pass1` 配对成功，再通过子窗把主密码改成 `pass2`，父表单 `password` 框里残留的 `pass1` 会在下次点保存时优先于缓存新密钥参与校验（[engine.rs](file:///home/wwwroot/mica-term-gpui/src/sync/engine.rs#L268)），直接触发 `InvalidMasterPassword`！<br>④ 当设备处于 `Locked` 缺主密钥态时，`[修改同步主密码…]` 按钮仍可点击（`!busy && enabled`），点完提交必报缺旧密钥错。 |
| **R6** | **中高** | **`Dialog` 默认 `Enter` 确认关窗陷阱（波及设置主窗、改密窗与回滚确认窗）**<br>[modals.rs](file:///home/wwwroot/mica-term-gpui/src/ui/modals.rs#L143-L173)<br>[modals.rs](file:///home/wwwroot/mica-term-gpui/src/ui/modals.rs#L4004-L4050)<br>[modals.rs](file:///home/wwwroot/mica-term-gpui/src/ui/modals.rs#L4174)<br>[modals.rs](file:///home/wwwroot/mica-term-gpui/src/ui/modals.rs#L5369-L5378) | `gpui_base::Dialog` 默认绑定 `enter -> Confirm` 且默认 `on_ok` 返回 `true` 关闭顶层弹窗：<br>① **偏好设置主窗**未设置 `.on_ok(|_, _, _| false)`，且点击左侧页签会主动 `tabs_focus.focus(window, cx)`——此时按一下回车键，整个偏好设置窗口会瞬间关闭！<br>② **修改同步主密码弹窗**既未设置首次自动聚焦输入框（`first_focus`），也未接线回车提交或拦截默认 `on_ok`——刚点开直接按回车，弹窗静默关闭但密码根本没改！<br>③ **完整回滚确认弹窗**（`open_confirm_dialog`）只在红色按钮 `on_click` 里执行回调而未覆写 `on_ok`——按回车窗口消失，用户以为已执行回滚，实际 0 次调用！ |
| **R7** | **高** | **切换云端金库时旧库墓碑/基线串扰 + 同库 `manifest` 丢失静默换绑**<br>[modals.rs](file:///home/wwwroot/mica-term-gpui/src/ui/modals.rs#L3688-L3703)<br>[workspace.rs](file:///home/wwwroot/mica-term-gpui/src/ui/workspace.rs#L1550-L1586)<br>[workspace.rs](file:///home/wwwroot/mica-term-gpui/src/ui/workspace.rs#L1751-L1755)<br>[engine.rs](file:///home/wwwroot/mica-term-gpui/src/sync/engine.rs#L257-L305) | ① `values()` 用原始字符串比对 `same_target`（未走 `NormalizedSyncTarget`，且漏比 `path_style` 与 `username_or_access_key`）：等价尾斜杠变动会误清草稿 `vault_id`；而同域名换账号/桶模式却可能误留旧 `vault_id`。<br>② **严重串库隐患**：用户从旧金库 A 切换到另一个已存在的金库 B 时，`run_sync_operation` 在连接远端前就用旧库 A 的 `self.sync_meta`（含旧库 `tombstones` 与 `last_commit_id`）提取了 `before` 快照传给 `setup_or_pair_vault`，直到远端合并发布**之后**才在 `apply_sync_result` 重置 `new_vault_meta`！这会导致旧库 A 的删除墓碑在首次接入新库 B 时误杀新库同 ID 资产（例如固定 ID 的内置命令片段 `builtin-snippet-*`），或拿旧库 `last_commit_id` 去读基线报错。<br>③ 当 `enabled == true && vault_id.is_some()`（已激活绑定同一目标）而远端 `manifest.json` 意外 `404` 缺失时，`setup_or_pair_vault` 的 `None` 分支会静默创建全新 `vault_id` 改绑本机，违反了 [11-计划篇](file:///home/wwwroot/mica-term-gpui/docs/11-cloud-sync-roadmap-plan.md#L38) “404 严禁静默重新建库”的约束。 |
| **R8** | **高** | **`redb` 提交后清理报错引发内存与数据库分叉 + 纯拉取 `UpToDate` 漏落盘**<br>[local_store.rs](file:///home/wwwroot/mica-term-gpui/src/sync/local_store.rs#L520-L535)<br>[workspace.rs](file:///home/wwwroot/mica-term-gpui/src/ui/workspace.rs#L1756-L1779)<br>[engine.rs](file:///home/wwwroot/mica-term-gpui/src/sync/engine.rs#L348-L355)<br>[engine.rs](file:///home/wwwroot/mica-term-gpui/src/sync/engine.rs#L417-L423) | ① **内存/数据库分叉**：`apply_merged_payload_to_local` 在 `store.commit_kv_batch` 原子提交成功并更新 `*meta = next` **之后**，调用 `remove_obsolete_assets(...)?`。若删除某个旧主题文件或旧凭据偶发失败，`?` 直接返回 `Err`，导致 `MicaWorkspace::apply_sync_result` 提前中断，**内存里的 `self.hosts` / `keychain` / `snippets` / `settings` 仍停留在旧状态，而 `redb` 和 `self.sync_meta` 已前进到新版本**！下一轮同步会把内存残留的已删旧主机当成“用户新加的主机”重新推回云端复活！<br>② **纯拉取短路漏应用**：`execute_sync_round`（[engine.rs](file:///home/wwwroot/mica-term-gpui/src/sync/engine.rs#L350-L354)）当 `bundle.commit_id == manifest.head_commit_id` 时仅检查 `if !merged.needs_push` 就返回 `UpToDate`；若此时远端无需推送但 `merged.local_merged != round.local.payload`（例如范围扩展后只需拉取基线中已有的远端条目），本机将永远拿不到该数据却显示“已同步”。<br>③ **改密落盘顺序小瑕疵**：`rotate_vault_master_password`（[engine.rs](file:///home/wwwroot/mica-term-gpui/src/sync/engine.rs#L417-L422)）先覆盖 `cache_master` 新密钥、后写 `base_snapshot.mica.enc`，若中间写盘失败会留下“新密钥 + 旧密文基线”无法解密，调换两步顺序（先原子写新 `base` 再切 `cache_master`）即可天然消除。 |
| **R9** | **中** | **单飞调度器关停竞态、时间线整表连坐与 WebDAV 207 目录鉴权盲区**<br>[workspace.rs](file:///home/wwwroot/mica-term-gpui/src/ui/workspace.rs#L1402-L1422)<br>[workspace.rs](file:///home/wwwroot/mica-term-gpui/src/ui/workspace.rs#L1667-L1704)<br>[workspace.rs](file:///home/wwwroot/mica-term-gpui/src/ui/workspace.rs#L1809-L1828)<br>[engine.rs](file:///home/wwwroot/mica-term-gpui/src/sync/engine.rs#L481-L488)<br>[webdav.rs](file:///home/wwwroot/mica-term-gpui/src/sync/webdav.rs#L179-L190) | ① 手动同步飞行期内若发生本地编辑，完成回调只看 `ws.sync_config.enabled` 就调 `schedule_sync` 排入 5s 自动同步，无视了 `auto_sync == false`。<br>② `disable_sync` 未设配置世代号：若停用瞬间恰好有后台轮询在途（或异常路径重入），旧任务返回时 `ws.sync_config = config` 会把已停用的同步重新改回 `enabled = true`。<br>③ `schedule_sync` 无条件将状态设为 `PendingPush`，会把 `Locked` / `Error` 覆盖成 `PendingPush`，导致资产库胶囊从“打开设置修复”误变为“直接后台同步”。<br>④ `load_snapshot_timeline` 串行打开历史快照时，仅忽略 `CorruptedSnapshot`，若单个历史快照触发其他错误会直接 `return Err` 拖垮整张历史列表。<br>⑤ `WebDavBackend::list_objects`（`PROPFIND Depth: 1`）遇到目录自身 `<d:response>` 返回 `403 Forbidden` 时直接 `continue` 跳过并返回 `Ok(vec![])`，把权限拒绝伪装成空目录。 |
| **R10** | **中** | **空凭据无前置拦截 & UI 集成测试存在致命盲区**<br>[backend.rs](file:///home/wwwroot/mica-term-gpui/src/sync/backend.rs#L60-L73)<br>[settings_ui.rs](file:///home/wwwroot/mica-term-gpui/tests/settings_ui.rs#L374)<br>[settings_ui.rs](file:///home/wwwroot/mica-term-gpui/tests/settings_ui.rs#L490-L513) | ① `build_sync_client` 对坚果云 WebDAV 与全部 S3 预设未校验 `username_or_access_key` / `password_or_secret_key` 非空，空填直接点“测试连接”也会发出空 Basic / 空 AK 的无效网络请求；且 `EmptyReady` 文案写“远端目录为空”，实际上仅确认目录可访问且尚无 `manifest.json`。<br>② [tests/settings_ui.rs](file:///home/wwwroot/mica-term-gpui/tests/settings_ui.rs#L490-L513) 虽然遍历了 `SettingsTab::Sync`，但开启了 `cx.set_reduce_motion(true)` 跳过了入场动画帧，且**只点击了右上角空白标题区与 `×` 关闭按钮**，从未点击过同步页内哪怕 1 个输入框、1 个预设按钮、1 个开关或复选框，致使 `R1` 整页瘫痪未能被测试捕获！ |

---

## 三、AGY 反过度防御监督结论（哪些必改、哪些坚决不搞）

遵循「最小完整改动、单一事实源、严禁静默吞错、拒绝复杂仪式」原则，AGY 对联合审查中浮现的所有改法进行了严格过滤：

| 议题 | 审定结论 | 理由说明 |
| :--- | :---: | :--- |
| 将 `SyncSettingsForm` 升级为持久 `Entity<SyncSettingsView>` + `cx.observe(&workspace)` | **必改（核心底座）** | 代码量与原结构体相当，不仅彻底根治 `R1` 输入框失焦与按钮回弹，还一举消除 `RefCell`/`Cell`/`OnceCell` 内部可变性噪音与 `R2` 通知断层，100% 复用项目既有 `ShortcutRecorder` 与 `TerminalPaneView` 模式。 |
| `自动同步` 改为本机偏好即时生效；`本机设备名` 与 `4 个数据范围` 纳入连接配置卡片统一提交 | **必改（极简正交）** | 既让用户离线也能秒关自动同步、消除“卡片下方没保存按钮”的困惑，又**无需新增 `LocalSyncMeta.applied_scopes` 持久化迁移字段**，保持配对与范围合并契约最小闭环。 |
| 弹窗就地 `error_banner_el` + `Dialog::on_ok(|_, _, _| false)` + 改密窗回车单次提交且失败不关窗 | **必改（体验闭环）** | 零新组件，直接复用 `modals.rs` 现成 `error_banner_el` 与 `first_focus` 模式，彻底解决吐司被模态层遮挡和按回车误关窗问题。 |
| 跨 `vault_id` 切换时隔离旧库 `LocalSyncMeta`，同目标已启用绑定遇 `manifest 404` 明确报错 | **必改（数据安全）** | 仅需在 `setup_or_pair_vault` 识别到 `manifest.vault_id != old_vault_id`（或重开新库）时改用干净提取态，10 余行代码即可根绝跨库墓碑误删数据；同时保持 `!enabled` 停用态保留 `vault_id` 以确保本地备份仍可解密恢复。 |
| `apply_merged_payload_to_local` 提交后清理失败降级为 `cleanup_warning` 返回，不阻断内存快照更新 | **必改（消除分叉）** | 与 `PublishedCommit.prune_error` 完全同构，几行改动即可保证 `redb` 已提交后内存与数据库永不分叉。 |
| 引入多阶段崩溃恢复 WAL 日志表、候选主密钥状态机或全量事务前资产快照回滚器 | **坚决剔除（过度防御）** | 违反 [11-计划篇](file:///home/wwwroot/mica-term-gpui/docs/11-cloud-sync-roadmap-plan.md#L36) 工程准则。改密只需调整为“先原子写新 `base_snapshot.mica.enc`，再更新 `cache_master`”两行顺序即可消除半残态，无需发明复杂的持久化重放状态机。 |
| 推翻现有加密信封格式、`AWS4-HMAC-SHA256` 签名器或三路合并核心算法 | **坚决剔除（无病呻吟）** | 现有 `crypto.rs`、`s3.rs`、`merge.rs` 架构清晰且单测完备，仅在 `crypto.rs` 已认证读取入口补一行 `schema_version == SCHEMA_VERSION` 校验、在 `webdav.rs` 补目录自身非 200 状态传递即可。 |
