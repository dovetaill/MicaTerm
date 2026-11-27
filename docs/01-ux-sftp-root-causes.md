# Mica Term GPUI：界面体验、资产架构与 SFTP 核心问题根因全景诊断报告（原因篇）

> [!IMPORTANT]
> **文档定位**：本文档为 **Antigravity (AGY) × Codex (`gpt-6.2-astra`)** 基于当前代码基线（`refactor/gpui` @ `6d5225103f56`）及锁定依赖源码（`gpui-kit / gpui-component 0.10.0`、`russh 0.65.4`、`russh-sftp 2.4.0`、`ssh-key 0.7.0-rc.12`、`rfd 0.17.2`）联合产出的只读根因排查报告。
> 配套文档：
> - 方案篇：[02-rex-macos-architecture-design.md](file:///home/wwwroot/mica-term-gpui/docs/02-rex-macos-architecture-design.md)
> - 计划篇：[03-master-roadmap-plan.md](file:///home/wwwroot/mica-term-gpui/docs/03-master-roadmap-plan.md)
> - 实施篇：[04-step-by-step-implementation.md](file:///home/wwwroot/mica-term-gpui/docs/04-step-by-step-implementation.md)

---

## 一、为什么左侧侧边栏显得“很土、违和、脏脏的”，且常驻侧边栏存在先天局限？

对比 **Superlogical Rex**（极简纯净底壳 + 内嵌高净度舞台 + 悬浮命令面板）与 **Termius**（独立全宽 Vault 资产库 + 终端纯净工作区），当前左侧侧边栏显得原始、杂乱、显脏，由 **5 个代码级成因** 共同导致：

| 编号 | 视觉与交互病灶 | 精确源码位置 | 根因机制剖析 |
| :---: | :--- | :--- | :--- |
| **V1** | **多层半透明与终端色混叠造成“脏灰感”** | [models.rs](file:///home/wwwroot/mica-term-gpui/src/domain/models.rs#L39-L94)<br>[theme.rs](file:///home/wwwroot/mica-term-gpui/src/ui/theme.rs#L105-L215) | 默认开启 `tint_ui_with_theme = true` 后，`theme.rs` 先将 `surface` 向白混 `6.5%` 得到 `popover`，再向黑混 `22%` 得到 `sidebar`，同时叠加 `pole 14%` 边框、`pole 6%` 分段槽、`pole 22%` 输入框描边与 `accent 22%` 选中底色，且语义色全部从终端 ANSI 16 色派生。在 `260px` 窄区域内同时出现 **5~6 层明度相近却色偏各异的灰面与半透明叠色**，视觉上像没擦干净的调色盘。 |
| **V2** | **窄栏内控件堆砌、七彩图标打架与常显 `Play` 键噪点** | [sidebar.rs](file:///home/wwwroot/mica-term-gpui/src/ui/sidebar.rs#L181-L264)<br>[sidebar.rs](file:///home/wwwroot/mica-term-gpui/src/ui/sidebar.rs#L298-L339)<br>[sidebar.rs](file:///home/wwwroot/mica-term-gpui/src/ui/sidebar.rs#L500-L514)<br>[sidebar.rs](file:///home/wwwroot/mica-term-gpui/src/ui/sidebar.rs#L678-L689)<br>[theme.rs](file:///home/wwwroot/mica-term-gpui/src/ui/theme.rs#L371-L395) | ① `260px` 宽度内顶部塞入三段凹槽切换条 + `+` 按钮 + 搜索框，下方每行再塞入缩进、图标、主标题、彩色环境胶囊、`user@ip:port` 副标题及**永久常显的右侧 `Play` 播放图标**；<br>② 文件夹用高饱和青色 `cyan`、片段用紫色 `magenta`、密码用黄色 `warning`、密钥用绿色 `success`、环境胶囊又用红/黄/绿，所有元素都在抢视觉焦点；<br>③ `macos_env_badge_colors` 采用粗糙的 `upper.contains("PROD")` 子串匹配，连 `NONPROD` / `PREPROD` 也会被误判染成刺眼的危险红色。 |
| **V3** | **启动态左右双重主机列表重复，连接后又丧失全局视野** | [welcome_view.rs](file:///home/wwwroot/mica-term-gpui/src/ui/welcome_view.rs#L210-L310)<br>[workspace.rs](file:///home/wwwroot/mica-term-gpui/src/ui/workspace.rs#L2962-L2986)<br>[workspace.rs](file:///home/wwwroot/mica-term-gpui/src/ui/workspace.rs#L3065-L3080) | 空窗口启动时，左侧默认展开 `260px` 主机列表，右侧中央 `WelcomeView` 又把同一批主机和环境胶囊画了一遍（双份列表同屏冗余）；而一旦打开第一个终端标签，`WelcomeView` 彻底消失，用户只能退回狭窄的 `260px` 侧栏操作。 |
| **V4** | **常驻侧边栏的形态天花板：1% 低频发起动作挤占 99% 终端空间** | [workspace.rs](file:///home/wwwroot/mica-term-gpui/src/ui/workspace.rs#L3076-L3106)<br>[terminal_view.rs](file:///home/wwwroot/mica-term-gpui/src/ui/terminal_view.rs#L2002-L2025) | ① 连接主机是瞬时动作，敲命令/分屏/看日志占 99% 时间。常驻左栏占去 `260px`、右栏 SFTP 占去 `344px` 后，1320px 窗口中央只剩约 `700px`，双分屏时每块终端不足 `350px`；<br>② 每次开关常驻侧边栏都会真实改变终端网格列数 `cols` 并向远端发送 PTY `Resize (SIGWINCH)`，导致正在运行的 `vim`、`tmux`、`htop` 或 AI CLI 反复重排刷屏；<br>③ `260px` 窄条无法承载多选工具栏、多行脚本代码预览与 SSH 密钥指纹详情，怎么美化都只是“窄树列表”。 |

---

## 二、SSH 主机批量连接与并发信任根因

1. **列表与欢迎页仅支持单选单开**：
   - [sidebar.rs](file:///home/wwwroot/mica-term-gpui/src/ui/sidebar.rs#L43) 与 [workspace.rs](file:///home/wwwroot/mica-term-gpui/src/ui/workspace.rs#L499) 仅维护 `selected_sidebar_id: Option<String>`，不支持 `Ctrl/Cmd` 点选或 `Shift` 范围多选。
   - [sidebar.rs](file:///home/wwwroot/mica-term-gpui/src/ui/sidebar.rs#L376-L396) 文件夹右键菜单仅有「在此文件夹新建主机」和「删除文件夹」，既不能重命名分组，也没有「一键打开本组全部主机」或「分屏网格打开本组」。
2. **缺少批量标签与 2D 分屏网格编排入口**：
   - [workspace.rs](file:///home/wwwroot/mica-term-gpui/src/ui/workspace.rs#L1515-L1616) 仅有单机方法 `connect_host_in_new_tab` 与 `connect_host_in_split`；且单标签 6 面板上限在两处重复硬编码（`L1578`、`L1640`），没有根据 $N$ 台选中主机自动构建 $2\times2$、$3\times2$ 分屏树的能力。
3. **批量首次连接时的 `KnownHostsStore` 并发覆写缺陷（Codex 深挖证实）**：
   - [known_hosts.rs](file:///home/wwwroot/mica-term-gpui/src/ssh/known_hosts.rs#L23-L98)：`KnownHostsStore` 克隆时仅复制 `PathBuf`，没有任何进程内互斥锁。当批量打开多台首次连接的服务器并先后点击信任指纹时，多个后台 SSH 任务各自执行“读全文件 $\rightarrow$ 改内存 $\rightarrow$ 全量写回”，并发窗口内后写者会覆盖先写者刚信任的主机记录。

---

## 三、命令片段（Snippets）单机局限与编码缺陷

1. **硬编码仅发送至单一活动面板，无防呆过滤**：
   - [workspace.rs](file:///home/wwwroot/mica-term-gpui/src/ui/workspace.rs#L2138-L2150) `run_snippet` 只取 `self.active_tab().and_then(WorkspaceTab::active_pane)`；[sidebar.rs](file:///home/wwwroot/mica-term-gpui/src/ui/sidebar.rs#L617-L624) 右键菜单无任何“发送到本标签分屏 / 发送到全部已连接 SSH 主机 / 选择目标会话”入口，也无实时多机键盘广播能力。
2. **保存时 `.trim()` 破坏多行脚本缩进与结构**：
   - [modals.rs](file:///home/wwwroot/mica-term-gpui/src/ui/modals.rs#L1431) 保存片段时执行 `c_in.read(cx).value().trim().to_string()`，直接削掉了多行脚本/Python/Heredoc 的首行缩进与末尾有意义的换行。
3. **发送时绕过终端 `Bracketed Paste` 编码**：
   - [session.rs](file:///home/wwwroot/mica-term-gpui/src/terminal/session.rs#L599-L609) `send_command_snippet` 未调用已有的 `encode_paste(text, mode)`，而是将原始 UTF-8 字符串直写进 PTY。当片段含多行命令且目标 Shell 开启了括号粘贴模式或自动缩进时，换行与控制序列行为不一致；关闭 `auto_enter` 时多行中间的 `\n` 仍会在无括号粘贴的远端立即逐行执行而无风险提示。

---

## 四、密钥与账号（Keychain）体验割裂根因

1. **完全缺失内置 SSH 密钥生成、公钥提取与指纹可视化**：
   - 尽管 `Cargo.lock` 已完整编译内置了 `russh 0.65.4` + `ssh-key 0.7.0-rc.12`（原生支持 `Ed25519`、`ECDSA P-256/P-384`、`RSA 2048/4096` 生成、OpenSSH 私钥加密与 SHA256 指纹计算），但 UI 层（[modals.rs](file:///home/wwwroot/mica-term-gpui/src/ui/modals.rs#L1185-L1344)）只提供了一个裸 `Textarea` 让用户手工粘贴 PEM 私钥文本，连「从文件导入私钥」「生成新密钥」「查看/复制 `.pub` 公钥」「一键部署公钥到主机 (`ssh-copy-id`)」全部缺失。
2. **账号密码与 SSH 密钥硬拆互斥，缺少 Termius 式统一「身份（Identity）」体验**：
   - [models.rs](file:///home/wwwroot/mica-term-gpui/src/domain/models.rs#L526-L547) 将 `KeychainEntry` 拆成 `PasswordIdentity` 与 `SshKey` 二选一，无法表达 Termius 中最自然的「一个运维身份 = 默认用户名 + 关联 SSH 密钥（可选附带登录/双因素密码）」。
   - 主机编辑弹窗（[modals.rs](file:///home/wwwroot/mica-term-gpui/src/ui/modals.rs#L830-L846)）用平铺按钮墙选择密钥库条目，条目一多直接撑乱表单，且无法在配置主机时就地新建身份或生成密钥。
3. **主机保存强填 `"root"` 导致凭据用户名继承在真实 UI 中彻底失效（关键隐蔽 Bug）**：
   - [models.rs](file:///home/wwwroot/mica-term-gpui/src/domain/models.rs#L708) 在底层解析器中原本写了 `if effective_user.is_empty() && !entry.username.is_empty() { effective_user = entry.username }`；
   - 然而主机保存表单 [modals.rs](file:///home/wwwroot/mica-term-gpui/src/ui/modals.rs#L945-L948) 却在写入前强制执行 `if user_val.is_empty() { user_val = "root".to_string(); }`，且默认值也是 `"root"`！导致用户在密钥库里配好的 `ubuntu` / `ec2-user` 用户名永远被主机表单的 `"root"` 覆盖，底层继承分支在 UI 路径上成了死代码。
4. **凭据保存错误与数据一致性隐患**：
   - [workspace.rs](file:///home/wwwroot/mica-term-gpui/src/ui/workspace.rs#L1899-L1902) 与 `L2028` 打开编辑弹窗时用 `.ok().flatten().unwrap_or_default()` 将凭据库读取错误静默吞成空密码，若此时点击保存会直接清空原加密凭据；`save_host_node` / `save_keychain` 在凭据写入报错后仍关闭弹窗并修改内存树。

---

## 五、SFTP “没法上传”及文件管理器简陋的 9 条真实根因

针对反馈的 **“SFTP 好像没法上传、不能多选、不能多选复制路径、右键功能少、右键空白不能新建、权限归属不能改”**，经源码与 `russh-sftp 2.4.0` 协议实现逐行深挖，定位出以下完整根因链：

### 5.1 导致“没法上传 / 上传卡死 / 损坏原文件”的 6 条故障链

| 编号 | 故障现象与触发条件 | 精确源码位置 | 真实根因 |
| :---: | :--- | :--- | :--- |
| **S1** | **从系统文件管理器拖入文件/文件夹完全无反应** | [sftp_panel.rs](file:///home/wwwroot/mica-term-gpui/src/ui/sftp_panel.rs#L940-L1222)<br>[window.rs](file:///home/wwwroot/mica-term-gpui/patches/gpui-pre-windows/src/window.rs#L1330-L1410) | Windows / macOS / Linux 的 GPUI 窗口底层均已注册拖放并派发 `ExternalPaths`，但 `SftpPanelView` **未挂载 `.on_drop::<ExternalPaths>` 与 `.drag_over::<ExternalPaths>`**。用户按直觉拖拽上传时界面零响应。 |
| **S2** | **点击上传无弹窗或弹窗被遮挡 / 静默退出；完全不支持上传文件夹与右键上传** | [sftp_panel.rs](file:///home/wwwroot/mica-term-gpui/src/ui/sftp_panel.rs#L283-L296)<br>[sftp_panel.rs](file:///home/wwwroot/mica-term-gpui/src/ui/sftp_panel.rs#L770-L814) | ① `trigger_upload` 直接调无父窗口句柄的 `rfd::AsyncFileDialog::new().pick_files()`（未使用绑定活动窗口 `dialog_owner` 的 GPUI 原生 `cx.prompt_for_paths`），Windows 自绘无边框窗口下存在弹窗落入后台风险，Linux 缺桌面 portal/zenity 时直接静默返回 `None`；<br>② 仅支持选文件，无「上传文件夹」递归上传逻辑；右键菜单与空白区均无上传入口。 |
| **S3** | **能正常列目录，但一上传/下载就报错（且错误被截断隐藏）** | [service.rs](file:///home/wwwroot/mica-term-gpui/src/sftp/service.rs#L325-L359)<br>[sftp_panel.rs](file:///home/wwwroot/mica-term-gpui/src/ui/sftp_panel.rs#L371-L378)<br>[sftp_panel.rs](file:///home/wwwroot/mica-term-gpui/src/ui/sftp_panel.rs#L1196-L1200) | ① 目录浏览复用 `cached_session`，但每次上传/下载都强行调用 `self.create_new_sftp()` 新开独立 SSH Session 子通道。当服务器 `sshd_config` 限制 `MaxSessions 2`（Shell 占 1 + 浏览 SFTP 占 1）时，第 3 条通道直接被服务端拒绝！实际上 `russh-sftp` 的 `Arc<SftpSession>` 原生基于请求 ID 多路复用，完全可安全共享同一 SFTP 会话；<br>② 上传失败后**既不写顶部红色错误条 `error_message`，也不弹 `Notification::error`**，只塞进底部最多显示 6 条、`max_w(180px)` 截断的灰字里，体感就是“点了上传没传上去也没报错”。 |
| **S4** | **SSH 建连强耦合 SFTP 探测，失败时静默把上传目录回退到根目录 `/`** | [ssh/client.rs](file:///home/wwwroot/mica-term-gpui/src/ssh/client.rs#L333-L351) | Shell 启动后必须同步等待开启 SFTP 并 `canonicalize(".")` 后才发出 `Connected`；一旦探测主目录失败，仅打一条日志便将 `initial_dir` 静默设为 `"/"`——普通非 root 账号随后点上传会直接往 `/` 根目录写文件并因无权限失败。 |
| **S5** | **传输进度卡在半途或 `100%` 永久不结束（协议库流水线写无超时）** | [service.rs](file:///home/wwwroot/mica-term-gpui/src/sftp/service.rs#L331-L345)<br>`russh-sftp 2.4.0` `file.rs:277` & `rawsession.rs:380` | `russh-sftp` 普通请求默认有 10 秒超时，但其 `File::poll_write` 调用的 `write_nowait` 绕过了超时包装，且底层发送循环（`client/mod.rs:119`）忽略了 `wr.write_all` 错误。一旦网络抖动或服务端未回某个 `WRITE` ACK，第 9 个分块或末尾 `flush()/shutdown()` 将**永久挂起**；且串行上传循环前一个卡死会阻塞整批后续文件登记。 |
| **S6** | **同名上传失败会导致远端原有同名文件被提前清空为 0 字节** | [service.rs](file:///home/wwwroot/mica-term-gpui/src/sftp/service.rs#L296-L329)<br>`russh-sftp 2.4.0` `session.rs:99` | `sftp.create(remote_path)` 使用 `CREATE \| TRUNCATE \| WRITE` 打开目标路径——在发送第 1 字节数据前，远端同名原文件已被截断清空；若中途断网或本地读取报错，原文件直接损毁。 |

### 5.2 无法多选、右键匮乏、空白区无菜单与权限归属缺失的 3 条根因

1. **单选数据结构与空白区命中层缺失**：
   - [sftp_panel.rs](file:///home/wwwroot/mica-term-gpui/src/ui/sftp_panel.rs#L62) 仅有 `selected_path: Option<String>`，点击事件（`L752-L768`）忽略 `Ctrl/Cmd` 与 `Shift` 修饰键，无法多选或批量复制路径/批量下载/批量删除。
   - [sftp_panel.rs](file:///home/wwwroot/mica-term-gpui/src/ui/sftp_panel.rs#L925-L938) 与 `L1089-L1096` 列表区域仅渲染包裹行高的 `v_flex()`，下方留白处没有任何带 `.context_menu(...)` 的全高命中元素，也没有「新建空文件」功能。
2. **文件类型位判断缺陷与非空目录无法删除**：
   - [service.rs](file:///home/wwwroot/mica-term-gpui/src/sftp/service.rs#L202) 调用的 `meta.is_dir()` 在 `russh-sftp 2.4.0` 中实现为 `contains(FileMode::DIR)`（`0x4000`），而块设备 `0x6000` 与 Socket `0xC000` 均包含 `0x4000` 位，会被误判成可进入的文件夹；双击非目录条目还会把特殊设备文件送入文本编辑器。
   - [service.rs](file:///home/wwwroot/mica-term-gpui/src/sftp/service.rs#L260-L271) `remove` 对目录仅调用单层 `sftp.remove_dir`（`SSH_FXP_RMDIR`），遇到任何含文件的非空文件夹一律失败。
3. **权限（chmod）与归属（chown）从数据层到 UI 全链路缺失，且底层序列化暗藏归零陷阱**：
   - [service.rs](file:///home/wwwroot/mica-term-gpui/src/sftp/service.rs#L49-L57) `RemoteEntry` 丢弃了原始 `permissions: Option<u32>`（丢失 `suid/sgid/sticky` 四位八进制信息）、`uid: Option<u32>`、`gid: Option<u32>` 以及 `SSH_FXP_NAME` 返回的 `longname` 属主显示信息；行 UI 甚至连已有的权限字符串也未展示。
   - **协议库陷阱（Codex 核实 `russh-sftp 2.4.0` `file_attrs.rs:366-369`）**：`FileAttributes` 序列化 `UIDGID` 时写作 `if self.uid.is_some() || self.gid.is_some() { serialize(uid.unwrap_or(0)); serialize(gid.unwrap_or(0)); }`——若只传入 `uid: Some(1000), gid: None` 调 `set_metadata`，库会把 `gid` 静默写成 **`0` (`root`)**！同时 SFTP v3 协议的 `SETSTAT` 原生不支持按用户名字符串（如 `www-data:nginx`）或递归 `-R` 修改，必须与 SSH `exec` 通道协同实现。
