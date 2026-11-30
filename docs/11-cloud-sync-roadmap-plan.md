# Mica Term GPUI（V3 云同步）：四阶段实施路线图、工程铁律与风险防护矩阵（计划篇）

> [!NOTE]
> **编排策略**：遵循 **AGY × Codex** 联合审定的 **「密码学封包与纯函数合并引擎先行 $\rightarrow$ 本地原子提交与凭据库加固 $\rightarrow$ WebDAV & S3 四云协议后端 $\rightarrow$ 防抖调度器与 GPUI 交互闭环」** 四阶段正交演进顺序。每个阶段均可独立编译、独立单测验收，**100% 复用 `Cargo.lock` 已锁定依赖，零新增原生 C/TLS 库**。
> 配套文档：[09-原因篇](file:///home/wwwroot/mica-term-gpui/docs/09-cloud-sync-root-causes-and-industry-analysis.md) · [10-方案篇](file:///home/wwwroot/mica-term-gpui/docs/10-termius-e2ee-sync-architecture-design.md) · [12-实施篇](file:///home/wwwroot/mica-term-gpui/docs/12-cloud-sync-step-by-step-execution-spec.md)

---

## 一、四阶段里程碑总览

```mermaid
flowchart LR
    S1["Stage 1\nE2EE 密码学封包与三路合并引擎\n(Argon2id·XChaCha20·A+B并集·树自愈)"] --> S2["Stage 2\n本地原子持久化与凭据库加固\n(单事务redb·加密Base·保护快照·变更序号)"]
    S2 --> S3["Stage 3\nWebDAV & S3 SigV4 统一传输层\n(坚果云·腾讯COS·阿里OSS·七牛Kodo)"]
    S3 --> S4["Stage 4\n后台单飞同步引擎与 GPUI 交互界面\n(5s防抖·飞行期编辑重合并·设置与快照回滚)"]
```

| 阶段 | 里程碑名称 | 解决的核心问题 | 涉及核心文件 / 模块 | 阶段独立验收标准 |
| :---: | :--- | :--- | :--- | :--- |
| **Stage 1** | **领域同步投影、E2EE 加密封包与三路合并纯函数** | 解决敏感凭据端到端加密、内置片段随机 ID 翻倍、新设备拉取判定、双老设备 `{A}+{B}={A,B}` 合并、日常三路合并及目录树断链/成环自愈 | `Cargo.toml`<br>`src/sync/mod.rs`<br>`src/sync/model.rs`<br>`src/sync/crypto.rs`<br>`src/sync/merge.rs`<br>`src/domain/models.rs` | 纯内存单元测试全绿：覆盖 Argon2id 密钥派生、主密码错误 vs 密文篡改精确报错、纯新设备只拉取、双老设备合出 `{A,B}`、单边删改不受时钟偏差影响、并发互移目录断环、内置片段零翻倍 |
| **Stage 2** | **本地原子提交边界、凭据库修复与本地加密备份** | 修复 `FallbackCredentialStore` Keyring 旧值回读与建钥竞态，提供 `WorkspaceStore` 单写事务原子提交，保证 `Base` 与冲突保护快照全程密文落盘 | `src/domain/credentials.rs`<br>`src/storage/store.rs`<br>`src/sync/local_store.rs` | 验证凭据更新后重启绝不回读旧 Keyring 值；验证 `workspace.redb` 内零明文密码/PEM 残留；验证覆盖本地未推送更改前自动生成加密保护快照且可完整解密还原；验证目录折叠不触发变更序号而改密码触发 |
| **Stage 3** | **WebDAV & S3 SigV4 传输后端与四云预设归一化** | 实现零 C 依赖 `hyper-rustls` 客户端、WebDAV（坚果云逐级建目录与 207 解析）、S3 `AWS4-HMAC-SHA256` 签名、四云 URL 归一化及无锁分支发现发布协议 | `src/sync/http_client.rs`<br>`src/sync/backend.rs`<br>`src/sync/webdav.rs`<br>`src/sync/s3.rs` | 通过 AWS SigV4 标准签名测试向量；通过腾讯云 COS / 阿里云 OSS / 七牛云 Kodo / 坚果云 URL 归一化与双桶名去重测试；通过本地 Mock WebDAV & S3 服务器的并发双写（忽略 `If-Match` 场景）自动分支合并与快照保留修剪测试 |
| **Stage 4** | **单飞防抖调度器、运行时热刷新与 GPUI 云同步界面** | 闭环启动拉取、本地变更 5s 防抖自动同步、网络飞行期并发编辑二次合并、SSH 重连新凭据生效、自定义主题热重载，以及顶栏菜单、资产库胶囊与设置页时间轴恢复 UI | `src/sync/engine.rs`<br>`src/ui/workspace.rs`<br>`src/ui/vault_view.rs`<br>`src/ui/modals.rs`<br>`src/terminal/session.rs`<br>`tests/settings_ui.rs` | 慢速上传中途修改主机密码不丢失；SSH 会话与 SFTP 传输中后台拉取零中断、点击重连立即用新密码；自定义主题同步后不回退默认主题；`880×560` 最小窗口下 `SettingsTab::Sync` 无裁切；全量 `cargo test --locked` 与 `build-win-64.sh --skip-publish` 构建通过 |

---

## 二、工程整洁度与反过度防御硬约束（AGY × Codex 共同准则）

1. **零新增外部未锁定依赖，零新增原生 C / OpenSSL 库**：
   - `Cargo.toml` 新增直接声明均精确指向 `Cargo.lock` 中已存在的版本：`argon2 = "0.6.0"`（`alloc`）、`hkdf = "0.12.4"`、`hmac = "0.12.1"`、`flate2 = "1.1.11"`、`roxmltree = "0.21.2"`、`url = "2.5.9"`、`percent-encoding = "2.3.2"`、`base64 = "0.22.1"`、`hex = "0.4.3"`、`http = "1.5.0"`、`http-body-util = "0.1.5"`、`bytes = "1.12.2"`、`hyper = "1.12.0"`、`hyper-util = "0.1.21"`、`hyper-rustls = "0.27.10"`（启用 `aws-lc-rs` 复用 `russh` 同一原生密码底座）与 `rustls-native-certs = "0.8.5"`。
   - **严禁引入 `aws-sdk-s3` 或 `reqwest` 默认 `ring` 栈**，杜绝双套密码库并存与国内对象存储非标校验头报错。
2. **严格单一事实源（Single Source of Truth）**：
   - **唯一封包格式**：远端 `snapshots/*.mica.enc`、本机三路合并基准 `base_snapshot.mica.enc`、本机安全保护快照 `sync_backups/*.mica.enc` 共用**同一个 `EncryptedSnapshotEnvelope` 编解码实现**，不维护两套加密文件格式；
   - **唯一合并纯函数**：日常同步、双老设备首次接入、并发兄弟快照收敛以及历史快照「合并找回」共用**同一个 `merge_vault_payloads` 纯函数**；
   - **唯一 URL / Endpoint 归一化器**：连接测试、S3 SigV4 签名计算与实际 HTTP 请求发送共用同一份归一化后的 `(scheme, authority, bucket_host_or_path, encoded_prefix)` 结构，彻底杜绝“签名算一套路径、发送走另一套路径”导致的 `403 SignatureDoesNotMatch`；
   - **拒绝过度防御的复杂 WAL 仪式**：本地应用远端合并结果时，依靠确定性落盘顺序（`写加密保护备份 -> 写新增/更新凭据与主题文件 -> 单笔 redb 写事务原子提交全部元数据 -> 清理已删凭据与旧主题文件`）即可天然保证崩溃安全（事务提交前断电自动回滚、旧凭据未删；提交后新数据完整），无需额外发明复杂的待办重放状态机。
3. **严禁静默吞错与失真降级**：
   - 严禁在解密失败、`manifest` HMAC 校验失败、`401/403` 鉴权失败或 `404` 金库丢失时执行 `.unwrap_or_default()` 或静默当成“空金库”重新建库覆盖远端！只有**首次绑定且远端明确返回 `manifest.json` 不存在（`404`）**时才允许初始化新金库；
   - 区分错误语义反馈给用户：主密码不匹配 vs 远端快照损坏 vs 坚果云 `401` 需应用密码 vs `429/503` 限流退避 vs 网络超时；
   - 将 `MicaWorkspace` 中资产增删改路径的 `let _ = self.store.save_*` 收敛至统一的 `commit_syncable_mutation(...)` 辅助入口：既统一错误通知，又精确递增 `local_mutation_seq` 触发防抖同步。

---

## 三、关键风险与确定性防护矩阵

| 风险场景 | 潜在后果 | 确定性防护设计 |
| :--- | :--- | :--- |
| **新设备接入时把空库传上云端，覆盖老设备数据** | 云端几十台主机被清空 | 双重硬门禁：① 已存在 `manifest.json` 时绝不走建库分支；② 无本地 `Base` 且本地无用户创建资产（剔除未改动的内置初始片段后为空）时，合并器确定性走只拉取（Pull-Only）路径。 |
| **老设备 A（主机 A）与老设备 B（主机 B）首次配对** | 一方覆盖另一方 | 无 `Base` 非空接入时：① 强制先写本机 `pre-first-sync` 加密快照；② 按实体 ID 并集合并产出 `{A, B}`；③ 同 ID 异内容保留冲突副本，确保两边既有资产 100% 并存。 |
| **阿里云 OSS / 坚果云忽略 `If-Match` 导致双机同秒并发上传丢更新** | 先上传设备的改动被后上传设备的 `manifest.json` 覆盖隐藏 | 快照采用随机 `commit_id` 独立文件名永不互覆；每次执行 Push 更新 `manifest.json` 前列举 `snapshots/` 核对是否存在未在祖先链中的兄弟提交，若发现立即拉取在内存做三路合并生成合并节点后再提交指针。 |
| **后台慢网上传（耗时 2s）期间，用户又在界面改了密码或新建了主机** | 上传完成回调直接用 2s 前的快照覆盖 `MicaWorkspace`，吞掉刚才的新操作 | 任务启动时记录快照 `L0` 与序号 `seq_0`；网络返回确认远端状态 `R` 后回到 UI 线程，若当前 `local_mutation_seq > seq_0`，以 `L0` 为临时基准对 `(L0, 当前实时内存态, R)` 执行 `<1ms` 内存重合并，只将远端增量并入当前内存，并自动排入下一轮防抖上传。 |
| **弹窗正在编辑主机 A 时，后台同步恰好更新或删除了主机 A** | 用户点保存后静默覆盖云端新修改，或把刚删掉的主机死灰复燃 | 打开主机/密钥/片段编辑弹窗时记录该实体的当前指纹摘要；点击保存时若发现该实体在后台已被同步修改或删除，保留用户草稿并弹出明确确认提示（「该项已被其他设备更新/删除，是否仍以当前草稿保存？」）。 |
| **Windows 与 macOS 跨系统同步自定义主题与快捷键** | 自定义主题因未加载先被 `reconcile_settings` 重置为默认主题；Mac 的 `Cmd+C` 覆盖破坏 Windows | 同步落盘时**严格先写 `themes/` 文件并调用 `ThemeRegistry::global().reload()`，再执行 `reconcile_settings` 与 `apply_workspace_theme`**；自定义主题文件名做跨平台大小写碰撞检查；快捷键 `overrides` 按 `windows_linux` 与 `macos` 分槽存储。 |
| **恶意或损坏的远端 `manifest` 传入超大 Argon2 参数或压缩炸弹** | 耗尽客户端内存卡死崩溃 | 在执行 KDF 前校验参数合理上限（`m <= 256 MiB, t <= 10, p <= 16`）；`XChaCha20-Poly1305` AEAD 验签解密通过后，使用 `std::io::Read::take(32 * 1024 * 1024)` 限制最大解压体积为 `32 MiB`。 |
