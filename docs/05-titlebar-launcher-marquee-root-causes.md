# Mica Term GPUI（V2 精修）：顶栏拥挤跳动、百机面板失控、侧栏/右栏冗余、框选缺失与 UI 细节根因全景诊断（原因篇）

> [!IMPORTANT]
> **文档定位**：本文档由 **Antigravity (AGY) × Codex (`gpt-6.2-astra`)** 基于当前代码基线（`refactor/gpui` @ `87188caebe8da`）与锁定依赖（`gpui-kit / gpui-component 0.10.0`、`gpui-pre 0.3.12` 及 `patches/gpui-pre-windows`）只读联合排查产出。当前阶段**未修改任何业务代码**。
> 配套文档：
> - 方案篇：[06-rex-minimal-ux-marquee-design.md](file:///home/wwwroot/mica-term-gpui/docs/06-rex-minimal-ux-marquee-design.md)
> - 计划篇：[07-refinement-roadmap-plan.md](file:///home/wwwroot/mica-term-gpui/docs/07-refinement-roadmap-plan.md)
> - 实施篇：[08-step-by-step-execution-spec.md](file:///home/wwwroot/mica-term-gpui/docs/08-step-by-step-execution-spec.md)

---

## 一、为什么顶部菜单栏依然显得拥挤、重复别扭，还会跟着标签“左右乱跳”？

对照 **Superlogical Rex** 的克制顶栏美学，当前顶栏（[workspace.rs](file:///home/wwwroot/mica-term-gpui/src/ui/workspace.rs#L4405-L4679)）存在 **4 条直接成因**：

| 编号 | 体感病灶 | 精确源码位置 | 代码级根因机制剖析 |
| :---: | :--- | :--- | :--- |
| **T1** | **新建按钮组紧跟标签滚动条，每增删一个标签就水平横跳** | [workspace.rs](file:///home/wwwroot/mica-term-gpui/src/ui/workspace.rs#L4469-L4568)<br>[settings_ui.rs](file:///home/wwwroot/mica-term-gpui/tests/settings_ui.rs#L375-L382) | `new-local-tab-btn`（`+`）、`open-quick-connect-btn`（`⌘ 连接…`）、`new-session-more-menu`（`▾`）三个按钮被包裹在一个 `h_flex` 中，作为兄弟节点放在了 `.w_auto()` 的 `#workspace-tab-strip` **右侧**。由于 `#workspace-tab-strip` 宽度随标签数量动态伸缩：0 个标签时这 3 个按钮贴在最左端；每新建 1 个标签，整组 3 个按钮就向右跳移约 `160~220px`，破坏肌肉记忆。 |
| **T2** | **三个“新建/打开”入口职责高度重叠，视觉冗杂** | [workspace.rs](file:///home/wwwroot/mica-term-gpui/src/ui/workspace.rs#L4500-L4567) | `+` 执行「新建本地终端」；`⌘ 连接…` 打开的命令面板里已包含「新建本地终端」「新建 SSH 主机」「生成 SSH 密钥」；而右侧紧挨着的 `▾`（更多新建选项）下拉菜单里**又把「新建本地终端」「新建 SSH 主机…」「生成新 SSH 密钥对…」完完整整重复列了一遍**！三个入口做着同一件事，占用近 `120px` 横向空间且带中英文混杂文字，显得繁琐累赘。 |
| **T3** | **左上角双“资产”入口概念打架，空标签态 5 颗按钮挤成一团** | [workspace.rs](file:///home/wwwroot/mica-term-gpui/src/ui/workspace.rs#L4419-L4468) | 左端固定放置了带文字的 `[⌂ 资产库]` 胶囊按钮 + `[◧]`（显隐紧凑侧栏）按钮 + `1px` 竖线。两者在用户心智中都是“看我的主机和片段”，并排出现令人困惑；且启动无标签时，左上角瞬间堆叠 `[⌂ 资产库] [◧] │ [+] [⌘ 连接…] [▾]` 共 **5 个交互控件**，完全背离 Rex 的留白感。 |
| **T4** | **右上角低频按钮与场景无关按钮常驻堆砌（“右上角那一大坨”）** | [workspace.rs](file:///home/wwwroot/mica-term-gpui/src/ui/workspace.rs#L4572-L4679) | 右侧工具栏在窗口控制三键左侧常驻平铺了：`[>_ 片段]`（图标+文字）、`[◨ SFTP]`（图标+文字）、`[☀/☾]`（日夜模式切换）、`[>_]`（调试日志，开启时）、`[⚙]`（偏好设置）共 **4~6 枚混合形态按钮**：<br>① **频率错配**：「切换日间/夜间」与「偏好设置」属于典型低频操作，却占据黄金常驻位；<br>② **上下文盲目**：即便处于「资产库主页」或「纯本地 PowerShell/zsh 标签页」，右上角依然常驻挂着带文字的 `[◨ SFTP]` 与 `[>_ 片段]`；点开 SFTP 也只是占掉右侧 `344px` 显示一句“未绑定 SSH 会话”；<br>③ **图文混排失衡**：`片段`、`SFTP` 带中文标签，而 `☀`、`⚙` 为纯图标，视觉节奏割裂。 |

---

## 二、为什么「打开命令与主机面板」在 100+ 台主机下会列表爆炸、淹没底部且引发性能隐患？

经逐行追踪 [workspace.rs](file:///home/wwwroot/mica-term-gpui/src/ui/workspace.rs#L3410-L3648)、[vault_view.rs](file:///home/wwwroot/mica-term-gpui/src/ui/vault_view.rs#L1121) 与 `gpui-component 0.10.0` 的 `CommandState` 源码，发现 **5 个叠加问题**：

1. **`2N` 行乘法膨胀 + 无截断全量平铺**：
   - 在 [workspace.rs](file:///home/wwwroot/mica-term-gpui/src/ui/workspace.rs#L3450-L3477) 中，只要后台存在任意 1 个已打开标签（`!self.tabs.is_empty()`，哪怕用户当前正在看资产库），面板就会为**每一台主机生成 2 行**（`连接 {name}` + `分屏连接 {name}`），并为**每一条片段也生成 2 行**（`发送片段` + `广播片段`）。
   - 当用户拥有 **100 台主机 + 10 个分组 + 20 条片段** 时，面板无过滤默认态会一次性塞入：$5 + 10 + 200 + 40 + 11 = \mathbf{266}$ **行**！
2. **高频操作与工作区命令被死死压在列表最底部（第 250+ 行）**：
   - [workspace.rs](file:///home/wwwroot/mica-term-gpui/src/ui/workspace.rs#L3507-L3582) 将 `新建本地终端`、`新建 SSH 主机`、`开启广播`、`偏好设置` 全部放在第 4 组末尾。在 `max_h(360px)`（仅能展示约 9 行）的视口下，如果不保留顶栏 `+` 按钮，用户想点「新建本地终端」竟然要滚过 250 行主机才能看见！
3. **`CommandState::measure_rows` 全量同步测量瓶颈（Codex 核实组件源码）**：
   - 尽管 `gpui-component` 的 `Command` 使用 `v_virtual_list` 绘制，但其 `CommandState::measure_rows`（`gpui-component-0.10.0/src/command/state.rs:656-694`）在每次模型或查询变化时，会对**所有匹配行逐一执行同步 `layout_as_root` 测量高度**（而非仅测量可视区 9 行）。若在构建 `CommandItem` 前不对候选集做评分截断，百台至千台主机每次敲击按键都会在 UI 主线程测量数百乃至上千个元素节点。
4. **检索维度缺失、无相关性排序且嵌套了双层外框**：
   - 主机 `keywords` 未纳入所属文件夹路径 `folder_path`（输入分组名如 `生产` / `k8s` 搜不到组内主机）；且内置过滤仅做简单子串保留（`item.rs:115`），无前缀/主机名优先权重排序。
   - [workspace.rs](file:///home/wwwroot/mica-term-gpui/src/ui/workspace.rs#L3584-L3645) 未调用 `.bordered(false)`，导致 `Command` 自带的 `1px` 圆角边框与外层容器的 `.border_1().rounded(px(12.0))` 叠成生硬的**双层同心边框**，且 `56%` 浓黑遮罩过重。
5. **隐藏的内存环与平方级复制（Codex 交叉审查捕获）**：
   - [workspace.rs](file:///home/wwwroot/mica-term-gpui/src/ui/workspace.rs#L3600-L3616) 在 `Command::on_confirm` / `on_cancel` 闭包中捕获了强引用 `Entity<MicaWorkspace>`，而 `MicaWorkspace` 又持有 `Entity<CommandState>`，形成 `Workspace -> CommandState -> CommandModel -> Workspace` 强引用环；同时 `close_command_palette`（`L860`）无条件调用 `focus_active_pane`，若从资产库搜索框呼出面板按 `Esc` 取消会丢失原焦点。
   - 当面板浮在资产库之上时，背后 [vault_view.rs](file:///home/wwwroot/mica-term-gpui/src/ui/vault_view.rs#L1121) 每一轮渲染调用两次 `collect_grouped_hosts`，并向每张主机卡片/行克隆整份 `Vec<String>` `ordered_ids`（$O(N^2)$ 字符串克隆），在百台至千台主机下拖慢重绘。

---

## 三、为什么左侧菜单栏依然别扭、不会自动隐藏且挤压终端？

1. **仍采用 `h_resizable` 文档流挤压布局，触发真实 PTY `SIGWINCH`**：
   - [workspace.rs](file:///home/wwwroot/mica-term-gpui/src/ui/workspace.rs#L4896-L4930) 中，只要 `show_left_sidebar == true`，左栏就作为 `252px` 宽的 `resizable_panel` 插入水平分割组，并在 `main-layout-lc` / `main-layout-lcr` 与无左栏布局之间切换 `layout_key`。
   - 后果：① 每次开合左栏都会真实改变终端网格列数 `cols`，向远端 SSH / 本地 PTY 发送窗口大小变更信号导致 TUI / 日志刷屏重排；② 老用户 `workspace.redb` 中若曾保存 `show_left_sidebar: true`，升级后依然常驻霸占左侧 `252px`；③ 打开连接一台主机后左栏不会自动收起，必须手动再去点左上角按钮关闭。
2. **内部控件密度偏重 + 搜索空态文案误导**：
   - [sidebar.rs](file:///home/wwwroot/mica-term-gpui/src/ui/sidebar.rs#L209-L286) 在窄栏顶部塞入厚重的文字三段槽与带框输入框；且当搜索词无匹配时（`L584`），仍展示“尚无已保存的 SSH 服务器 + 新建主机按钮”，未区分“空资产库”与“搜索无结果”。

---

## 四、为什么主机列表与 SFTP 无法使用“鼠标拉框多选（Marquee Selection）”？

1. **交互层仅绑定了单击修饰键，完全缺失拖拽框选状态机**：
   - [selection.rs](file:///home/wwwroot/mica-term-gpui/src/ui/selection.rs#L6-L127) `ListSelection` 仅有 `select_only`、`toggle`、`select_range`、`select_all`，没有基于初始快照与矩形命中集合的框选合并函数（替换 / Shift 并集 / Ctrl 对称差反选）。
   - [vault_view.rs](file:///home/wwwroot/mica-term-gpui/src/ui/vault_view.rs#L472-L494) 与 [sftp_panel.rs](file:///home/wwwroot/mica-term-gpui/src/ui/sftp_panel.rs#L1529-L1561) 仅在卡片和行上监听了 `.on_click`，未记录子项几何边界 `Bounds<Pixels>`，也未处理 `MouseDown -> MouseMove -> MouseUp` 跨行/跨卡片矩形框选与视口边缘自动滚屏。
2. **两个视图当前的滚动封装阻碍了精确框选（关键技术成因）**：
   - `VaultView`（`L2463`）与 `SftpPanelView`（`L2263`）均直接调用 `.overflow_y_scrollbar()`。经核查 `gpui-component-0.10.0/src/scroll/scrollable.rs:142`，该包装器在内部用私有 `caller_id()` 创建隐藏 `ScrollHandle`，外部既读不到实时 `offset()` / `bounds()`，也无法驱动边缘自动滚屏；且 `VaultView` 本身是无状态 `RenderOnce`，跨帧拖拽状态与 `ScrollHandle` 必须提升至 `MicaWorkspace` 实体持久持有。

---

## 五、全界面其他影响“好用与漂亮”的细节病灶清单

| 模块 | 具体病灶 | 精确源码位置 |
| :--- | :--- | :--- |
| **资产库 `VaultView`** | ① 顶部双层大标题（`36×36` Logo + 教科书式长说明文案 + 独立新建本地按钮 + 第二行分段/固定 `248px` 搜索/新建分组/新建主机）占用过高纵向空间，窄窗口下易拥挤；<br>② **每张主机卡片与每一行表格都永久常显一颗带边框的 `[连接]` 按钮**（20 台主机就是 20 颗灰框按钮阵列），视觉噪点极重；<br>③ 选中第 2 台主机浮现底部操作坞时，列表容器 `pb` 从 `48px` 突变为 `96px`（`L2472`），导致滚动条与底部内容跳动；<br>④ 分组标题统计的是过滤后直属主机数，而「打开整组」却递归展开全部子孙文件夹主机（`L938` vs `L975`），数字与行为不一致。 | [vault_view.rs](file:///home/wwwroot/mica-term-gpui/src/ui/vault_view.rs#L540-L553)<br>[vault_view.rs](file:///home/wwwroot/mica-term-gpui/src/ui/vault_view.rs#L750-L766)<br>[vault_view.rs](file:///home/wwwroot/mica-term-gpui/src/ui/vault_view.rs#L938-L976)<br>[vault_view.rs](file:///home/wwwroot/mica-term-gpui/src/ui/vault_view.rs#L2470-L2589) |
| **SFTP 文件面板** | ① **文件行双行堆砌**：每行强制渲染两行文字（第 2 行塞入 `大小 · -rwxr-xr-x · root:root · 日期` 等宽长串）并常显下载图标，在 `260~344px` 窄面板内显得密麻杂乱，单屏可见文件数减半；<br>② **上传目标异步竞态漏洞**：`trigger_upload_files` / `trigger_upload_folders`（`L455-L525`）先弹系统文件选择框，待用户选完返回后才读取当时的 `self.operation_target()`——若等待期间会话重连或切换了目录/标签，文件会传错目录或静默丢弃；<br>③ **传输队列截断与误删失败项**：队列仅渲染 `.take(8)`（`L2313`），且「清理已完成」按钮（`L2297`）把 `Failed` 失败记录也一并删掉了，导致角标归零后用户查不到哪几个文件传挂了。 | [sftp_panel.rs](file:///home/wwwroot/mica-term-gpui/src/ui/sftp_panel.rs#L455-L525)<br>[sftp_panel.rs](file:///home/wwwroot/mica-term-gpui/src/ui/sftp_panel.rs#L1781-L1839)<br>[sftp_panel.rs](file:///home/wwwroot/mica-term-gpui/src/ui/sftp_panel.rs#L2289-L2315) |
| **标签栏与终端内顶栏** | ① 顶栏所有未激活标签永久常显 `×` 关闭图标，多标签并排时满眼叉号，且不支持鼠标中键快速关闭标签；<br>② `TerminalPaneView` 的 `28px` 内顶栏底色取自**终端配色 `snapshot.background`**，但标题文字与图标却取自**全局 UI 主题 `cx.theme().foreground`**（`L1031`、`L1145`）——当默认 `tint_ui_with_theme = false`（例如 UI 用深色外壳、但终端选了浅色主题，或反之）时，面板标题会出现白底白字或黑底黑字的对比度失效！ | [workspace.rs](file:///home/wwwroot/mica-term-gpui/src/ui/workspace.rs#L3920-L3940)<br>[terminal_view.rs](file:///home/wwwroot/mica-term-gpui/src/ui/terminal_view.rs#L1031-L1152) |
| **偏好设置文案与保存反馈** | ① 外观页（`L3851`）与通用页（`L4736`）仍写着“点击顶栏太阳/月亮一键切换”、“在顶栏显示日志按钮”，精简顶栏后将成过期误导文案；<br>② 切换深浅色等显式配置修改处使用 `let _ = self.store.save_settings(...)` 静默忽略了持久化写入错误。 | [modals.rs](file:///home/wwwroot/mica-term-gpui/src/ui/modals.rs#L3851)<br>[modals.rs](file:///home/wwwroot/mica-term-gpui/src/ui/modals.rs#L4736)<br>[workspace.rs](file:///home/wwwroot/mica-term-gpui/src/ui/workspace.rs#L919) |
