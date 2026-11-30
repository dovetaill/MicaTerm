# Mica Term GPUI（云同步专项修复）：三阶段实施路线图、协作监督准则与风险防护矩阵（计划篇）

> [!NOTE]
> **编排策略**：遵循 **AGY × Codex** 联合审定的 **「同步引擎与工作区状态机加固先行 $\rightarrow$ 持久 `SyncSettingsView` 子视图与模态交互闭环 $\rightarrow$ 真实动画/点击/键盘全链路集成测试与双平台验收」** 三阶段正交演进顺序。每个阶段均可独立编译、独立单测验收，**零新增外部依赖，严禁过度防御式编程**。
>
> 配套文档：[13-原因篇](file:///home/wwwroot/mica-term-gpui/docs/13-cloud-sync-ui-and-state-root-causes.md) · [14-方案篇](file:///home/wwwroot/mica-term-gpui/docs/14-cloud-sync-interaction-and-consistency-design.md) · [16-实施篇](file:///home/wwwroot/mica-term-gpui/docs/16-cloud-sync-bugfix-execution-spec.md)

---

## 一、三阶段里程碑总览

```mermaid
flowchart LR
    S1["Stage 1\n同步引擎、跨库隔离与工作区状态机加固\n(目标归一化·跨库清墓碑·零分叉提交·离线关自动同步)"] --> S2["Stage 2\n持久 SyncSettingsView 子视图与弹窗交互重构\n(8输入框持久聚焦·四卡片重排·就地错误横幅·防Enter误关)"]
    S2 --> S3["Stage 3\n真实动画与鼠标键盘交互集成测试 + 跨平台构建\n(正常动画帧下输入/切换/探测/配对/改密/回滚全链路验收)"]
```

| 阶段 | 里程碑名称 | 解决的核心根因 | 涉及核心文件 | 阶段独立验收标准 |
| :---: | :--- | :--- | :--- | :--- |
| **Stage 1** | **同步协议校验、跨金库隔离与工作区状态机修复** | 解决 **R3**（`Locked` 误判）、**R4**（离线无法关 `auto_sync`）、**R7**（跨金库墓碑串扰、同目标 `404` 静默换绑）、**R8**（`redb` 提交后清理失败引发内存分叉、纯拉取短路、改密落盘顺序）、**R9**（关停/防抖世代竞态、时间线单文件连坐、WebDAV 207 目录 `403`）、**R10**（空凭据建连） | `src/sync/model.rs`<br>`src/sync/crypto.rs`<br>`src/sync/http_client.rs`<br>`src/sync/backend.rs`<br>`src/sync/webdav.rs`<br>`src/sync/local_store.rs`<br>`src/sync/engine.rs`<br>`src/ui/workspace.rs` | `cargo test --lib` 全绿：验证空凭据即时拦截、WebDAV 目录 `403` 报 `AuthFailed`、跨金库切换零旧墓碑泄漏、`redb` 提交后清理报错仍同步更新工作区内存、离线可立即关闭 `auto_sync`、未启用配置缺密码保持 `Disabled` |
| **Stage 2** | **持久 `SyncSettingsView` 子视图与弹窗键盘/反馈闭环** | 彻底根治 **R1**（8 个 `Input` 失焦无法输入、6 大预设/开关/复选框回弹点不动、空时间线循环请求）、**R2**（工作区状态观察刷新）、**R3**（就地 `error_banner_el` + 动态主密码提示）、**R4/R5**（四卡片保存边界、预设切换保留原凭据、探测世代防串写、成功后清提交密码并刷时间线）、**R6**（主窗/改密窗/回滚窗 `Enter` 键陷阱） | `src/ui/modals.rs`<br>`src/ui/workspace.rs` | 真实窗口（含默认 250ms 动画）下打开「数据云同步」：全部 8 个输入框可聚焦连续输入、显隐密码；6 个云厂商预设、2 个开关、4 个范围复选框点击即时响应不回弹；探测/配对/改密/时间线报错均在弹窗内就地清晰可见；按 `Enter` 不误关设置窗或回滚确认窗 |
| **Stage 3** | **端到端交互级 GPUI 回归测试与 Windows 构建验收** | 补齐 **R10** 测试盲区，防止未来重构再次引入渲染闭包克隆失焦或弹窗交互退化 | `tests/settings_ui.rs`<br>全工作区构建脚本 | 新增非 `reduce_motion` 真实交互测试：通过真实鼠标点击与键盘事件驱动 `SettingsTab::Sync` 完成预设切换、输入框键入、探测、首次配对、修改主密码、切换页签保草稿、确认框回滚全流程；`cargo test --locked` 与 `bash build-win-64.sh --skip-publish` 一次通过 |

---

## 二、AGY × Codex 协作分工与反过度防御硬约束

1. **严格单一事实源（Single Source of Truth）**：
   - **目标等价性比较**：UI 草稿比对与工作区换绑检测统一调用 `http_client::is_same_sync_target`，绝不在 `modals.rs` 再手写一套裸字符串对比；
   - **客户端前置参数校验**：非空凭据检查与 URL 归一化统一收口在 `build_sync_client` -> `NormalizedSyncTarget::new`，UI 层直接展示其返回的 `SyncError`，不在前端按钮回调重复堆砌一套正则或白名单校验；
   - **内联错误渲染**：探测、配对保存、历史时间线与修改主密码弹窗统一复用 `modals.rs` 现成的 `error_banner_el`，不发明第二套错误提示组件。
2. **严禁静默吞错与投机降级**：
   - 严禁在 `manifest` 丢失（已激活绑定同目标 `404`）、`schema_version` 不兼容、WebDAV 目录 `403` 或本机 `KEY_SYNC_CONFIG` / `KEY_SYNC_META` 读取损坏时静默回退默认值覆盖用户数据；读取本机配置若一侧损坏，保留读成功的一侧并阻断盲目覆盖，明确报错；
   - `MicaWorkspace` 中保存主机/密钥/片段若底层 `redb` 写入失败，立即弹错并返回失败，不虚假递增 `local_mutation_seq`。
3. **AGY 对 Codex 的强制代码复审纪律**：
   - 若委派 `codex` 协助编写子模块代码，AGY 必须在下发指令中附带上述最小改动与反过度防御约束；
   - 每阶段完成后，AGY 亲自逐文件审查 `git diff`，剔除任何多余包装层、冗余防御重查或静默兜底，并独立运行 `cargo clippy`、`cargo test --locked` 与 Windows 交叉构建验收。

---

## 三、关键风险与确定性防护矩阵

| 风险场景 | 潜在问题 | 确定性防护设计 |
| :--- | :--- | :--- |
| **默认开启窗口动画（250ms `SlideDown` + `Switch` 弹簧）导致弹窗每帧重跑 builder** | 若表单状态挂在每次 builder 临时构造的对象上，动画期间连续 15+ 帧重造输入框冲掉焦点 | `Entity<SyncSettingsView>` 在弹窗生命周期内只创建 1 次，builder 仅挂载 `Entity` 句柄；所有输入框 `Entity<InputState>` 与 `FocusHandle` 全程恒定不变。 |
| **从“外观与主题”切到“数据云同步”，改了一半草稿又切去“快捷键”再切回来** | 若每次切页签重建 `SyncSettingsView`，用户刚填了一半的 AccessKey / Bucket 瞬间丢失 | 同一次偏好设置弹窗会话共享同一个 `OnceCell<Entity<SyncSettingsView>>`（装在 `Rc` 内供事件与渲染共享），切页签往返 100% 保留未提交草稿。 |
| **用户先在设置里点开其他厂商预设浏览，再点回当前已启用的厂商并点保存** | 原实现切换预设即清空 `user` / `secret`，点回来后保存会把空密码写进凭据库导致同步鉴权断开 | `SyncSettingsView` 缓存初始已保存服务的 `(provider, endpoint, user, secret)`，切回已保存 `provider` 时自动还原原字段与密钥；切往其他未保存 `provider` 时清空，兼顾防误清与防串泄。 |
| **在此设备停用云同步后，用户想从本机 `sync_backups/` 恢复保护快照** | 若 `disable_sync` 清空了 `vault_id`，本地加密备份将因找不到对应 `sync/vault_key/<vault_id>` 而无法解密 | `disable_sync` 严格只置 `enabled = false`、保留 `vault_id`；而 `setup_or_pair_vault` 仅在 `already_enabled && same_target` 时拦截远端 `manifest 404`，停用状态下允许在空目录重新建库。 |
| **修改主密码后，用户在父设置页改了同步范围再次点击“保存配置并立即同步”** | 父表单主密码框若残留改密前输入的旧密码，配对时优先使用输入框密码校验远端新 `manifest`，必报 `InvalidMasterPassword` | 配对成功或改密成功后，自动清空与本次已提交密码相同的 `password` 输入框，后续保存自动走已更新的本机缓存新主密钥，且无需重复跑 Argon2id。 |
| **网络慢请求探测（耗时 3s）期间用户修改了 Endpoint 或关闭了设置弹窗** | 3s 后旧探测返回，把新修改的错误地址标成绿色“连接成功”，或向已关闭弹窗乱推状态 | 每次发起探测或变更目标递增 `probe_seq`，回调通过 `WeakEntity<SyncSettingsView>` 校验 `this.probe_seq == req_seq`，过期结果直接丢弃。 |
