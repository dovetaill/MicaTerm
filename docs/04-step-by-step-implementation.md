# Mica Term GPUI：源码级分步实施与测试验收手册（实施篇）

> [!NOTE]
> **使用说明**：本手册与 [01-ux-sftp-root-causes.md](file:///home/wwwroot/mica-term-gpui/docs/01-ux-sftp-root-causes.md)、[02-rex-macos-architecture-design.md](file:///home/wwwroot/mica-term-gpui/docs/02-rex-macos-architecture-design.md)、[03-master-roadmap-plan.md](file:///home/wwwroot/mica-term-gpui/docs/03-master-roadmap-plan.md) 配套，逐阶段细化到具体源码文件、结构体定义、方法签名与自动化验收用例。待审阅确认后严格按本手册执行。

---

## Phase 1：SFTP 底层可靠性与全渠道上传修复

### 1.1 解耦 SSH Shell 就绪与 SFTP 懒加载 + 抽离共享 `exec` 通道（[src/ssh/client.rs](file:///home/wwwroot/mica-term-gpui/src/ssh/client.rs)）
1. **移除 Shell 启动期的 SFTP 同步阻塞**：
   - 在 `run_ssh_session`（`L328-L352`）中，`channel.request_shell(true).await` 成功后立即构造轻量 `SftpService::from_ssh_handle(Arc::clone(&handle), config.default_remote_dir.clone())` 并发送 `SshSessionEvent::Connected`，不再在启动 Shell 输出泵前阻塞等待 `sftp.canonicalize(".")`。
   - 首次打开/绑定 SFTP 面板且会话尚未解析初始目录时，由 `SftpService::resolve_initial_dir(&self)` 异步执行一次 `canonicalize(".")`：成功则缓存 `home_dir`（若配置了 `default_remote_dir` 则优先采用配置目录），**失败则直接向面板返回明确错误（绝不静默回退为 `"/"`）**，但允许用户在路径栏手动输入已知有权限的远程路径进入或上传。
2. **新增单一共享远端命令执行器 `SshExecOutput`**（供 Phase 2 `chmod -R`/`chown` 与 Phase 6 `ssh-copy-id` 复用）：
   ```rust
   pub struct SshExecOutput {
       pub exit_status: Option<u32>,
       pub exit_signal: Option<String>,
       pub stdout: String,
       pub stderr: String,
   }

   pub(crate) async fn exec_ssh_command(
       handle: &client::Handle<SshClientHandler>,
       command: &str,
       stdin_bytes: Option<&[u8]>,
       timeout: Duration,
   ) -> Result<SshExecOutput>
   ```
   - 开启无 PTY `channel_open_session()` $\rightarrow$ `channel.exec(true, command).await`；若提供 `stdin_bytes` 则写入后调用 `eof().await`；循环收集 `Data`（stdout）、`ExtendedData`（stderr）、`ExitStatus` 与 `ExitSignal`；
   - **严格成功判据**：必须收到 `exit_status == Some(0)` 且 `exit_signal.is_none()` 才视为成功；仅有 `EOF` 无退出码、超时或非零退出码均返回包含 `stderr.trim()` 原文的明确 `Err`。

### 1.2 SFTP 通道复用、防截断写入、单步超时与递归目录传输（[src/sftp/service.rs](file:///home/wwwroot/mica-term-gpui/src/sftp/service.rs)）
1. **复用缓存多路 SFTP 会话**：
   - 将 `upload_local_file_with_progress` 与 `download_to_local_with_progress` 中的 `self.create_new_sftp().await?` 统一改为 `self.get_or_open_sftp().await?`（取得 `Arc<SftpSession>` 后立即释放 `AsyncMutex`，依赖 `RawSftpSession` 内建请求 ID 并发收发，彻底兼容 `MaxSessions = 2` 服务器）。
   - 优化 `create_new_sftp` 子通道打开诊断：准确捕获 `channel_open_session` 或 `request_subsystem(true, "sftp")` 失败原因并附上下文展示。
2. **修正文件类型位掩码误判与补齐元数据字段**：
   - 修改 `RemoteEntry`：
     ```rust
     pub struct RemoteEntry {
         pub name: String,
         pub path: String,
         pub kind: RemoteEntryKind,
         pub points_to_dir: bool,
         pub size_bytes: Option<u64>,
         pub modified_unix: Option<u64>,
         pub raw_mode: Option<u32>,
         pub permissions: String,
         pub uid: Option<u32>,
         pub gid: Option<u32>,
         pub owner: Option<String>,
         pub group: Option<String>,
     }
     ```
   - **严禁使用 `meta.is_dir()` 位包含判断**：统一通过精确掩码 `(raw_mode & 0o170000)` 识别目录（`0o040000`）、常规文件（`0o100000`）、软链接（`0o120000`）与特殊文件（FIFO/字符设备/块设备/Socket 归为 `RemoteEntryKind::Other`）。
   - 对于 `Symlink`，若 `sftp.metadata(&full_path)` 成功则记录目标是否目录与目标大小，失败则保留 `points_to_dir = false` 而不阻塞整个目录加载。
3. **无进展超时保护、显式句柄关闭与安全覆盖策略**：
   - 定义常量 `STEP_IO_TIMEOUT: Duration = Duration::from_secs(30)`，包装每次分块 `write_all`、`flush`、`close`（`tokio::time::timeout(STEP_IO_TIMEOUT, ...)`），防止 `russh-sftp` `write_nowait` 丢 ACK 后永久卡死；所有读写句柄显式调用 `.close().await` 以正确扣减 `RawSftpSession` 句柄计数。
   - 新增上传冲突模式枚举：
     ```rust
     #[derive(Debug, Clone, Copy, PartialEq, Eq)]
     pub enum UploadConflictPolicy {
         FailIfExists,
         OverwriteSafe,
         SkipExisting,
         AutoRename,
     }
     ```
   - `create_empty_file(&self, remote_path: &str)` 使用 `OpenFlags::CREATE | OpenFlags::WRITE | OpenFlags::EXCLUDE`（若文件已存在直接报错，绝不清空已有同名文件）。
   - `OverwriteSafe` 写入（含在线文本编辑 `write_text`）：先写入同目录临时文件 `.{name}.mica-part-{short_id}`，待全部字节写完且 `close().await` 确认无误后提交替换（若服务端支持 `posix-rename@openssh.com` 原子覆盖则优先调用，否则对已知存在的目标执行替换并明确报告任何中间错误），确保断网时原文件绝不会变成 0 字节空壳。
4. **新增本地目录递归规划与上传能力**：
   - 新增 `plan_local_upload_sources(paths: &[PathBuf]) -> Result<UploadBatchPlan>`：使用 `tokio::fs::symlink_metadata` 遍历本地选中路径，收集需要提前创建的远程目录集合（含空目录）与文件相对路径映射，跳过或明确提示异常循环软链接，验证合法文件名非空。

### 1.3 原生文件框、外部拖拽高亮上传与批处理队列（[src/ui/sftp_panel.rs](file:///home/wwwroot/mica-term-gpui/src/ui/sftp_panel.rs)）
1. **替换 `rfd` 为 GPUI 原生对话框 API**：
   - 上传文件：`cx.prompt_for_paths(PathPromptOptions { files: true, directories: false, multiple: true, prompt: Some("上传文件".into()) })`；
   - 上传文件夹：`cx.prompt_for_paths(PathPromptOptions { files: false, directories: true, multiple: true, prompt: Some("上传文件夹".into()) })`；
   - 下载单文件：`cx.prompt_for_new_path(&self.downloads_dir, Some(&entry.name))`；
   - 批量下载/下载文件夹：`cx.prompt_for_paths(PathPromptOptions { files: false, directories: true, multiple: false, prompt: Some("选择本地保存目录".into()) })`。
2. **挂载外部拖放上传（`ExternalPaths`）**：
   - 在 `SftpPanelView` 列表主容器挂载 `.drag_over::<ExternalPaths>(|style, _, _, cx| ...)`（叠加半透明主色虚线投放提示层）与 `.on_drop(cx.listener(|this, paths: &ExternalPaths, window, cx| this.enqueue_upload_paths(paths.paths().to_vec(), window, cx)))`。
3. **批处理队列与显式错误呈现**：
   - 一次性将批次中所有待传文件插入 `self.transfers`（状态区分 `Queued` / `Running` / `Completed` / `Failed`），批次完成后仅刷新一次目录；
   - 遇到同名冲突时弹出简洁决策框（`安全覆盖` / `自动重命名` / `跳过`，带“应用到本批其余同名项”勾选）；
   - 任何传输失败时，若面板当前显示该会话则写入顶部错误条（带关闭键），若已切到其他标签则推送 `window.push_notification(Notification::error(...), cx)`。

---

## Phase 2：SFTP 多选、三态右键菜单、递归删除与权限归属管理

### 2.1 多选状态机与无冲突空白区右键菜单（[src/ui/sftp_panel.rs](file:///home/wwwroot/mica-term-gpui/src/ui/sftp_panel.rs)）
1. **提取通用有序多选模型 `ListSelection`**（放在 `src/ui/` 共享模块，Phase 4 主机多选直接复用！）：
   ```rust
   #[derive(Default, Clone, Debug)]
   pub struct ListSelection {
       selected: Vec<String>, // 保持插入或列表顺序的去重集合
       anchor: Option<String>,
   }
   ```
   - 提供纯函数方法：`select_only(id)`、`toggle(id)`、`select_range(ordered_ids, target_id)`、`select_all(ordered_ids)`、`prepare_context_menu(id)`（已选则保持多选，未选则单选该项）、`ordered_selected(ordered_ids) -> Vec<String>`、`retain_existing(ordered_ids)`。
2. **精确绑定行与空白区交互**：
   - 每条文件行：先赋稳定 `.id(("sftp-row", SharedString::from(entry.path.clone())))`，挂 `.on_mouse_down(MouseButton::Right, ...)`（内部仅调用 `panel.selection.prepare_context_menu(&path)` 并 `cx.notify()`，**绝不调 `stop_propagation()`**），再挂 `.context_menu(...)` 动态读取 `panel.selection` 构建单项或批量菜单。
   - 滚动容器内布局：`v_flex().min_h_full().w_full().child(rows_container).child(blank_area)`，其中 `blank_area` 为 `div().id("sftp-blank-hit-area").flex_1().min_h(px(72.0)).w_full()`，左键点击清空选中，挂载空白区专属 `.context_menu(...)`（提供新建文件、新建文件夹、上传文件、上传文件夹、刷新、复制当前路径、在终端中 `cd` 到此目录）。
   - 为 `SftpPanelView` 增加焦点支持，响应 `Cmd/Ctrl+A` 全选、`Cmd/Ctrl+C` 复制选中路径（按当前排序逐行 `\n` 拼接）、`Delete` 触发删除确认、`F5` 刷新。

### 2.2 后序递归删除与 `chmod` / `chown` 实现（[src/sftp/service.rs](file:///home/wwwroot/mica-term-gpui/src/sftp/service.rs) & [src/ui/modals.rs](file:///home/wwwroot/mica-term-gpui/src/ui/modals.rs)）
1. **安全递归删除 `remove_entries(&self, entries: &[RemoteEntry])`**：
   - 先对同时选中的父目录与子路径去重（保留顶层父路径）；
   - 对普通文件、软链接、特殊文件直接调 `sftp.remove_file(&path)`；
   - 对真实目录（`RemoteEntryKind::Directory`，非软链接！）递归读取子项（使用 `symlink_metadata` 区分真实子目录与软链接，**遇到软链接一律 `remove_file` 绝不深入**），清空全部子项后再调 `sftp.remove_dir(&dir)`；收集并返回详细成功数与首个明确错误路径/原因。
2. **权限与归属后端接口 `apply_permissions_and_ownership`**：
   - 新增 `posix_sh_quote(s: &str) -> String`（`'` $\rightarrow$ `'\''` 单引号严格包裹，零注入风险，放行任意合法特殊字符文件名）；
   - 路径分流规则：
     - 仅改 `mode` 且 `recursive == false` 且目标为单路径：调用 `sftp.set_metadata(path, FileAttributes { permissions: Some(mode & 0o7777), ..FileAttributes::empty() })`；
     - 非递归、单路径且同时持有更改后的纯数字 `(Some(uid), Some(gid))`：调用 `sftp.set_metadata` 一次性写入（避免单传一项被 `russh-sftp` 补 `0`）；
     - 含用户名/组名字符串、仅改单项归属、批量多目标或 `recursive == true`：复用 Phase 1 的 `exec_ssh_command` 执行严格转义的 `chmod` / `chown` / `chgrp` 命令，检查退出码与 `stderr`。
3. **新增 `open_sftp_permissions_modal`（[src/ui/modals.rs](file:///home/wwwroot/mica-term-gpui/src/ui/modals.rs)）**：
   - 实现方案篇 5.3 节设计的 **3×3 `rwx` 勾选矩阵 + 折叠特殊位（SetUID/SetGID/Sticky）+ 四位八进制 `Input` 双向实时同步 + Owner/Group 输入框 + 目录递归 `-R` 开关**。

---

## Phase 3：去侧边栏信息架构与 Rex × macOS 视觉净度升级

### 3.1 外壳配色净度重整与默认去侧栏（[src/domain/models.rs](file:///home/wwwroot/mica-term-gpui/src/domain/models.rs) & [src/ui/theme.rs](file:///home/wwwroot/mica-term-gpui/src/ui/theme.rs)）
1. `AppSettings::default()` 调整：
   - `show_left_sidebar: false`（全新安装默认纯净无左栏；`store.rs` 反序列化老用户已存 JSON 时因字段已存在，100% 保留老用户原开关状态）；
   - `tint_ui_with_theme: false`（默认使用纯净中性 Cupertino / Rex 灰白底壳，消除终端杂色混染；用户仍可在偏好设置随时开启主题染色）。
2. `src/ui/theme.rs` 精简表面混色与修正徽章分词：
   - 去除 `sidebar = mix_hex(popover, 0x000000, 0.22)` 的二次发闷混黑，统一底壳 `title_bar` / `sidebar` 与主画布 `background` 的干净双层对比；
   - 重写 `macos_env_badge_colors(tag, cx)`：按非字母数字分隔符切词精确比对（`PROD` 命中生产红，而 `NONPROD` 走中性胶囊，绝不误染）。

### 3.2 顶栏固定 `[⌂ 资产库]` + 全宽 `VaultView` + 终端内双快径浮层
1. **新建 `src/ui/vault_view.rs`（演进替代原 `welcome_view.rs`）**：
   - 在 `MicaWorkspace` 引入：
     ```rust
     #[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
     pub enum VaultSection {
         #[default]
         Hosts,
         Snippets,
         Identities,
     }

     #[derive(Debug, Clone, Copy, PartialEq, Eq)]
     pub enum WorkspaceCenterMode {
         Vault(VaultSection),
         Terminals,
     }
     ```
   - 顶栏标签条最左侧固定 `[⌂ 资产库]` 胶囊按钮：点击切换 `center_mode = WorkspaceCenterMode::Vault(...)`；点击任意终端标签或新建终端时自动切换 `center_mode = WorkspaceCenterMode::Terminals`；关闭最后一个终端标签时自动回到 `Vault`。
   - `VaultView` 顶部设精致分段切换（`主机` · `片段` · `身份与密钥`）、实时搜索框、视图切换（主机网格/表格）与主新建按钮。
2. **终端内快径一：快速连接菜单与全局命令面板（`ShortcutAction::OpenCommandPalette`）**：
   - 在 [src/domain/shortcuts.rs](file:///home/wwwroot/mica-term-gpui/src/domain/shortcuts.rs) 新增 `OpenCommandPalette => ("打开命令与主机面板", "ctrl-shift-p", "cmd-shift-p")`（保持 `ClearTerminal` 的 `cmd-k` / `ctrl-shift-k` 不变）；
   - 在顶栏 `+` 按钮旁提供可见的 `连接…` 按钮，点击或按 `Cmd/Ctrl+Shift+P` 打开基于 `gpui_kit::component::command::{Command, CommandState}` 的悬浮面板（汇总最近主机、全部主机、常用片段与工作区命令，**严格仅在 `on_confirm` 触发动作**，Esc 关闭并归还终端焦点）。
3. **终端内快径二：顶栏锚定「片段 (`Popover`)」浮层**：
   - 在顶栏右侧工具区（`SFTP` 按钮左侧）新增 `片段` 按钮，使用 `gpui_kit::component::popover::Popover` 悬停展示可搜索片段列表与投递目标选择器，打开与关闭全程零 PTY 尺寸变动。
4. **降噪版可选紧凑侧栏（[src/ui/sidebar.rs](file:///home/wwwroot/mica-term-gpui/src/ui/sidebar.rs)）**：
   - 移除行尾常显 `Play` 按钮（改为悬停显隐），移除青/紫/黄/绿高饱和混杂图标，与全新 `VaultView` 保持统一纯净视觉语言。

---

## Phase 4：SSH 主机多选、批量多标签与 2D 分屏网格编排

1. **`KnownHostsStore` 并发写入锁（[src/ssh/known_hosts.rs](file:///home/wwwroot/mica-term-gpui/src/ssh/known_hosts.rs)）**：
   - 在 `KnownHostsStore` 结构体中增加 `write_lock: Arc<parking_lot::Mutex<()>>`，在 `trust_openssh_key` 中持锁执行“重读最新文件内容 $\rightarrow$ 替换或追加目标 `(host, port)` $\rightarrow$ 写回”，彻底消除多机并发首次信任的覆盖竞态。
2. **`HostTree` 子树主机有序展开（[src/domain/models.rs](file:///home/wwwroot/mica-term-gpui/src/domain/models.rs)）**：
   - 新增 `HostTree::expand_host_ids(&self, node_ids: &[String]) -> Vec<String>`：对传入的文件夹 ID 递归展开其全部后代主机（忽略 `expanded` 折叠状态），对混合选中的主机按展示树序保序去重；同时补齐文件夹「重命名」方法。
3. **批量多标签与 2D 分屏网格（[src/ui/workspace.rs](file:///home/wwwroot/mica-term-gpui/src/ui/workspace.rs)）**：
   - 抽取唯一常量 `pub const MAX_PANES_PER_TAB: usize = 6;`；
   - 实现 `pub fn connect_hosts_in_tabs(&mut self, host_ids: &[String], window: &mut Window, cx: &mut Context<Self>)`；
   - 实现 `pub fn connect_hosts_in_grid(&mut self, host_ids: &[String], window: &mut Window, cx: &mut Context<Self>)`：按每批最多 6 台切分标签页，使用纯函数构建均衡 `PaneLayoutNode`（2 台 `[1,1]`，3 台 `[1,2]`，4 台 `[[1,1],[1,1]]`，5 台 `[[1,1,1],[1,1]]`，6 台 `[[1,1,1],[1,1,1]]`）；
   - 在 `VaultView` 主机页接入 `ListSelection` 多选与底部悬浮批量操作坞，并在分组标题栏与右键菜单提供「新标签打开整组」「分屏网格打开整组」。

---

## Phase 5：命令片段多目标广播与实时键盘同步

1. **修复片段保存与逐目标 `TermMode` 编码（[src/ui/modals.rs](file:///home/wwwroot/mica-term-gpui/src/ui/modals.rs) & [src/terminal/session.rs](file:///home/wwwroot/mica-term-gpui/src/terminal/session.rs)）**：
   - `open_snippet_modal` 保存时保留 `c_in.read(cx).value().to_string()` 原文（仅用 `.trim().is_empty()` 判空）；
   - 重写 `TerminalSessionEntity::send_command_snippet(&mut self, command: &str, auto_enter: bool, cx: &mut Context<Self>) -> bool`：
     - 校验 `matches!(self.phase, SessionPhase::Connected)`；
     - 复用 `encode_paste(command, self.engine.mode())` 生成按当前会话括号粘贴模式适配的字节流；若 `auto_enter == true`：在括号粘贴开启时于 `\x1b[201~` 之后追加 `b'\r'`，在括号粘贴关闭且编码结果不以 `b'\r'` 结尾时追加 `b'\r'`。
2. **多目标片段分发器（[src/ui/workspace.rs](file:///home/wwwroot/mica-term-gpui/src/ui/workspace.rs)）**：
   - 新增单一枚举入口 `connected_ssh_sessions(&self, scope: SnippetTargetScope, cx: &App) -> Vec<Entity<TerminalSessionEntity>>`（严格过滤 `SessionKind::Ssh` + `SessionPhase::Connected`）；
   - 在 `VaultView` 片段页、顶栏 `片段 Popover` 及紧凑侧栏右键菜单接入：`发送到当前面板`、`发送到本标签 SSH 分屏 (N)`、`发送到全部已连接 SSH 主机 (N)`、`选择目标会话发送…`。
3. **实时多机键盘广播模式（[src/ui/workspace.rs](file:///home/wwwroot/mica-term-gpui/src/ui/workspace.rs) & [src/ui/terminal_view.rs](file:///home/wwwroot/mica-term-gpui/src/ui/terminal_view.rs)）**：
   - 在 `MicaWorkspace` 维护显式广播状态 `broadcast_targets: Option<BroadcastGroup>`（绑定目标 `(session_id, conn_epoch)` 集合）；
   - 开启时顶栏显示琥珀色 `[📡 广播 · N 台 ✕]` 停止胶囊，受控 `TerminalPaneView` 顶栏显示广播指示徽章；
   - 仅在 `TerminalPaneView` 处理完本地快捷键后的**实际用户按键、IME 提交文本与粘贴动作**处通知工作区同步按各目标各自 `TermMode` 编码分发，绝不转发 IME 预编辑与 `PtyReply`。

---

## Phase 6：Termius 风格身份凭据（Identity）与 SSH 密钥工作室

1. **新建零依赖密钥服务 `src/ssh/keys.rs`**：
   - 封装基于 `russh::keys` 与 `russh::keys::key::safe_rng()` 的纯函数：
     - `generate_ssh_keypair(alg: SshKeyAlgorithm, comment: &str, passphrase: Option<&str>) -> Result<GeneratedSshKey>`（支持 `Ed25519`、`EcdsaP256`、`EcdsaP384`、`Rsa2048`、`Rsa4096`；在 `spawn_blocking` 中调用）；
     - `inspect_private_key(pem: &str, passphrase: Option<&str>) -> Result<SshKeyPublicMeta>`（解析算法名、OpenSSH `.pub` 行与 `SHA256:...` 指纹）；
     - `deploy_public_key_via_ssh(handle, public_key_line) -> Result<KeyDeployOutcome>`（复用 Phase 1 `exec_ssh_command`，通过 `stdin` 幂等查重写入 `~/.ssh/authorized_keys`，返回 `AlreadyPresent` 或 `Installed`）。
2. **领域模型无损扩展与用户名继承修复（[src/domain/models.rs](file:///home/wwwroot/mica-term-gpui/src/domain/models.rs)）**：
   - 扩展 `KeychainEntry`（全部 `#[serde(default)]`）：
     ```rust
     pub struct KeychainEntry {
         pub id: String,
         pub name: String,
         pub kind: KeychainKind, // PasswordIdentity (UI: 登录身份) | SshKey (UI: SSH 密钥)
         pub username: String,
         pub remark: String,
         #[serde(default, skip_serializing_if = "Option::is_none")]
         pub key_id: Option<String>, // Identity 关联的 SshKey ID
         #[serde(default, skip_serializing_if = "Option::is_none")]
         pub algorithm: Option<String>,
         #[serde(default, skip_serializing_if = "Option::is_none")]
         pub public_key_openssh: Option<String>,
         #[serde(default, skip_serializing_if = "Option::is_none")]
         pub fingerprint_sha256: Option<String>,
         #[serde(default, skip_serializing_if = "Option::is_none")]
         pub created_at_unix: Option<u64>,
     }
     ```
   - 新增单一有效用户名与端点计算函数 `SshHostConfig::effective_user(&self, keychain: &[KeychainEntry]) -> String` 与 `effective_endpoint_label(&self, keychain: &[KeychainEntry]) -> String`；修改主机新建默认 `user`：当选择绑定身份/密钥时允许留空自动继承凭据用户名（不再在 `modals.rs` 强塞 `"root"` 覆盖！）。
   - 扩展 `ResolvedAuthMaterial` 支持 `Identity` 同时持有 `PrivateKey + optional Password` 时按服务端 `AuthResult` 协商顺序认证；修复凭据读取报错吞空与写入失败关闭弹窗问题。
3. **升级 `VaultView`「身份与密钥」主从详情页与一键部署流程**：
   - 左侧分组展示「登录身份」与「SSH 密钥」，右侧详情区展示关联用户名、算法徽章、`SHA256` 指纹、`.pub` 公钥复制框、引用该凭据的主机列表，以及「生成 SSH 密钥」「导入私钥文件」「导出公钥/私钥」「一键部署公钥到主机…」完整闭环。

---

## 七、自动化测试与双平台编译验收清单

每个阶段合入前必须通过以下自动化验证：

1. **核心单测（`cargo test`）**：
   - `sftp::service::tests`：精确模式位类型识别（验证 `0o060000` 块设备与 `0o140000` Socket 不会被误判为目录）、POSIX 单引号转义（含空格、单引号、换行、前导 `-`）、四位八进制权限解析与格式化（`0755`、`4755`、`2775`、`1777`）；
   - `ui::sftp_panel::tests`：`ListSelection` 单选 / Ctrl 切换 / Shift 连选 / 右键已选保持与未选切换 / 保序路径导出、目录刷新保留存活选中项、跨目录清空选中项；
   - `domain::models::tests`：旧版 `workspace.redb` JSON 无损反序列化、Identity `username + key_id + password` 继承与显式覆盖、`HostTree::expand_host_ids` 折叠组展开与父子同选去重；
   - `ssh::known_hosts::tests`：10 个并发线程同时向同一 `KnownHostsStore` 写入不同新主机指纹，验证最终文件 10 条记录完整无丢失；
   - `ssh::keys::tests`：`Ed25519`、`ECDSA P-256/P-384`、`RSA 2048` 生成、Passphrase 加密往返解锁、公钥 `.pub` 与 `SHA256` 指纹一致性；
   - `terminal::session::tests`：多行片段在 `BRACKETED_PASTE` 开启与关闭两种模式下的精确输出字节断言、保存片段不丢失缩进。
2. **GPUI Headless UI 集成测试（[tests/settings_ui.rs](file:///home/wwwroot/mica-term-gpui/tests/settings_ui.rs)）**：
   - 验证全新默认设置下启动进入 `VaultView` 全宽资产中枢，顶栏 `[⌂ 资产库]`、`+`、`连接…`、`片段`、`SFTP` 布局正常；
   - 验证打开终端标签后切换回 `[⌂ 资产库]` 后台终端会话不销毁、再点标签立即恢复，打开 `片段 Popover` 前后终端 `cols/rows` 严格不变；
   - 验证批量 4 台主机网格打开生成 2×2 `PaneLayoutNode::Split` 树，7 台主机自动拆分为 `6 + 1` 两个标签页。
3. **跨平台构建验收**：
   - Linux 原生构建与全量测试：`cargo test --locked` 零警告通过；
   - Windows x86_64 交叉构建：`./build-win-64.sh --skip-publish` 编译打包零错误通过。
