# Mica Term GPUI：总体重构路线图、阶段划分与工程质量约束（计划篇）

> [!NOTE]
> **计划编制原则**：采用 **「高危故障先行 $\rightarrow$ 基础通道沉淀 $\rightarrow$ 界面范式升级 $\rightarrow$ 批量与高级资产闭环」** 的 6 阶段渐进交付策略。
> 每一阶段均可独立通过 `cargo test` 与 Windows 64 位交叉编译构建（`./build-win-64.sh`），零新增 Cargo 第三方依赖，100% 兼容现有用户 `workspace.redb` 与加密凭据文件。

---

## 一、六阶段里程碑总览

```mermaid
flowchart LR
    P1["阶段 1\nSFTP 传输引擎与上传全链路修复\n(通道复用·原生选择框·拖放·目录上传)"] --> P2["阶段 2\nSFTP 现代文件管理器\n(多选·三态右键菜单·递归删·chmod/chown)"]
    P2 --> P3["阶段 3\n去侧边栏架构与 Rex 纯净视觉\n(固定资产库中枢·命令面板·片段 Popover)"]
    P3 --> P4["阶段 4\nSSH 主机多选、批量多标签与分屏网格\n(含 KnownHosts 并发锁)"]
    P4 --> P5["阶段 5\n片段多目标广播与实时键盘同步\n(逐会话 TermMode 安全编码)"]
    P5 --> P6["阶段 6\nTermius 身份模型与 SSH 密钥工作室\n(密钥生成·指纹·一键部署 ssh-copy-id)"]
```

| 阶段 | 里程碑名称 | 解决的核心痛点 | 涉及核心模块 | 独立验收标志 |
| :---: | :--- | :--- | :--- | :--- |
| **Phase 1** | **SFTP 底层可靠性与全渠道上传修复** | 彻底解决“SFTP 没法上传”、`MaxSessions=2` 拒连、无进展死锁、同名文件提前截断清空、不支持拖拽上传与文件夹上传、错误静默截断 | `src/ssh/client.rs`<br>`src/sftp/service.rs`<br>`src/ui/sftp_panel.rs` | 按钮选文件、选文件夹、系统资源管理器直接拖入多文件/目录均可稳定流式上传并带冲突保护与明确报错；Shell 建连不再被 SFTP 阻塞 |
| **Phase 2** | **SFTP 多选、完整右键菜单与权限归属管理** | 解决无法多选、无法批量复制路径、右键简陋、空白处无法右键新建/上传、非空目录删不掉、不能改 `chmod`/`chown`、设备文件误判为目录 | `src/ssh/client.rs`（共享 `exec`）<br>`src/sftp/service.rs`<br>`src/ui/sftp_panel.rs`<br>`src/ui/modals.rs` | 支持 `Ctrl/Cmd`、`Shift`、`Ctrl+A` 多选与保序复制路径；行菜单与空白菜单各司其职零双弹；非空目录安全递归删除；3×3 权限矩阵/四位八进制与用户归属修改闭环 |
| **Phase 3** | **去侧边栏信息架构与 Rex × macOS 视觉净度升级** | 解决左侧栏“土、违和、脏灰感”及常驻侧栏挤压终端问题；完整保留主机/片段/密钥并升级为全宽「资产库中枢」+ 终端内瞬时浮层 | `src/domain/models.rs`<br>`src/domain/shortcuts.rs`<br>`src/ui/theme.rs`<br>`src/ui/vault_view.rs`<br>`src/ui/sidebar.rs`<br>`src/ui/workspace.rs` | 默认无常驻左栏，顶栏左端固定 `[⌂ 资产库]` 随时切换三大资产全宽视图；终端内可通过顶栏 `连接…` / `Cmd(Ctrl)+Shift+P` 秒连主机、通过 `片段 Popover` 零重排发脚本；UI 彻底告别混浊脏灰 |
| **Phase 4** | **SSH 主机多选、整组打开与 2D 分屏网格编排** | 解决 SSH 主机只能一台一台单开的低效问题，支持整组/多选一键开多标签或同屏监控矩阵 | `src/domain/models.rs`<br>`src/ssh/known_hosts.rs`<br>`src/ui/vault_view.rs`<br>`src/ui/sidebar.rs`<br>`src/ui/workspace.rs` | 主机卡片/列表支持多选浮动操作栏与分组一键打开；2~6 台自动排布均衡 2D 分屏树，$>6$ 台自动分片网格标签；并发首次信任指纹零丢失 |
| **Phase 5** | **命令片段多目标投递与实时键盘广播** | 解决片段只能发给当前单机、`.trim()` 破坏脚本缩进及绕过括号粘贴问题；支持一键发往全部已连接 SSH 主机与多机同步敲命令 | `src/terminal/session.rs`<br>`src/ui/terminal_view.rs`<br>`src/ui/modals.rs`<br>`src/ui/workspace.rs` | 支持「当前面板 / 本标签 SSH 分屏 / 全部已连接 SSH / 自选会话」精确投递（自动隔离本地 Shell）；独立键盘广播带醒目琥珀色状态条与一键急停 |
| **Phase 6** | **Termius 身份凭据（Identity）与 SSH 密钥工作室** | 解决密钥账号管理生硬、无法软件内生成密钥、看不到公钥指纹、主机保存强塞 `"root"` 覆盖凭据用户名、缺少一键推公钥的问题 | `src/domain/models.rs`<br>`src/ssh/ keys.rs`（新建）<br>`src/ssh/client.rs`<br>`src/ui/vault_view.rs`<br>`src/ui/modals.rs`<br>`src/ui/workspace.rs` | 零新增依赖原生生成 `Ed25519 / ECDSA / RSA` 密钥对、复制/导出 `.pub`、查看 `SHA256` 指纹；支持「身份 = 用户名 + 密钥 + 密码」继承与组合认证；支持一键 `ssh-copy-id` 部署公钥到远程主机 |

