# Mica Term GPUI（V5 对象存储自动建桶与多同步源管理）：S3 按需建桶协议、按预设档案隔离与灾备镜像架构设计（方案篇）

> [!NOTE]
> **核心设计准则**：**「测试连接保持 S3 只读防污染 $\times$ 首次/新建配对一键自动 `CreateBucket` $\times$ 单一权威活动同步源 + 按预设独立持久化配置与凭据档案 $\times$ 清晰透明的状态归属 UI」**——零新增第三方依赖、零猜测性静默重试、100% 保持现有 E2EE 密码学与三路合并契约。
>
> 配套文档：[21-原因篇](file:///home/wwwroot/mica-term-gpui/docs/21-s3-bucket-and-multi-sync-root-causes.md) · [23-计划篇](file:///home/wwwroot/mica-term-gpui/docs/23-s3-bucket-and-multi-sync-roadmap-plan.md) · [24-实施篇](file:///home/wwwroot/mica-term-gpui/docs/24-s3-bucket-and-multi-sync-execution-spec.md)

---

## 一、S3 按需自动建桶（`CreateBucket`）协议与安全边界设计

### 1.1 何时自动建桶、何时严禁建桶？（唯一门禁矩阵）

为了既让新用户（如 `s3.stored.cloud`、MinIO、AWS S3、腾讯云 COS、阿里云 OSS、七牛云 Kodo）**无需登录后台手动建桶即可一键开启同步**，又彻底杜绝“手滑拼错桶名乱建空桶”与“运行中桶丢失被静默掩盖”，严格按操作意图分流：

```mermaid
flowchart TD
    Start["S3 操作进入"] --> IsProbe{"是 [测试连接]\n(probe_remote_target)?"}
    IsProbe -- "是 (保持 S3 0 次写操作)" --> ListProbe["GET ListObjectsV2 (max-keys=1)"]
    ListProbe -- "200 OK + 有 manifest" --> ProbeExist["提示：连接成功，检测到已有金库"]
    ListProbe -- "200 OK + 无 manifest" --> ProbeEmpty["提示：连接成功，存储桶已就绪（保存后初始化金库）"]
    ListProbe -- "404 NoSuchBucket" --> ProbeMissing["返回 BucketMissing（琥珀色提示）：\n当前存储桶尚不存在；若为首次初始化，点击「保存」将自动创建；\n若要接入已有金库，请核对桶名与地域拼写"]

    IsProbe -- "否：保存配对 / 常规同步 / 改密 / 历史" --> NeedExist{"require_existing_manifest == true\n或 非 setup_or_pair_vault 操作?"}
    NeedExist -- "是（已绑定金库 / 常规轮询 / 切回已绑定旧档案）" --> StrictRead["严禁自动建桶（0 次桶级 PUT）\n遇 NoSuchBucket 直接报「未找到远端存储桶」"]
    NeedExist -- "否（首次开启新桶 / 切换未绑定新桶 / 停用后显式重建）" --> ReadyCheck["执行初始 ensure_ready()"]
    ReadyCheck -- "200 OK" --> NormalPair["读取 manifest -> 接入已有金库 或 初始化新金库"]
    ReadyCheck -- "SyncError::BucketNotFound" --> CheckPwd{"用户输入的主密码非空?"}
    CheckPwd -- "为空" --> RejectBeforePut["立即返回 MissingMasterKey\n（0 次 PUT，绝不先建空桶再报错！）"]
    CheckPwd -- "非空" --> CreateOnce["发送唯一 1 次签名 PUT CreateBucket"]
    CreateOnce -- "200/201/204 或 409 BucketAlreadyOwnedByYou" --> Reverify["重新执行 ensure_ready() + 读取 manifest\n初始化加密金库 r1（若并发已有清单则验签合并）"]
    CreateOnce -- "409 BucketAlreadyExists / 403 AccessDenied / 其他" --> ReportExact["原样返回明确中文错误（绝不盲目换参重发）"]
```

> [!TIP]
> **为什么「测试连接」收到 `NoSuchBucket` 时只提示“端点报告桶尚不存在，保存时将自动创建”，而不直接显示绿字“密钥鉴权成功”？**
> 因为部分 S3 兼容网关在路由阶段会先查桶是否存在、后校验 SigV4 签名，且账号的 `ListBucket` 权限不代表一定拥有 `CreateBucket` 权限。诚实提示“桶尚不存在，保存时将自动创建”既给足了用户确定性预期，又避免了错误密钥下的假阳性误导与拼写污染。

### 1.2 单一桶级 URI 构造规范（根治 Path-Style 尾斜杠问题）

在 [http_client.rs](file:///home/wwwroot/mica-term-gpui/src/sync/http_client.rs) 的 `NormalizedSyncTarget` 中，将“桶本身资源地址（`bucket_uri`）”与“桶内对象地址（`object_uri`）”精确分离，同时保留反向代理子路径（如 `https://nas.example.com/s3`）、自定义端口与排序后的查询串：

| 寻址模式 | `self.base` 示例 | `bucket_uri(&[])`（`CreateBucket`） | `bucket_uri(&[("list-type","2"), ...])`（`ListObjectsV2`） | `object_uri("manifest.json")`（前缀 `MicaTerm`） |
| :--- | :--- | :--- | :--- | :--- |
| **Path-Style**<br>（`通用 S3` 默认） | `https://s3.stored.cloud/my-first-bucket` | `PUT https://s3.stored.cloud/my-first-bucket`<br>（`uri.path() == "/my-first-bucket"`，**无尾斜杠**） | `GET https://s3.stored.cloud/my-first-bucket?list-type=2&...` | `GET https://s3.stored.cloud/my-first-bucket/MicaTerm/manifest.json` |
| **Virtual-Hosted**<br>（AWS / COS / OSS / Kodo） | `https://my-bucket.s3.amazonaws.com` | `PUT https://my-bucket.s3.amazonaws.com/`<br>（`uri.path() == "/"`） | `GET https://my-bucket.s3.amazonaws.com/?list-type=2&...` | `GET https://my-bucket.s3.amazonaws.com/MicaTerm/manifest.json` |

### 1.3 四大 S3 预设的 `CreateBucket` 请求体与签名规范

在 `NormalizedSyncTarget` 中保留 `provider: SyncProviderKind`，由 `S3Backend::create_bucket(&self)` 按各云存储官方协议确定性生成请求体（零猜测性回退重试）：

| 预设类型 (`SyncProviderKind`) | 归一化 `region` | `CreateBucket` 请求 Body | 额外请求头（纳入 SigV4 `SignedHeaders`） | 协议依据 |
| :--- | :--- | :--- | :--- | :--- |
| **`GenericS3`** | `"us-east-1"`（留空默认）或 `"auto"`（如 R2） | **空字节 `Bytes::new()`** | 无额外头（与 `curl` / `s3.stored.cloud` / R2 100% 一致） | AWS S3 规范禁止对 `us-east-1` 发送 `LocationConstraint`；Stored 与 R2 标准建桶均为空 Body |
| **`GenericS3`** | 其他显式地域（如 `eu-west-1`、`ap-northeast-1`） | `<CreateBucketConfiguration xmlns="http://s3.amazonaws.com/doc/2006-03-01/"><LocationConstraint>{escaped_region}</LocationConstraint></CreateBucketConfiguration>` | `content-type: application/xml` | AWS S3 非 `us-east-1` 区域及标准 S3 兼容服务必传地域约束 |
| **`TencentCos`** | 如 `ap-guangzhou`、`ap-shanghai` | **空字节 `Bytes::new()`** | 无额外头 | 腾讯云 COS 虚拟主机端点 `cos.<region>.myqcloud.com` 已编码地域，普通单 AZ 私有桶标准 `PUT /` 为空 Body |
| **`AliyunOss`** | 如 `cn-hangzhou`、`cn-beijing` | **空字节 `Bytes::new()`** | 无额外头 | 阿里云 OSS 虚拟主机端点 `oss-<region>.aliyuncs.com` 已编码地域，空 Body 默认创建该地域标准私有桶 |
| **`QiniuKodo`** | 如 `cn-east-1`、`ap-northeast-1` | 同上标准 `<CreateBucketConfiguration><LocationConstraint>{escaped_region}</LocationConstraint></CreateBucketConfiguration>` | `content-type: application/xml` | 七牛云 S3 兼容 `PUT Bucket` 及主流客户端（如 `rclone`）显式声明地域约束 |

- **默认私有安全保证**：全程不附加任何开放 `x-amz-acl` 头，所有主流 S3 实现新建存储桶默认均为 **Private（仅桶拥有者可读写）**。
- **精确错误映射（单一解析入口 `HttpResponse::require`）**：
  1. `(404, "NoSuchBucket") | (_, "NoSuchBucket")` $\rightarrow$ **`SyncError::BucketNotFound(message)`**（展示为 `"未找到远端存储桶：{msg}"`，彻底告别 `"未找到远端同步对象"`）；
  2. `(409, "BucketAlreadyOwnedByYou")` $\rightarrow$ 内部 `HttpFailure::BucketAlreadyOwnedByYou`，仅在 `create_bucket` 中视为幂等成功并继续执行只读复查；
  3. `(409, "BucketAlreadyExists")` $\rightarrow$ `SyncError::Storage("该存储桶名称已被其他账号占用（对象存储桶名全局唯一），请更换更具唯一性的名称（如 mica-term-您的标识）：{message}")`；
  4. `create_bucket` 收到 `SyncError::AuthFailed`（`403 AccessDenied`）时，保留原始错误并附明确排障指引（检查当前密钥是否具备 `CreateBucket` 建桶权限，或该桶名是否已被其他账号占用）。
  5. `create_bucket` 请求若遇网络超时或响应丢失：先执行一次只读 `ensure_ready()` 对账——若桶其实已在服务端创建成功则平滑继续，否则原样返回网络错误。

---

## 二、多同步源管理架构（方案 B：单一权威活动源 + 多后端配置档案记忆）

### 2.1 存储模型：保持单一运行期引擎，新增按预设隔离的本地档案与凭据槽

不改动云端加密载荷结构（同步配置与后端密钥**永不上传云端**），仅在本机持久化层实现各预设档案的独立记忆与无损切换：

```mermaid
flowchart LR
    subgraph Redb["本机 workspace.redb"]
        Active["KEY_SYNC_CONFIG ('sync_config_v1')\n当前唯一生效的 SyncConfig\n(后台轮询/防抖/快捷操作唯一读取源)"]
        Profiles["KEY_SYNC_PROFILES ('sync_profiles_v1')\nSyncSavedProfiles (按 SyncProviderKind 索引)\n记忆每个曾保存预设的端点/桶/地域/目录/账号/vault_id/范围"]
        Meta["KEY_SYNC_META ('sync_meta_v1')\n当前活动金库的合并基线元数据"]
    end

    subgraph Creds["本机加密凭据库 CredentialStore"]
        SecJ["sync/backend_credentials/jianguoyun_webdav\n(坚果云应用密码)"]
        SecS3["sync/backend_credentials/generic_s3\n(通用 S3 SecretAccessKey)"]
        SecGit["sync/backend_credentials/github\n(GitHub PAT 或同步专用 SSH 私钥)"]
        VaultK1["sync/vault_key/{vault_id_A}\n(坚果云金库主密钥)"]
        VaultK2["sync/vault_key/{vault_id_B}\n(通用 S3 金库主密钥)"]
    end

    Active <-->|"切换源时在同一 redb 写事务中原子更新"| Profiles
    Active --> SecS3
    Active --> VaultK2
    Profiles -.->|"切回坚果云预设时自动回显配置与凭据"| SecJ
    Profiles -.-> VaultK1
```

### 2.2 四项核心一致性机制

1. **按预设分槽保存凭据 + 100% 向后兼容旧版无缝读取**：
   - 新增稳定键函数 `sync_backend_secret_key_for(provider: SyncProviderKind) -> &'static str`（例如 `"sync/backend_credentials/jianguoyun_webdav"`、`"sync/backend_credentials/generic_s3"` 等 10 个固定静态键）；
   - 读取某 `provider` 的后端凭据时：优先读取 `sync_backend_secret_key_for(provider)`；若为空且 `provider == active_config.provider`，自动回退读取旧版全局键 `"sync/backend_credentials"`（老用户升级后零配置无感继承，首次保存时自动写入分槽键，且切往 S3 时绝不会覆盖坚果云的密码！）。
2. **凭据写入与 `redb` 本地提交对齐，消除半残错位**：
   - `setup_or_pair_vault` 不再在远端发布刚结束时提前改写本机凭据库，而是由工作区提交路径先将后端凭据写入目标预设专属槽 `sync_backend_secret_key_for(bound.provider)`（绝不触碰当前正在运行的其他预设凭据槽），紧接着在同一笔 `redb` 批量写事务（[local_store.rs](file:///home/wwwroot/mica-term-gpui/src/sync/local_store.rs#L512-L529)）中原子写入更新后的 `KEY_SYNC_CONFIG`、`KEY_SYNC_PROFILES`、`KEY_SYNC_META` 与合并后的资产数据。
   - 即便本机 `redb` 提交步异常中断，原活动源（如坚果云）的配置、凭据槽与合并元数据依然 100% 完好一致！
3. **预设切换零残留、零串泄回填**：
   - 用户在设置弹窗点击任意预设按钮 `kind` 时：
     - 若 `kind` 是当前活动源或 `sync_profiles` 中曾保存过的预设：完整回填该档案记忆的 `endpoint / region / bucket / remote_prefix / path_style / username_or_access_key / git_branch / git_web_base / scopes`，并从 `sync_backend_secret_key_for(kind)` 回填匹配的凭据；
     - 若 `kind` 从未保存过：将 `endpoint`、`path_style`、`remote_prefix`（WebDAV/S3 默认 `"MicaTerm"`，Git 默认 `""`）、`region`、`bucket`、`user`、`secret`、`branch`、`web_base` **全部重置为该预设的干净初始默认值**，彻底修复旧草稿 `region/bucket` 跨预设残留的 Bug；
     - 同时若用户在某已保存预设上手工把 `endpoint` 或 `user` 改向了陌生第三方地址，即使之前点过密码框，在跨目标切换或域名不匹配时也不会把旧档案凭据静默带往陌生域名；切换预设时同步清空未提交的主密码输入框草稿。
4. **修复同金库换端点/密钥时的基线读取 & 明确已绑定档案重连保护**：
   - 将 `SyncRound::base(&self, keys: &SyncSubkeys, expected_vault_id: &str)` 改为直接接收已验签的远端金库 `id`，修复草稿 `config.vault_id == None` 时误报 `MissingMasterKey` 的缺陷；
   - 当用户切回一个**曾经成功绑定过 `vault_id` 的历史保存档案**时，自动携带该档案记忆的 `vault_id` 并将 `require_existing_manifest` 置为 `true`（若该档案曾解锁过主密钥，连主密码都无需重输即可一键切回同步！若远端桶或清单被意外删除，则安全报错拦截，并提供「重置此预设已存配置」按钮供用户显式重新初始化）。

### 2.3 UI 信息透明化设计（一眼看清“谁在生效、切过去会发生什么”）

在 [modals.rs](file:///home/wwwroot/mica-term-gpui/src/ui/modals.rs) 的云同步设置页做最小、最直观的视觉增强：
1. **卡片 1（同步状态与快捷操作）显式标出当前权威源**：
   - 状态行改为：`当前生效：坚果云 WebDAV · 已同步 · r12 · 12-01 21:30`（未开启时显示 `此设备尚未开启云同步`）；
   - 当用户正在下方编辑另一个预设（`draft_provider != ws.sync_config.provider`）时，预设按钮上带一个小圆点标记已保存档案，且保存按钮文案动态变为 **`「切换至 通用 S3 并立即同步」`**，并在按钮上方显示清晰提示：
     > *“当前生效同步源为「坚果云 WebDAV」。保存后将切换以「通用 S3」为唯一同步源（原坚果云配置与密码仍保留在本机，可随时切回）。”*
2. **候选切换报错归属隔离**：
   - 当 `ws.sync_config.enabled == true`（例如坚果云正健康运行）而用户尝试切换保存至另一目标（`!same_target`）失败时，错误横幅仅就地展示在卡片 3 保存按钮下方，**不把顶部卡片 1 的坚果云健康状态覆盖成全局故障**！

---

## 三、（可选高阶扩展）方案 C：一主多备单向加密灾备镜像协议设计

如果您在审阅后认为除了方案 B 的“多档案记忆一键切换”外，还希望实现 **“平时以主存储同步，同时后台自动往第二个存储再存一份加密灾备副本”**，以下是经 AGY × Codex 核验**零脑裂风险**的可行架构设计（可作为独立可选阶段实施）：

1. **核心不变量：单一合并权威 + 原字节级密文单向复制**
   - **主同步源（Primary）** 唯一负责三路合并、`vault_id`、KDF 参数、`revision` 递增与历史快照时间线；
   - **灾备镜像源（Mirror，可勾选 1 个已配置预设）** 在日常运行中**绝不反向读取合并**，仅在主同步源确认最新头部后，将主源已验签的 **`manifest.json` 原始字节** 与其 `head_snapshot_key` 对应的 **`raw_head_bytes` 原始密文字节** 按完全相同的相对路径单向写入镜像源（先写快照文件，再写 `manifest.json`）。
   - **关键密码学细节**：绝不能拿本机 `base_snapshot.mica.enc` 去复制（因为本机落盘时重新生成了随机 24B `XNonce`，其密文 `SHA-256` 与远端签名 `manifest.head_sha256_hex` 不同）；必须直接保留并复制远端确认的 `(raw_manifest_bytes, raw_head_bytes)`，从而保证镜像桶本身就是一个 **100% 自洽、签名与哈希完全匹配的合法加密金库**！
2. **灾难接管（Failover）**：
   - 一旦主云服务商故障或跑路，用户只需在设置中点击「将此镜像提升为主同步源」：因为镜像桶内的 `vault_id`、KDF 盐与加密主密码跟原主源 **100% 相同**，所有设备切过去后连主密码都不用改即可无缝接续同步！
3. **工程代价评估（供您拍板是否纳入本期）**：
   - 需要额外维护每个镜像源的最近已复制 `commit_id` 状态、主源无变更但上次镜像断网失败时的异步补传、主密码轮换后的新头同步复制、镜像桶旧快照修剪以及 UI 独立展示「主源已同步 / 镜像源异常警告」。
   - **建议**：若您的核心诉求是“方便在坚果云 / S3 / Git 之间自由切换测试与迁移”，**方案 B 已 100% 满足且极致轻巧**；若您确实需要常驻双云实时异地备份，只需回复确认开启方案 C，我们即可按此零脑裂协议一并实施。
