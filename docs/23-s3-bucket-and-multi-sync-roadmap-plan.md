# Mica Term GPUI（V5 对象存储自动建桶与多同步源管理）：四阶段实施路线图、反过度防御监督结论与风险防护矩阵（计划篇）

> [!NOTE]
> **编排策略**：遵循 **AGY × Codex** 联合审定的 **「S3 桶级 URI 规范化与签名建桶原语 $\rightarrow$ 探测只读提示与配对按需自动建桶门禁 $\rightarrow$ 多存储本地档案与分槽凭据原子持久化 $\rightarrow$ GPUI 状态归属透明化交互与全链路回归测试」** 四阶段正交演进顺序。每个阶段均可独立编译、独立单测验收，**零新增第三方依赖，严禁过度防御式编程**。
>
> 配套文档：[21-原因篇](file:///home/wwwroot/mica-term-gpui/docs/21-s3-bucket-and-multi-sync-root-causes.md) · [22-方案篇](file:///home/wwwroot/mica-term-gpui/docs/22-s3-bucket-and-multi-sync-architecture-design.md) · [24-实施篇](file:///home/wwwroot/mica-term-gpui/docs/24-s3-bucket-and-multi-sync-execution-spec.md)

---

## 一、四阶段里程碑总览

```mermaid
flowchart LR
    S1["Stage 1\nS3 桶级 URI 规范化\nCreateBucket 签名与缺桶错误拆分"] --> S2["Stage 2\n只读探测反馈与配对按需建桶门禁\n同金库基线读取修复"]
    S2 --> S3["Stage 3\n按预设隔离档案 KEY_SYNC_PROFILES\n分槽凭据向后兼容与原子提交"]
    S3 --> S4["Stage 4\nSyncSettingsView 生效源/切换源双态交互\n重置预设配置与 880×560 全链路回归"]
```

| 阶段 | 里程碑名称 | 解决的核心问题 | 涉及核心文件 / 模块 | 阶段独立验收标准 |
| :---: | :--- | :--- | :--- | :--- |
| **Stage 1** | **S3 桶级 URI 修正、`CreateBucket` 协议原语与精确错误分类** | 修复 Path-Style 桶级请求末尾多余 `/`；拆分 `SyncError::BucketNotFound`；实现覆盖四大 S3 预设的签名 `S3Backend::create_bucket`（含 `LocationConstraint` XML 与 `content-type` 签名、`409 BucketAlreadyOwnedByYou` 幂等与 `BucketAlreadyExists` 重名报错） | `src/sync/model.rs`<br>`src/sync/http_client.rs`<br>`src/sync/s3.rs`<br>`src/sync/backend.rs` | 独立签名向量断言通过（含 `PUT /my-first-bucket` 固定向量 `15a5da99...`、既有 AWS Virtual-Hosted 列表向量与对象 PUT 向量零退化）；回环 HTTP 精确校验无尾斜杠 `request-target`、XML Body、`404 NoSuchBucket`、`409` 双分支与 `403` |
| **Stage 2** | **探测只读提示、配对自动建桶门禁与基线读取修复** | 「测试连接」遇缺桶保持 **0 次写请求** 并返回 `RemoteProbeOutcome::BucketMissing`；「首次/新建配对」在前置校验主密码非空后自动执行至多 **1 次** `CreateBucket` 并复查初始化；已绑定金库所有路径严禁自动建桶；修复草稿配对时 `SyncRound::base` 误报 `MissingMasterKey` | `src/sync/engine.rs`<br>`src/sync/backend.rs` | 请求计数断言：探测缺桶 `PUT == 0`、缺主密码保存 `PUT == 0`、新建配对缺桶 `PUT == 1` 并完成 `r1` 发布；建桶响应丢失自动对账恢复；已绑定桶被删在轮询/改密/回滚/重连时均 `PUT == 0` 且精准报 `BucketNotFound` |
| **Stage 3** | **多同步源本地档案记忆、分槽凭据隔离与旧版无缝迁移** | 新增 `KEY_SYNC_PROFILES`（`sync_profiles_v1`）与 `sync_backend_secret_key_for(provider)` 分槽存储，解决切到 S3 后坚果云配置与密码被覆盖丢失的问题；消除远端刚完成就提前覆盖活动源凭据的半残窗口；透明兼容旧版 `sync/backend_credentials` | `src/domain/credentials.rs`<br>`src/domain/mod.rs`<br>`src/storage/store.rs`<br>`src/sync/model.rs`<br>`src/sync/local_store.rs`<br>`src/sync/engine.rs` | 从旧版单槽坚果云配置出发，切往通用 S3 建桶同步后重启，再切回坚果云：两侧配置、范围、已绑定 `vault_id` 与独立后端密码 100% 完好且无需重输主密码；模拟本地 `redb` 提交失败时原活动源配置与凭据零损坏 |
| **Stage 4** | **`SyncSettingsView` 状态归属透明化与 UI 集成回归** | 顶部状态卡明确展示「当前生效同步源」；切换预设完整回填档案或重置干净默认值（消除 `region/bucket` 残留）；新增切换提示文案、「重置此预设已存配置」入口与琥珀色缺桶探测横幅；隔离候选切换失败不污染当前生效源状态 | `src/ui/modals.rs`<br>`src/ui/workspace.rs`<br>`tests/settings_ui.rs` | `880×560` 最小窗口下切换 10 个预设零残留、零串泄；模拟 `s3.stored.cloud` 空账号不预建桶一键保存开启同步全流程通过；坚果云 $\leftrightarrow$ 通用 S3 $\leftrightarrow$ Git 往返切换 UI 集成测试全绿；`cargo clippy` 与 `cargo test --locked` 全部通过 |

> **可选 Stage 5（待您审阅决定）**：若您确认需要开启 [22-方案篇第三节](file:///home/wwwroot/mica-term-gpui/docs/22-s3-bucket-and-multi-sync-architecture-design.md) 的 **「方案 C：一主多备单向加密灾备镜像」**，将在 Stage 4 验收后作为独立阶段追加实施，保持主同步引擎代码清晰解耦。

---

## 二、AGY 反过度防御监督结论（哪些必改、哪些坚决剔除）

在 AGY × Codex 联合审查过程中，我们严格对照反过度防御准则对所有候选设计进行了筛查：

| 设计议题 | 审定结论 | 监督理由说明 |
| :--- | :---: | :--- |
| 拆分 `SyncError::BucketNotFound` + 修正 Path-Style `bucket_uri` 无尾斜杠 | **必改（直击根因）** | 仅十余行代码，同时解决报错指代不明、引擎无法区分缺桶与缺文件、以及严格路由 S3 网关拒绝 `/bucket/` 的三大真实问题。 |
| `sign_s3_v4_request` 支持传入额外请求头（如建桶非空 XML 的 `content-type`）统一参与签名 | **必改（单一事实源）** | 直接扩展现有唯一签名函数参数列表，绝不为 `CreateBucket` 复制粘贴第二套 SigV4 签名实现。 |
| 按 `SyncProviderKind` 独立持久化档案（`KEY_SYNC_PROFILES`）+ 分槽凭据键（`sync/backend_credentials/<provider>`） | **必改（极简无损切换）** | 彻底消除跨预设覆盖，且切往 S3 写 `generic_s3` 槽天然不会覆盖 `jianguoyun_webdav` 槽，向后回退读取旧键仅需 5 行代码。 |
| 在首次设置界面新增强制勾选的「仅接入已有金库」复选框 | **剔除（增加心智负担）** | 普通用户看到多余复选框反而困惑；通过「测试连接只读提示缺桶 + 未绑定新目标保存自动建桶 + 已绑定档案重连强制要求清单存在 + 提供显式重置入口」即可自然覆盖全部意图。 |
| 为每个预设维护 A/B 双交替凭据槽 + 为本机基线维护 `base_snapshot_a / b` 双槽指针状态机 | **坚决剔除（过度防御）** | 与 [13-原因篇](file:///home/wwwroot/mica-term-gpui/docs/13-cloud-sync-ui-and-state-root-causes.md#L116) 剔除复杂 WAL 准则一致：分槽凭据已彻底隔离不同服务商秘密，把凭据落盘收拢到工作区本地提交入口即可消除跨服务半残错位，无需给 `LocalSyncMeta` 增加双文件切换槽。 |
| `CreateBucket` 遇 `400 / 403` 自动猜测换空 Body、换地域、换 Path-Style 循环盲试 | **坚决禁止（投机降级）** | 盲目重发会掩盖真实配置错误（如填错地域、缺 `-APPID` 或无建桶权限），且多发无效写请求；按四大预设官方规范一次确定性发包、遇错原样明确返回。 |
| 在客户端手写死板的 AWS RFC 桶名正则拦截器 | **坚决禁止（冗余破坏性校验）** | 不同兼容存储（如七牛空间名、自建网关、含大写或特殊规则的兼容桶）合法字符集不同，只需校验非空并进行标准 URL 路径/主机编码，合法性交由服务端权威判定。 |

---

## 三、关键风险与确定性防护矩阵

| 风险场景 | 潜在后果 | 确定性防护设计 |
| :--- | :--- | :--- |
| **新设备本想连已有桶 `mica-sync`，手滑输成 `mica-snyc` 点「测试连接」** | 在云端误建拼写错误的空桶，或误以为目标桶为空 | 「测试连接」对 S3 严格 **0 次写请求**，返回琥珀色提示明确告知“桶尚不存在：首次初始化点保存会自动建桶，接入已有金库请检查桶名与地域拼写”。 |
| **用户漏填同步加密主密码就点「保存并开启云同步」** | 先在远端把空桶建出来了，下一秒才报错“请输入主密码”留下空桶 | `setup_or_pair_vault` 捕获 `BucketNotFound` 后，在调用 `create_bucket()` **之前**先校验 `!password.trim().is_empty()`，缺密码时 0 次建桶直接返回 `MissingMasterKey`。 |
| **用户使用仅授权单桶读写、无账号级 `CreateBucket` 权限的受限子账号密钥** | 若每次先发 `CreateBucket` 会直接 `403` 导致已建好的桶也无法使用 | 始终**先发只读 `ListObjectsV2`**；桶已存在时直接 `200 OK` 通过，全程 **0 次 `CreateBucket` 调用**，100% 兼容最小权限桶级策略；仅当桶真不存在时才尝试建桶并在 `403` 时给出精准权限提示。 |
| **公有云桶名已被他人注册（如填了 `test` 或 `backup`）** | 返回 `409 BucketAlreadyExists` 或 `403 AccessDenied` 用户看不懂 | 精确拦截 `BucketAlreadyExists` 并给出中文指引：“该存储桶名称已被其他账号占用（对象存储桶名全局唯一），请更换更具唯一性的名称”。 |
| **已开启坚果云同步，尝试切换至通用 S3 时填错了 SecretKey 保存失败** | 顶部状态栏把正在正常运行的坚果云也标成红色同步异常 | `report_sync_error` 识别 `is_pair && !same_target && self.sync_config.enabled`：候选目标配对失败仅在下方配置卡就地展示错误横幅，原生效源（坚果云）状态与后台轮询保持健康运行。 |
| **用户在通用 S3 新增了 2 台主机后，又切回之前保存过的坚果云档案** | 用户不确定新增主机去哪了，或者旧坚果云删除墓碑误杀新主机 | 切回不同 `vault_id` 的旧档案时，继续复用 `clean_local` 跨库无墓碑合并契约并自动落盘 `pre-first-sync` 本地加密备份，使本机当前存活资产安全合入目标库，零静默丢数据。 |