---

## 二、反过度防御与架构整洁度硬约束（AGY × Codex 联合准则）

在后续编码实施与交叉审查中，严格执行以下 4 条工程铁律：

1. **零新增依赖，最大化复用现有底座**：
   - 命令面板直接复用 `gpui_kit::component::command::{Command, CommandState, CommandGroup, CommandItem}`；
   - 终端内片段抽屉直接复用 `gpui_kit::component::popover::Popover`；
   - 文件/目录对话框直接复用 GPUI `cx.prompt_for_paths` / `cx.prompt_for_new_path`，外部拖放直接复用 GPUI `ExternalPaths`；
   - 密钥生成、加密、公钥指纹直接复用已锁定的 `russh::keys`（`ssh_key` + `safe_rng()`）；
   - 远端非交互命令（`chown` 符号名 / 递归权限 / `ssh-copy-id`）统一走 `src/ssh/client.rs` 中**唯一一条**共享 `exec_command` 辅助函数。
2. **单一事实源（Single Source of Truth）**：
   - 主机有效用户名与 `user@host:port` 展示统一由一处纯函数根据 `(SshHostConfig, &[KeychainEntry])` 计算，消除保存表单、列表卡片与连接解析器各自填 `"root"` 的不一致；
   - SFTP 多选集合与主机多选集合共用同一套通用的点击修饰键选择纯函数（单选 / Secondary 切换 / Shift 区间 / 保序导出）；
   - 单标签最大分屏数统一收敛至唯一常量 `MAX_PANES_PER_TAB: usize = 6`；
   - 已连接可投递 SSH 会话统一经 `MicaWorkspace::connected_ssh_targets(cx)` 单一入口枚举。
3. **严禁静默吞错与投机降级**：
   - 严禁把凭据读取错误 `.ok().flatten()` 静默当成空密码写回清空用户密钥；
   - 严禁把 SFTP 主目录探测失败静默降级为根目录 `"/"`；
   - 严禁在 `chown` / `chmod` / `ssh-copy-id` 失败时猜测性自动 `sudo` 或换协议盲试，必须直接展示远端真实退出码与 `stderr` 原因；
   - 严禁在 `russh-sftp` 单改 UID 时传入 `gid: None` 触发底层默认补 `0` 篡改属组。
4. **不堆叠破坏性前端冗余校验**：
   - 文件名只拦截空串、`/`、`\0` 以及单独的 `.` / `..`，完全放行空格、中文、前导 `-`、引号等合法 POSIX 文件名（在 `exec` 调用处通过严格单引号 POSIX 转义保证安全，而不是用正则禁止用户输入特殊字符）；
   - 权限八进制完整支持 `0000` ~ `07777`（含 `4755`、`2775`、`1777` 等合法特殊权限位）；
   - 远端用户名/组名放行含 `.`、`-`、`_`、`$` 的合法系统账户名，交由远端系统命令权威校验。

---

## 三、向后兼容性与风险矩阵

| 风险点 | 潜在后果 | 防护方案 |
| :--- | :--- | :--- |
| **老版本 `workspace.redb` 与加密凭据读取** | 升级后老用户已保存的主机、密码、内联私钥或快捷键丢失 | 保持 `hosts_tree_v1`、`keychain_entries_v1`、`snippets_v1`、`app_settings_v1` 表名与枚举变体名完全不变；所有新增字段全部标记 `#[serde(default)]`，配备真实旧 JSON 快照回归单测。 |
| **习惯左侧常驻栏的老用户升级体验** | 老用户升级后找不到侧边栏开关 | 老配置中已显式保存的 `show_left_sidebar` 原样保留（仅全新配置默认 `false`），顶栏既保留固定 `[⌂ 资产库]` 胶囊，也保留侧栏切换快捷键 `Cmd+B` / `Ctrl+Shift+B`。 |
| **大密钥（RSA 4096）生成阻塞 UI 主线程** | 点击生成密钥时界面卡顿 0.5~2 秒 | 密钥生成与 Passphrase KDF 加密统一放入 `tokio::task::spawn_blocking` 后台线程池，按钮显示生成中禁用态，完成后回到主线程刷新。 |
| **SFTP 软链接递归删除误伤真实目标目录** | 删除指向 `/var/www` 的软链接时把目标目录内容删空 | 递归删除严格基于 `symlink_metadata`（`SSH_FXP_LSTAT`）判断真实类型：凡是 `FileType::Symlink`，一律只调 `remove_file` 删除链接本身，**绝不进入软链接遍历**。 |
| **开启多机键盘广播后在某台机器输入 `sudo` 密码** | 密码明文被广播回显到其他终端的 Shell 命令行中 | 广播模式必须由用户显式开启，开启期间顶栏与每个受控分屏头部持续高亮显示琥珀色广播警示条与目标计数，支持单击或 `Esc` 快捷停止。 |
