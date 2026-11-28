# Mica Term GPUI（V2 精修）：四阶段实施路线图、质量铁律与风险矩阵（计划篇）

> [!NOTE]
> **编排策略**：遵循 AGY × Codex 联合审定的 **「启动器与性能底座先行 $\rightarrow$ 固定极简顶栏与 SFTP 情境化 $\rightarrow$ 左缘自动隐藏悬浮抽屉 $\rightarrow$ 通用鼠标框选与全界面视觉精修」** 四阶段演进顺序。每一步均可独立编译验证、职责边界正交，零新增第三方依赖。
> 配套文档：[05-原因篇](file:///home/wwwroot/mica-term-gpui/docs/05-titlebar-launcher-marquee-root-causes.md) · [06-方案篇](file:///home/wwwroot/mica-term-gpui/docs/06-rex-minimal-ux-marquee-design.md) · [08-实施篇](file:///home/wwwroot/mica-term-gpui/docs/08-step-by-step-execution-spec.md)

---

## 一、四阶段里程碑总览

```mermaid
flowchart LR
    M1["阶段 1\n千机秒搜启动器与性能解耦\n(去 2N 膨胀·分类胶囊·Top50 评分·O(1) 共享)"] --> M2["阶段 2\n固定三段式极简顶栏与情境 SFTP\n(零跳动锚点·移除尾随三件套·右栏收敛)"]
    M2 --> M3["阶段 3\n左边缘感应自动隐藏悬浮抽屉\n(脱离 resizable 流·零 SIGWINCH·智能保活)"]
    M3 --> M4["阶段 4\n通用鼠标矩形框选与 UI 视觉精修\n(主机网格/列表+SFTP 框选·单行SFTP·去按钮墙)"]
```

| 阶段 | 里程碑名称 | 解决的核心痛点 | 涉及核心文件 | 阶段独立验收标准 |
| :---: | :--- | :--- | :--- | :--- |
| **Stage 1** | **可扩展命令与主机启动器（100~1000+ 主机）** | 解决面板列表过长、底部命令被淹没、`2N` 行翻倍、双层边框、`Shift/Alt+Enter` 分屏缺失、取消丢焦点及背后 `VaultView` $O(N^2)$ 克隆问题 | `src/ui/mod.rs`<br>`src/ui/workspace.rs`<br>`src/ui/vault_view.rs` | 空查询首屏 ~18 行内直达「新建本地终端」与常用命令；100/1000 台主机支持分组路径检索、权重排序、Top 50 截断与「主机」分类翻页；支持 `Enter` 新标签、`Shift+Enter` 水平分屏、`Alt+Enter` 垂直分屏与页脚点击分屏 |
| **Stage 2** | **Rex 固定极简顶栏、情境右栏与 SFTP 竞态修复** | 解决顶栏拥挤、新建按钮随标签乱跳、左上角重复、右上角低频堆砌、本地标签挂空 SFTP 框及上传目标竞态/失败记录误清问题 | `src/ui/workspace.rs`<br>`src/ui/sftp_panel.rs`<br>`src/ui/modals.rs` | 0/1/15 个标签开合时左端 `[⌂]` `[⌘]` 像素坐标恒定不变；标签支持中键关闭与悬停显隐 `×`；右端收敛为情境感知 `[>_]` `[📁]` `[⋯]`；纯本地页自动收起空闲 SFTP、切回 SSH 自动恢复；上传前锁定目标目录 |
| **Stage 3** | **左边缘感应自动隐藏悬浮抽屉（Edge-Peek Drawer）** | 解决左侧栏别扭、常驻占空间、手动开关繁琐及触发终端 PTY `SIGWINCH` 重排刷屏问题 | `src/ui/sidebar.rs`<br>`src/ui/workspace.rs` | 左栏彻底移出 `h_resizable` 布局流，开合/固定全程终端 `cols/rows` 零变化；左内缘悬停/快捷键滑出，连接主机/发片段/点终端/移出自动收起（右键菜单与输入态智能保活）；兼容 Windows 多 DPI 左边框缩放 |
| **Stage 4** | **通用鼠标框选（Marquee）与全界面视觉精修** | 解决主机与 SFTP 只能靠键盘修饰键多选的痛点，并消除资产库“按钮墙”、SFTP 双行杂乱及终端内顶栏跨主题低对比问题 | `src/ui/selection.rs`<br>`src/ui/marquee.rs`（轻量内聚模块）<br>`src/ui/vault_view.rs`<br>`src/ui/sftp_panel.rs`<br>`src/ui/terminal_view.rs` | `VaultView`（卡片网格+紧凑表格）与 `SftpPanelView` 均支持鼠标拉框多选、`Shift` 追加、`Ctrl/Cmd` 反选及上下边缘 `AutoScroll` 自动滚屏；卡片与 SFTP 行升级为悬停显隐动作与高净度单行排版；全量单测与双端构建通过 |

---

## 二、工程整洁度与反过度防御硬约束

1. **零新增外部依赖，100% 复用现有 GPUI / `gpui-kit` 原语**：
   - 启动器直接复用 `gpui_kit::component::command::{Command, CommandState}` 的 `.bordered(false).filterable(false).header(...).footer(...).on_query(...)`；
   - 框选边缘自动滚动直接复用 `gpui_kit::component::scroll::AutoScroll` 与显式 `gpui_kit::ScrollHandle`；
   - 矩形几何相交直接使用 GPUI 原生 `Bounds::from_corners` 与 `Bounds::intersects`。
2. **严格单一事实源（Single Source of Truth）**：
   - 启动器的「可见 `CommandItem` 列表」与「确认执行动作表 `Vec<PaletteAction>`」由**同一个纯函数**从同一份排序切片同步产出，杜绝索引错位；
   - 主机框选与 SFTP 框选共用 `ListSelection::apply_marquee` 与同一套内容坐标换算纯函数，不在两个视图各自手写一套相交与修饰键分支；
   - SFTP 的「顶栏入口可见性」「面板实际展开态」「操作绑定会话」由单一派生结构统一计算，不散落多处布尔判断；
   - 不在 `AppSettings` / `workspace.redb` 新增多余的冗余布尔字段（抽屉探出态与临时图钉仅保存在窗口内存态，`settings.show_sftp_panel` 继续作为用户对 SSH 标签的 SFTP 偏好意愿）。
3. **严禁静默吞错与失真交互**：
   - 显式修改用户偏好设置时若 `store.save_settings` 返回 `Err`，统一通过 `Notification::error` 明确告知用户，消除 `let _ = self.store.save_settings(...)` 静默吞错；
   - SFTP 选择本地上传文件前先固定目标 `(SftpService, SftpTarget, dest_dir)`，若选择器返回错误明确提示，用户主动取消则安静退出；
   - 框选严守「仅本地真实左键按下建立起点」，绝不从系统外部文件拖放（`ExternalPaths`）合成的 `MouseMove` 误触发框选。

---

## 三、关键风险与防护矩阵

| 风险场景 | 潜在问题 | 确定性防护设计 |
| :--- | :--- | :--- |
| **框选松手瞬间触发底层单行/空白区 `on_click`** | 刚拉框选中的 8 台主机或 10 个文件在 `MouseUp` 冒泡阶段被 `blank_hit_area` 清空或被某一行重置为单选 | 当拖拽位移越过 `5px` 死区进入活动框选态后，标记本次左键释放为“已完成框选消费”，行与空白区的 `on_click` 检测到该标记立即清空标记并返回，跳过单击选区重置。 |
| **Windows 11 无边框窗口左缘缩放与抽屉感应冲突** | 鼠标移到窗口最左边缘想拖拽缩放窗口宽度，却触发抽屉遮挡或吞掉 `HTLEFT` | 严格遵循 `patches/gpui-pre-windows/src/events.rs` 的 `8px` 逻辑边框契约：感应热区置于 `#mica-workspace-stage` 内侧（窗口坐标 `8px..20px`，纯 `HTCLIENT`），绝不触碰 `0..8px` 原生缩放边，且探出时不抢夺鼠标捕获。 |
| **悬浮抽屉内点开右键菜单后鼠标移向菜单项** | 菜单浮层在抽屉 `Bounds` 外侧，触发抽屉 `on_hover(false)` 导致抽屉与菜单瞬间一起消失 | 为抽屉内的 `DropdownMenu`（`on_open_change`）与 `ContextMenu`（订阅 `PopupMenu` 的 `DismissEvent`）维护活动浮层计数：浮层存活或搜索框聚焦期间锁定抽屉不收起，待菜单关闭后再复核指针位置。 |
| **启动器内使用中文输入法（IME）按回车选词或 `Shift+Enter`** | IME 候选词上屏回车误触发连接主机，或 `Input` 默认 `shift-enter` 吞掉分屏快捷键 | 在 `"MicaLauncher > Input"` 上下文注册局部 `LauncherConfirmSplitH` / `SplitV` 动作，执行前检查 `!query_input.read(cx).has_marked_text()`（GPUI `Input` 在 IME 组合态已优先处理组合键，双重验证确保安全）。 |
| **既有 Headless UI 集成测试兼容性** | [tests/settings_ui.rs](file:///home/wwwroot/mica-term-gpui/tests/settings_ui.rs#L375) 旧测试硬编码点击 `strip_b.right() + 20px` 期望触发尾随 `+` 新建标签 | 在 Stage 2 同步将该测试升级为验证新契约：**0/1/15 个标签下左端固定锚点 `[⌂]` 与 `[⌘]` 坐标恒定不跳动**，并通过点击固定 `[⌘]` $\rightarrow$ 启动器内新建本地终端完成端到端命中闭环。 |
