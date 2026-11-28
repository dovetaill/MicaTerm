# Mica Term GPUI（V2 精修）：源码级分步实施与自动化验收手册（实施篇）

> [!NOTE]
> **使用说明**：本手册与 [05-原因篇](file:///home/wwwroot/mica-term-gpui/docs/05-titlebar-launcher-marquee-root-causes.md)、[06-方案篇](file:///home/wwwroot/mica-term-gpui/docs/06-rex-minimal-ux-marquee-design.md)、[07-计划篇](file:///home/wwwroot/mica-term-gpui/docs/07-refinement-roadmap-plan.md) 配套，逐阶段落实到具体文件、数据结构、函数签名、事件流状态机与测试断言。待您审阅确认后，将严格按本手册执行编码与交叉复审。

---

## Stage 1：千机秒搜级「命令与主机启动器」与资产渲染解耦

### 1.1 启动器分类、加权评分与分页模型（[src/ui/workspace.rs](file:///home/wwwroot/mica-term-gpui/src/ui/workspace.rs) & [src/ui/mod.rs](file:///home/wwwroot/mica-term-gpui/src/ui/mod.rs)）
1. **定义局部键盘动作与分类枚举**：
   - 在 `src/ui/workspace.rs` 定义 GPUI Actions：
     ```rust
     gpui_kit::actions!(
         mica_launcher,
         [
             LauncherConfirmSplitHorizontal,
             LauncherConfirmSplitVertical,
             LauncherNextCategory,
             LauncherPrevCategory,
         ]
     );

     #[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
     pub enum LauncherCategory {
         #[default]
         All,
         Hosts,
         Snippets,
         Commands,
     }
     ```
   - 在 [src/ui/mod.rs](file:///home/wwwroot/mica-term-gpui/src/ui/mod.rs) 的 `register_keybindings(cx)` 中（位于 `gpui_kit::init(cx)` 之后，覆盖 `Input` 默认的无操作 `shift-enter`），面向 `"MicaLauncher > Input"` 上下文绑定：
     - `shift-enter` $\rightarrow$ `LauncherConfirmSplitHorizontal`
     - `alt-enter` $\rightarrow$ `LauncherConfirmSplitVertical`
     - `tab` $\rightarrow$ `LauncherNextCategory`
     - `shift-tab` $\rightarrow$ `LauncherPrevCategory`
2. **启动器状态与内存候选快照（消除逐键递归遍历与引用环）**：
   - 在 `MicaWorkspace` 中替换原单布尔字段为内聚状态结构：
     ```rust
     pub struct LauncherSessionState {
         pub open: bool,
         pub category: LauncherCategory,
         pub raw_query: String,
         pub host_page_limit: usize, // 默认 50，点击“加载更多”每次 +50
         pub restore_focus: Option<FocusHandle>,
         pub cached_hosts: Vec<LauncherHostCandidate>, // 打开面板或资产变更时构建一次
         pub rendered_actions: Vec<Vec<PaletteAction>>, // 与当前安装的 CommandGroup 严格 1:1 对应
     }
     ```
   - `LauncherHostCandidate` 预计算 `id`、`name`、`name_lower`、`endpoint`、`host_lower`、`folder_path`、`folder_lower`、`env_tag`、`search_blob`、`recent_rank: Option<usize>`。
   - **前缀解析与分类归一纯函数** `parse_launcher_query(raw: &str, ui_cat: LauncherCategory) -> (LauncherCategory, &str)`：
     - 若 `raw` 以 `@` 开头 $\rightarrow$ `(LauncherCategory::Hosts, raw[1..].trim())`；
     - 若 `raw` 以 `>` 开头 $\rightarrow$ `(LauncherCategory::Commands, raw[1..].trim())`；
     - 若 `raw` 以 `/` 开头 $\rightarrow$ `(LauncherCategory::Snippets, raw[1..].trim())`；
     - 否则返回 `(ui_cat, raw.trim())`。
3. **单一候选构建与 `50` 条上限截断**：
   - **空查询 + `All` 分类**：依次生成：① `快捷开始`（`新建本地终端标签页`、`新建 SSH 主机连接…`）；② `最近连接`（最多 5 台）；③ `常用分组编排`（最多 3 个 `>=2` 台的分组网格动作 + 当主机总数 `> 5` 时提供 `PaletteAction::SwitchCategory(LauncherCategory::Hosts)` 行：`浏览全部 {total} 台主机…`）；④ `常用工具`（切换 SFTP、开启广播、打开资产库、打开偏好设置）。总行数恒定 $\le 18$ 行。
   - **非空查询（任意分类）**：对匹配项按相关性打分（名称完全相等 `1000` > 名称前缀 `800` > IP/端点前缀 `650` > 名称子串 `500` > 分组路径 `folder_path` 匹配 `350` > 环境标签/备注匹配 `200`，叠加 `recent_rank` 微调），排序后**在构造 `CommandItem` 之前截断至最多 `50` 条**。
   - **空查询 + `Hosts` 分类**：按树序展示前 `host_page_limit`（初始 `50`）台主机；若剩余 `rem > 0`，末尾追加 `PaletteAction::LoadMoreHosts`（`加载更多主机（已显示 50 / {total}）…`，触发后 `host_page_limit += 50` 且保持面板打开并定位到新首项）。
4. **接入 `Command` 组件细节**：
   - 使用 `.bordered(false).filterable(false)` + `.on_query(...)`（内部使用 `WeakEntity<MicaWorkspace>` 彻底消除引用环！）；
   - `.header(...)` 渲染左侧 4 枚分类胶囊与右侧 `[>_ 新建本地终端]` 快捷按钮；
   - `.footer(...)` 渲染左侧键盘提示（`↵ 打开 · ⇧↵ 水平分屏 · ⌥↵ 垂直分屏 · Tab 分类`），当当前高亮项对应单台主机 `PaletteAction::ConnectHostTab(hid)` 时，右侧同步浮现可点击的 `[◫ 水平分屏]` 与 `[⊟ 垂直分屏]` 微按钮；
   - 关闭/取消（`close_command_palette`）：优先恢复打开前记录的 `restore_focus`（若仍存活），否则回退到当前活动面板或工作区焦点。

### 1.2 消除 `VaultView` 重复收集与 $O(N^2)$ 克隆（[src/ui/vault_view.rs](file:///home/wwwroot/mica-term-gpui/src/ui/vault_view.rs)）
- 在 `VaultView::render` 中仅调用**一次** `collect_grouped_hosts`，将返回的 `ordered_ids` 转为 `Rc<[String]>` 共享切片传入 `render_hosts_section`、`render_host_grid_card` 与 `render_host_table_row`，消除每帧每卡克隆整份 `Vec<String>` 的 $O(N^2)$ 分配。

---

## Stage 2：固定极简顶栏、情境右栏与 SFTP 目标竞态修复

### 2.1 顶栏三段式重构（[src/ui/workspace.rs](file:///home/wwwroot/mica-term-gpui/src/ui/workspace.rs)）
1. **左端固定锚点区（`#titlebar-left-anchors`）**：
   - 包含两个固定尺寸（`size(px(28.0))`）的纯图标按钮，外加右侧 `1px × 14px` 分隔竖线：
     - `open-vault-hub-btn`：`Icon(LucideIcon::House)`，去掉 `"资产库"` 文字，`selected(in_vault)`，带无障碍标签与快捷键/说明 Tooltip；
     - `open-quick-connect-btn`：`Icon(LucideIcon::Search)`（或 `LucideIcon::Command`），去掉 `"连接…"` 文字，`selected(self.launcher.open)`，Tooltip 显示 `打开命令与主机面板 (Ctrl+Shift+P)`。
   - **删除**原左上角的 `toggle-left-sidebar` 按钮，**删除**原 `#workspace-tab-strip` 右侧尾随的 `new-local-tab-btn`、`open-quick-connect-btn`、`new-session-more-menu` 整个按钮组。
2. **中间自适应标签条 + 纯净拖拽留白**：
   - `#workspace-tab-strip` 保持 `.w_auto().min_w_0().overflow_x_scroll().track_scroll(&self.tab_scroll_handle)` 及标签间 `1px × 14px` 未选中分隔线契约（保持 `scroll_active_tab_into_view` 的 `ix * 2` 索引不变）；
   - `render_single_tab_pill`：挂载 `.on_aux_click`（仅当 `ev.button() == MouseButton::Middle` 时关闭该标签且若为后台标签不抢前台焦点）；通过 `group("ws-tab-pill")` 或标签自身悬停态控制 `20×20` 关闭按钮在 `is_active || hovered` 时显示图标，未激活未悬停时保持槽位透明不占位拦截；
   - `titlebar-drag-space` 保持 `flex_1().min_w(px(40.0)).h_full()`，完整保留 Windows `WindowControlArea::Drag`、Linux/macOS 客户端拖拽手势及窗口三键底部 `8px` `understrip_drag`，保持 `.track_focus` 留在 `#mica-workspace-stage` 绝不上移。
3. **右端情境感知纯图标工具组（`#titlebar-right-tools`）**：
   - `stop-live-broadcast-btn`：当 `broadcast_targets.is_some()` 时保持琥珀色警示胶囊常显；
   - `toolbar-snippets-btn`：**仅当 `!self.tabs.is_empty() && !in_vault` 时渲染**，改为 `size(px(28.0))` 纯图标 `LucideIcon::Code`（移除 `"片段"` 文字）；
   - `toggle-sftp-panel`：**仅当 `self.should_show_sftp_toolbar_entry(cx)` 为真时渲染**（条件：`!in_vault && active_tab_has_ssh_pane` **或** `sftp_panel.has_active_or_unread_failed_transfers()`），改为纯图标 `LucideIcon::FolderOpen`（活跃传输 `> 0` 时显示紧凑角标胶囊）；
   - `workspace-more-menu-btn`（固定在系统窗口三键内侧，`size(px(28.0))`，图标 `LucideIcon::SlidersHorizontal` 或 `Ellipsis`）：挂载 `.dropdown_menu_with_anchor(Anchor::TopRight, ...)`，内含：
     - `切换为浅色 / 深色模式 ({alt_theme_name})`
     - `左侧快捷抽屉 (Ctrl+Shift+B)`
     - （当前有 SSH 会话时）`右侧 SFTP 文件面板 (Ctrl+Shift+S)`
     - 分隔线 + （当 `self.settings.debug_logging` 开启时）`查看运行诊断日志…`
     - `偏好设置… (Ctrl+,)`

### 2.2 SFTP 情境收展、上传前目标锁定与队列修复（[src/ui/sftp_panel.rs](file:///home/wwwroot/mica-term-gpui/src/ui/sftp_panel.rs) & [src/ui/workspace.rs](file:///home/wwwroot/mica-term-gpui/src/ui/workspace.rs)）
1. **派生有效可见性（不篡改持久化 `settings.show_sftp_panel`）**：
   - 新增 `MicaWorkspace::effective_sftp_panel_open(&self, cx: &App) -> bool`：当且仅当 `self.settings.show_sftp_panel && self.center_mode == WorkspaceCenterMode::Terminals && self.active_tab_has_ssh(cx)` 时为 `true`。
   - 在切换标签、切换 `center_mode` 或手动点击 `toggle_sftp_panel` 时，统一调用 `sync_sftp_state(window, cx)`：仅在面板有效可见性或绑定目标 `(binding, dir)` 实际变化时触发一次 `load_directory`，杜绝重复请求与闪烁。
2. **修复上传异步选择器目标漂移竞态**：
   - 在 `trigger_upload_files` 与 `trigger_upload_folders` 弹出 `cx.prompt_for_paths` **之前**，立即获取并克隆当前 `(service, target)` 快照；待文件框返回路径列表后，直接将该快照传入重构后的 `enqueue_upload_paths_for_target(service, target, paths, dest_dir_override, window, cx)`，确保哪怕选文件期间切了标签，文件也严格传往发起时的目标主机与目录！
3. **传输队列保活与精确清理**：
   - 将队列渲染顺序调整为：`Running` / `Queued` / `Failed` 优先展示，不再因 `.take(8)` 截掉正在运行或报错的任务；「清理已完成」按钮严格只移除 `TransferStatus::Completed` 记录，并为失败条目提供悬浮完整错误信息与单项移除按钮。
4. **偏好设置保存报错反馈与过期文案更新（[src/ui/modals.rs](file:///home/wwwroot/mica-term-gpui/src/ui/modals.rs)）**：
   - 新增辅助方法 `MicaWorkspace::persist_settings(&self, window: Option<&mut Window>, cx: &mut App)`：当 `self.store.save_settings(&self.settings)` 失败时推送 `Notification::error`；
   - 更新 `modals.rs:3851` 与 `4736` 中指向旧顶栏太阳/月亮和顶栏日志按钮的说明文字，对齐新工作区菜单 `[⋯]`。

---

## Stage 3：左边缘感应「自动隐藏悬浮抽屉（Edge-Peek Drawer）」

### 3.1 移出 `h_resizable` 文档流并实现悬浮状态机（[src/ui/workspace.rs](file:///home/wwwroot/mica-term-gpui/src/ui/workspace.rs)）
1. **主舞台布局纯净化**：
   - `MicaWorkspace::render` 中的 `body` 仅处理中央舞台与可选右侧 SFTP（`!effective_sftp_open` 时直接单容器渲染中央舞台；开启时固定使用双栏 `h_resizable("main-layout-cr")`）。左侧抽屉**彻底脱离 `h_resizable`**，终端列宽从此与左侧栏完全解耦！
   - 兼容旧配置：若用户旧 `workspace.redb` 中 `show_left_sidebar == true`，启动时仅将其映射为初始内存态 `drawer_pinned = false, drawer_open = false`（或首次温和重置 `show_left_sidebar = false`），默认进入零挤压自动隐藏态。
2. **抽屉内存态与保活机制**：
   ```rust
   pub struct LeftDrawerRuntime {
       pub open: bool,
       pub pinned: bool,
       pub active_popup_count: usize, // DropdownMenu / ContextMenu 存活计数
       pub hover_inside: bool,
       pub peek_timer: Option<gpui_kit::Task<()>>,
       pub hide_timer: Option<gpui_kit::Task<()>>,
   }
   ```
   - **边缘感应条（`#left-drawer-edge-sensor`）**：当 `!drawer.open && self.center_mode == WorkspaceCenterMode::Terminals` 时，在 `#mica-workspace-stage` 内部左缘挂载 `absolute().left(px(2.0)).top(px(36.0)).bottom(px(16.0)).w(px(10.0))`（严格避开 Windows `0..8px` `HTLEFT` 缩放边与终端 `28px` 面板头！），中央绘制一条 `3px × 32px` 圆角微光指示条：
     - 鼠标移入持续 `140ms`（或直接左键单击该细条）：置 `drawer.open = true`（不抢夺当前活动终端键盘焦点！）；
     - 按下 `ToggleLeftSidebar`（`Ctrl+Shift+B` / `Cmd+B`）：切换 `drawer.open`，打开时自动聚焦 `sidebar_search_input`。
   - **智能自动收起条件**：
     - 当 `!drawer.pinned` 时：
       1. 在抽屉中成功触发 `connect_host_*` / `connect_hosts_*` 或 `run_snippet_*` 后，立即置 `drawer.open = false`；
       2. 鼠标在右侧终端舞台按下（通过非拦截捕获观察，不调 `stop_propagation`），立即置 `drawer.open = false`，同一次点击原样落入终端；
       3. 鼠标移出抽屉（`on_hover(false)`）：启动 `220ms` 延迟检查——仅当到期时 `!hover_inside && active_popup_count == 0 && !sidebar_search_input.is_focused(window) && !pinned` 才置 `drawer.open = false`；
       4. 在抽屉内打开 `DropdownMenu`（通过 `.on_open_change` 增减 `active_popup_count`）或 `ContextMenu`（在菜单构建闭包订阅 `DismissEvent` 增减 `active_popup_count`），菜单存活期间绝不自动收起，关闭后自动触发一次收起复核。

### 3.2 抽屉内部视觉弱化与搜索空态修正（[src/ui/sidebar.rs](file:///home/wwwroot/mica-term-gpui/src/ui/sidebar.rs)）
- 顶部改为轻量化紧凑单行头：紧凑三段标签 + `[+]` 新建 + `[📌]`（`Pin` / `PinOff`）固定切换按钮；
- 修正主机/片段/凭据列表空态：当 `sidebar_query` 非空且过滤结果为空时，渲染“未找到匹配项”与一键「清空搜索」按钮，不再误显示“尚无已保存的 SSH 服务器”。

---

## Stage 4：通用鼠标矩形框选（Marquee）与全界面视觉精修

### 4.1 扩展共享多选模型与框选几何引擎（[src/ui/selection.rs](file:///home/wwwroot/mica-term-gpui/src/ui/selection.rs) & 新建 `src/ui/marquee.rs`）
1. **在 `src/ui/selection.rs` 新增框选合并纯函数**：
   ```rust
   #[derive(Debug, Clone, Copy, PartialEq, Eq)]
   pub enum MarqueeModifierMode {
       Replace,      // 无修饰键：用框内命中项替换
       Additive,     // Shift：base ∪ hit_ids
       ToggleInvert, // Ctrl / Cmd：base △ hit_ids（对称差，严格基于起拖前快照 base！）
   }

   impl ListSelection {
       pub fn apply_marquee(
           &mut self,
           base: &ListSelection,
           ordered_ids: &[String],
           hit_ids: &[String],
           mode: MarqueeModifierMode,
       ) { ... }
   }
   ```
2. **新建轻量共享组件状态 `src/ui/marquee.rs`（约 180 行，供 `VaultView` 与 `SftpPanelView` 共用）**：
   ```rust
   pub struct MarqueeState {
       pub scroll_handle: gpui_kit::ScrollHandle,
       pub item_bounds: Rc<RefCell<Vec<(String, Bounds<Pixels>)>>>, // 每帧 prepaint 刷新窗口坐标
       gesture: Option<MarqueeGesture>,
       suppress_next_click: bool,
       auto_scroll: gpui_kit::component::scroll::AutoScroll,
   }
   ```
   - **起拖判定**：仅在视口容器收到真实 `MouseDownEvent(Left)`（排除滚动条与内部显式 `.stop_propagation()` 按钮）时记录 `press_window_pt`、`anchor_content_pt = window_pt - viewport.origin - scroll_handle.offset()`、`base_selection = current_selection.clone()` 与修饰键模式，`exceeded_threshold = false`。
   - **拖拽跟踪与 `AutoScroll`**：
     - 当 `gesture.is_some()` 时，挂载 `0×0` 捕获级 `canvas` 跟踪 `MouseMoveEvent` 与 `MouseUpEvent`（并在窗口失焦或目录 `nav_seq` 切换时自动 `cancel()`）；
     - 位移 `hypot(dx, dy) >= 5.0` 时置 `exceeded_threshold = true` 与 `suppress_next_click = true`，开始计算内容空间选框 `Bounds::from_corners(anchor_content_pt, cur_content_pt)`，将 `item_bounds` 换算至同一内容坐标系执行 `intersects` 得到 `hit_ids`，调用 `selection.apply_marquee(...)`；
     - 调用 `AutoScroll::compute_delta(ev.position.y, viewport_bounds)` 驱动 `self.auto_scroll.set(...)`：每 `16ms` tick 更新 `scroll_handle.set_offset(...)`（夹紧在 `[-max_offset.y .. 0.0]`）并用最新指针重算选框，确保滚屏期间选框实时延伸；
     - **选框绘制**：在视口 `.relative().overflow_hidden()` 外壳顶层叠加绝对定位非交互选框层（`border_1().border_color(primary.opacity(0.78)).bg(primary.opacity(0.12)).rounded(px(4.0))`）。
   - **松手防误清选**：提供 `marquee.consume_post_drag_click() -> bool`，在卡片/文件行及 `blank_hit_area` 的 `on_click` 入口首行调用——若返回 `true` 则直接 `return`，完美阻断拖拽结束时的合成单击！

### 4.2 接入 `VaultView` 与 `SftpPanelView` 并完成全界面视觉精修
1. **`VaultView`（[src/ui/vault_view.rs](file:///home/wwwroot/mica-term-gpui/src/ui/vault_view.rs)）**：
   - 将滚动区改为 `.overflow_y_scroll().track_scroll(&vault_marquee.scroll_handle)` + 外层 `.vertical_scrollbar(&vault_marquee.scroll_handle)`，接入 `MarqueeState`（仅登记真实主机卡片与表格行，排除顶部最近连接快捷条与分组标题）；
   - 合并双层头部为单行清爽工具栏（搜索框改为 `flex_1().min_w(px(160.0)).max_w(px(320.0))` 自适应）；底部内边距固定为 `pb(px(88.0))`；
   - 移除卡片与表格行常显的带边框 `[连接]` 按钮，改为悬停/聚焦显隐紧凑图标按钮（连接、水平分屏），处于多选态（`selection.len() >= 2` 或自身被选中）时显示清晰勾选徽章；对齐分组标题台数展示。
2. **`SftpPanelView`（[src/ui/sftp_panel.rs](file:///home/wwwroot/mica-term-gpui/src/ui/sftp_panel.rs)）**：
   - 将 `#sftp-entries-scroll` 改为显式 `ScrollHandle` + `MarqueeState`（与既有 `.drag_over::<ExternalPaths>` / `.on_drop` 并存）；
   - 将文件行重构为 `30px` 高单行高净度布局：`[类型图标] [文件名 (truncate)] [右对齐大小] [悬停下载按钮]`；面板底部新增一行轻量选中摘要栏（选中 1 项时展示 `权限 · 属主 · 修改时间`，选中多项时展示 `已选 N 项 · 合计大小`）。
3. **`TerminalPaneView`（[src/ui/terminal_view.rs](file:///home/wwwroot/mica-term-gpui/src/ui/terminal_view.rs)）**：
   - 使用 `ensure_readable_fg` 基于当前面板 `snapshot.background` 计算 `28px` 面板头标题与按钮颜色，彻底修复跨主题明暗反差下的文字隐身问题。

---

## 五、全量自动化测试与编译验收清单

1. **新增与升级单元测试（`cargo test --locked`）**：
   - `ui::selection::tests`：验证 `ListSelection::apply_marquee` 的 `Replace`、`Additive (Shift)`、`ToggleInvert (Ctrl/Cmd)`（含反复拖进拖出同一条目不乱翻、保持视觉顺序与锚点正确性）；
   - `ui::marquee::tests`：验证滚动偏移为负值时的内容坐标矩形相交几何计算、`5px` 死区过滤与 `consume_post_drag_click` 防清选语义；
   - `ui::workspace::tests`：验证启动器前缀解析（`@`、`>`、`/`）、100 与 1000 台嵌套分组主机的权重排序与 `50` 条上限截断、翻页展开第 51+ 台主机，以及 SFTP 情境可见性与上传目标快照不变性。
2. **升级 Headless UI 集成测试（[tests/settings_ui.rs](file:///home/wwwroot/mica-term-gpui/tests/settings_ui.rs)）**：
   - **固定顶栏零跳动断言**：在 `0`、`1`、`15` 个标签及关闭标签全过程中，断言左端 `[⌂]` 与 `[⌘]` 按钮的真实 `Bounds` 像素坐标严格恒定不变；验证点击 `[⌘]` 打开启动器 $\rightarrow$ 点击页头 `新建本地终端` 新增标签闭环；验证鼠标中键关闭后台标签不改变当前活动标签焦点；
   - **悬浮抽屉零重排断言**：验证开合左缘悬浮抽屉、切换 `Pin` 图钉前后，底层终端分屏 `last_grid_bounds()` 与 `session.dimensions()`（`cols, rows`）100% 恒定不变；
   - **框选端到端交互断言**：在 Headless 窗口中派发真实 `MouseDown -> MouseMove (跨多张主机卡片 / 多个 SFTP 文件行) -> MouseUp` 事件序列，断言多选集合准确命中且松手后不被清空！
3. **双平台构建验收**：
   - Linux 原生构建与测试：`cargo test --locked` 全绿零警告；
   - Windows x86_64 交叉构建：`./build-win-64.sh --skip-publish` 零错误通过。
