# Mica Term GPUI（V5 对象存储自动建桶与多同步源管理）：`NoSuchBucket` 误报根因、Path-Style 路径陷阱与多存储并存/切换深度分析（原因篇）

> [!IMPORTANT]
> **文档定位**：本文档由 **Antigravity (AGY) × Codex (`gpt-6.2-astra`)** 基于当前代码基线（`fa17e32`）与官方 S3 兼容协议规范执行纯只读联合审查产出。**当前阶段未修改任何业务代码**，待您审阅确认四篇设计文档后再按文档实施。
>
> 配套文档：
> - 方案篇：[22-s3-bucket-and-multi-sync-architecture-design.md](file:///home/wwwroot/mica-term-gpui/docs/22-s3-bucket-and-multi-sync-architecture-design.md)
> - 计划篇：[23-s3-bucket-and-multi-sync-roadmap-plan.md](file:///home/wwwroot/mica-term-gpui/docs/23-s3-bucket-and-multi-sync-roadmap-plan.md)
> - 实施篇：[24-s3-bucket-and-multi-sync-execution-spec.md](file:///home/wwwroot/mica-term-gpui/docs/24-s3-bucket-and-multi-sync-execution-spec.md)

---

## 一、核心问题 1：为什么 S3 不去后台手动建桶就报「未找到远端同步对象 … NoSuchBucket」？

您在 `s3.stored.cloud` 等通用 S3 服务上遇到的报错，并非云服务端异常，而是当前客户端同步层同时存在 **3 处代码级根因** 与 **1 组协议兼容边界缺失**：

### 1.1 根因 S1：`S3Backend::ensure_ready` 只列举不建桶（与 WebDAV 自动建目录不对称）
对比现有两类对象后端的就绪检查实现：
- **WebDAV 后端**（[webdav.rs](file:///home/wwwroot/mica-term-gpui/src/sync/webdav.rs#L71-L90)）：`ensure_ready()` 会主动逐级发送 `MKCOL` 自动创建远端目录（如 `/dav/MicaTerm/` 与 `/dav/MicaTerm/snapshots/`），用户无需登录坚果云网页后台手动建文件夹；
- **S3 后端**（[s3.rs](file:///home/wwwroot/mica-term-gpui/src/sync/s3.rs#L151-L154)）：
  ```rust
  pub async fn ensure_ready(&self) -> Result<(), SyncError> {
      self.list("snapshots/", true).await?; // 仅发 GET ListObjectsV2，完全没有 CreateBucket 实现！
      Ok(())
  }
  ```
  无论是点击「测试连接」（`probe_remote_target_with_context`，[engine.rs](file:///home/wwwroot/mica-term-gpui/src/sync/engine.rs#L187)）还是点击「保存并开启云同步」（`setup_or_pair_vault`，[engine.rs](file:///home/wwwroot/mica-term-gpui/src/sync/engine.rs#L302)），第一步都会进入 `S3Backend::ensure_ready()` 发送 `ListObjectsV2`。当存储桶尚未创建时，服务端立即返回 `HTTP 404 NoSuchBucket`，整个流程在读取 `manifest.json` 之前直接中止——客户端既没有像 `curl -X PUT`、`s3cmd mb`、`CreateBucketCommand` 那样执行桶级 `PUT` 创建存储桶，也没有给用户自动初始化的机会。

### 1.2 根因 S2：错误分类器将「桶容器不存在」误归类为「同步对象文件不存在」
在 [http_client.rs](file:///home/wwwroot/mica-term-gpui/src/sync/http_client.rs#L499-L503) 与 [model.rs](file:///home/wwwroot/mica-term-gpui/src/sync/model.rs#L239) 中：
```rust
// src/sync/http_client.rs:499-502
(404, "" | "NoSuchKey" | "NotFound") => {
    return Err(HttpFailure::MissingObject(message));
}
(404, _) | (_, "NoSuchBucket") => SyncError::NotFound(message),

// src/sync/model.rs:239
Self::NotFound(msg) => write!(f, "未找到远端同步对象：{msg}"),
```
这造成了双重问题：
1. **文案严重误导**：明明是顶层容器 Bucket 尚未创建，UI 却拼接出 `未找到远端同步对象：服务器返回 HTTP 404 Not Found NoSuchBucket The specified bucket does not exist`，让人误以为桶里少了某个同步文件；
2. **上层引擎无法精确分流**：因为 `NoSuchBucket` 与“缺少 `manifest.json` / 缺少历史快照文件”共用同一个 `SyncError::NotFound(String)`，上层 `engine.rs` 若直接拦截 `SyncError::NotFound` 去建桶，会把网关路径配错的普通 `404` 或缺清单异常一并误判为缺桶。必须拆分出明确的 `SyncError::BucketNotFound`。

### 1.3 根因 S3：Path-Style 模式下桶级 URI 多拼了一个尾斜杠 `/`
检查 [http_client.rs](file:///home/wwwroot/mica-term-gpui/src/sync/http_client.rs#L297-L348) 的 URI 构造逻辑：
```rust
if path_style {
    base.push('/');
    base.push_str(&encode_component(bucket)); // self.base 已是 "https://s3.stored.cloud/my-first-bucket"
}
...
fn uri(&self, key: &str, query: &[(&str, &str)]) -> Result<Uri, SyncError> {
    let segments: Vec<_> = key.split('/').collect();
    let mut value = format!("{}/{}", self.base, encode_uri_path_segments(&segments)); // key="" 时拼出末尾 "/"！
    ...
}
pub fn bucket_uri(&self, query: &[(&str, &str)]) -> Result<Uri, SyncError> {
    self.uri("", query)
}
```
当 `path_style = true`（`通用 S3` 的默认配置）且 `key = ""` 时，当前 `bucket_uri` 生成的请求路径是 **`/my-first-bucket/`（末尾多带一个 `/`）**！
对照您提供的 `s3.stored.cloud` 官方示例以及 AWS S3 / `s3cmd` / `@aws-sdk/client-s3` 规范：
- **Path-Style 建桶与列桶**：标准请求行应为 `PUT /my-first-bucket` 与 `GET /my-first-bucket?list-type=2&...`（**无尾斜杠**）；在部分严格按路由段匹配的 S3 网关上，`PUT /my-first-bucket/` 会被识别为向桶内写入空键对象（`key = ""`）而报 `400 InvalidArgument / MethodNotAllowed`；
- **Virtual-Hosted 建桶与列桶**：桶名已在 `Host: my-first-bucket.s3.amazonaws.com` 中，`self.base` 无路径段，HTTP 请求路径则为根路径 `/`（`PUT /` 与 `GET /?list-type=2&...`）；
- 由于 AWS SigV4 将 `CanonicalURI` 纳入签名摘要，`/my-first-bucket` 与 `/my-first-bucket/` 的签名完全不同，必须在单一归一化入口一次性修正。

### 1.4 不可盲目无条件 `PUT` 建桶的 4 个真实云端陷阱
如果为了省事，在每次 `ensure_ready()` 里无脑先发一次 `PUT /{bucket}`，会立刻踩中以下生产级事故：
1. **地域配置 `LocationConstraint` 差异**：AWS S3 北弗吉尼亚（`us-east-1`）及 `s3.stored.cloud`、Cloudflare R2（`auto`）建桶**要求空 Body**（传了 `us-east-1` XML 反而报 `InvalidLocationConstraint`）；而 AWS 其他地域（如 `ap-northeast-1`、`eu-west-1`）及七牛云 S3 建桶**要求携带 `<CreateBucketConfiguration><LocationConstraint>{region}</LocationConstraint></CreateBucketConfiguration>`**；腾讯云 COS 与阿里云 OSS 虚拟主机地域端点建普通单 AZ 桶则使用空 Body。
2. **已存在桶重复 `CreateBucket` 的副作用与权限报错**：
   - 在 AWS `us-east-1` 上，对已拥有的桶重复发 `PUT` 会返回 `200 OK` 并**重置该桶的 ACL 策略**；在其他地域则返回 `409 BucketAlreadyOwnedByYou`；
   - 对于遵循最小权限原则的企业用户（仅给同步密钥授予单桶内的 `ListBucket / GetObject / PutObject / DeleteObject`，**未授予账号级 `CreateBucket` 权限**），若桶早已建好却每次先调 `CreateBucket`，原本正常可用的配置会直接因 `403 AccessDenied` 瘫痪！
3. **「测试连接」手滑拼错桶名导致垃圾空桶泛滥**：若新设备想接入已有金库 `mica-sync`，用户在输入时手滑打成了 `mica-snyc` 并点「测试连接」，倘若测试连接直接建桶，不仅会在云账号下永久建出拼错的空桶，还会误导用户以为连上了目标桶。
4. **运行期远端桶被误删时严禁静默建空桶**：已绑定金库 `V1` 的设备在日常后台轮询、改密或历史恢复时若遇到 `NoSuchBucket`，说明远端存储桶丢失或配置异常，必须立刻报警，绝不能静默新建一个空桶掩盖故障。

---

## 二、核心问题 2：先配了坚果云、现在选通用 S3，会以哪个为准？当前切换有哪些隐患？

### 2.1 当前代码的真实行为（以谁为准？）
**在当前架构中，每台设备在任意时刻有且仅有 1 个生效的同步源——严格以最后一次点击「保存并开启云同步 / 保存配置并立即同步」成功的那个存储后端为准：**

| 您的操作阶段 | 当前生效同步源（后台自动同步 / 立即同步 / 改密 / 历史恢复） | 界面与本地存储发生的真实变化 |
| :--- | :--- | :--- |
| **1. 之前已配好坚果云并开启同步** | **坚果云 WebDAV** | `workspace.redb` 的 `sync_config_v1` 存着坚果云配置；本机凭据库唯一的 `sync/backend_credentials` 存着坚果云应用密码。 |
| **2. 打开设置，仅点击「通用 S3」按钮或点击「测试连接」** | **仍然是坚果云 WebDAV！** | 仅修改了弹窗内存草稿 `draft_provider`；不点保存直接关窗，一切仍按原坚果云运行。 |
| **3. 填好通用 S3 并点击「保存配置并立即同步」成功** | **立即切换为「通用 S3」唯一生效！** | ① 若通用 S3 是空桶：自动生成新 `vault_id`，将本机当前全部存活资产（主机、密钥、片段、主题）完整加密上传至通用 S3 作为 `r1`，此后只与通用 S3 同步；<br>② 若通用 S3 已有金库：在隔离旧坚果云删除墓碑的前提下（`clean_local`），将本机资产与通用 S3 金库执行无损并集合并；<br>③ 原坚果云云端文件保留不动（不会删云端数据），但**本机不再与坚果云通信**（注意：如果您还有第二台电脑，第二台电脑也需要切换到通用 S3 才能继续互通）。 |

### 2.2 当前单槽覆盖模型存在的 4 个真实痛点与隐患
经 AGY × Codex 逐行核查 [modals.rs](file:///home/wwwroot/mica-term-gpui/src/ui/modals.rs#L4592-L5550)、[workspace.rs](file:///home/wwwroot/mica-term-gpui/src/ui/workspace.rs#L1637-L1960) 与 [engine.rs](file:///home/wwwroot/mica-term-gpui/src/sync/engine.rs#L208-L409)，现行切换体验之所以让人困惑且难用，源于以下 4 处缺陷：
1. **切换保存后彻底抹除旧后端的本机配置与凭据（切回重填地狱）**：
   `sync_config_v1` 与凭据槽 `sync/backend_credentials`（[credentials.rs](file:///home/wwwroot/mica-term-gpui/src/domain/credentials.rs#L35)）全局都只有 **1 份**。一旦您从坚果云切到通用 S3 保存成功，原本配好的坚果云地址、子目录、邮箱账号和第三方应用密码就**被彻底覆盖清空**了——哪怕 5 分钟后想切回坚果云对比一下，也得重新去坚果云后台翻找应用密码全部重填。
2. **UI 未明确区分「当前生效源」与「待切换草稿源」，且候选报错污染全局状态**：
   顶部卡片 1 只显示 `已同步 · r12 · 金库 8f3a91c2`，**没写当前到底是坚果云还是 S3 在生效**；当用户在下方点选「通用 S3」尝试保存失败（例如 SK 填错）时，`report_sync_error`（[workspace.rs](file:///home/wwwroot/mica-term-gpui/src/ui/workspace.rs#L1652-L1667)）会把整个工作区的 `sync_status` 置为红色 `Error`，让用户误以为原本正常工作的坚果云也坏了。同时 `select_provider`（[modals.rs](file:///home/wwwroot/mica-term-gpui/src/ui/modals.rs#L4956)）切换预设时未重置非当前预设的 `region`、`bucket`、`prefix`，容易把上一个预设填了一半的残留参数带过去。
3. **凭据写入时机早于本机 `redb` 事务提交**：
   `setup_or_pair_vault`（[engine.rs](file:///home/wwwroot/mica-term-gpui/src/sync/engine.rs#L402-L406)）在后台线程一完成远端发布就覆盖了唯一的 `sync/backend_credentials`，而此时 UI 线程的 `apply_merged_payload_to_local`（`redb` 批量写入）尚未执行。一旦本机提交步偶发失败，就会留下“配置还是坚果云、密码已经被换成了 S3 SecretKey”的错位状态。
4. **同金库换端点/换密钥配对时的 `round.base` 取 ID 缺陷**：
   草稿 `draft_config` 初始 `vault_id` 为 `None`。当用户仅更换访问域名或轮换 AK/SK 连接同一个远端金库（且远端版本已推进）时，`setup_or_pair_vault`（[engine.rs](file:///home/wwwroot/mica-term-gpui/src/sync/engine.rs#L344)）调用 `round.base(...)`，内部却去读草稿的 `self.config.vault_id`（`None`），导致明明输入了正确主密码却误抛 `MissingMasterKey`。

---

## 三、深度架构权衡：「多个存储同时同步」好不好？会不会变复杂？能不能实现？

您提到的直觉非常有代表性——**SSH 服务器资产是核心生产力命脉，用户自然会想：“能不能同时同步到坚果云 + 通用 S3，万一一家挂了还有另一家兜底？”**

我们从分布式一致性与工程复杂度出发，把 **3 种多存储方案** 摊开做最坦诚的对比：

| 维度 | ❌ 方案 A：多存储对等双向同步<br>（Multi-Primary：同时从坚果云和 S3 双向拉取合并推送） | ✅ 方案 B（推荐首期主方案）：<br>单一权威活动源 + 多后端配置档案记忆（一键无损来回切换） | 💡 方案 C（高阶可选灾备扩展）：<br>一主多备单向加密镜像（Primary 唯一读写合并 + Standby 异步单向备份） |
| :--- | :--- | :--- | :--- |
| **以谁为准？** | 无唯一权威（多头互拉互推） | **始终以当前激活的 1 个主存储为唯一权威** | **始终以 1 个主存储为唯一读写合并权威**；备用存储仅做单向加密副本接收，日常绝不反向参与合并 |
| **能否防云厂商跑路丢数据？** | 能，但极易引发跨云数据错乱 | **天然不丢数据！** 因为 Mica Term 是本地优先架构——每台电脑本机 `redb` + 本地加密库本身就持有 **100% 完整明文资产** + 20 份本地加密保护点。即便主云盘彻底关停，本机数据毫发无损，点一下已保存的备用云预设即可 2 秒全量推上新云！ | **更进一步**：连当前电脑硬盘同时损坏 + 主云盘同时跑路的极端双重灾难也能防（备用云盘上实时躺着最新加密快照，随时可一键扶正为主源）。 |
| **核心技术矛盾与复杂度** | **极高（灾难级脑裂风险）**：<br>1. `LocalSyncMeta` 与 `base_snapshot` 只有一份，A 库删除的墓碑会被离线 B 库的旧快照反复“诈尸复活”；<br>2. 修改主密码或回滚历史快照时无法跨云原子提交，一成一败会导致两套密钥/两套版本号彻底分裂；<br>3. 设备 1 连 A+B、设备 2 只连 A、设备 3 只连 B 时形成隐式桥接环路；<br>4. 每次保存触发多倍网络请求与限流。 | **极低（精炼稳健，~120 行核心改动）**：<br>1. 保持单一轮询器、单一三路合并基线、单一时间线；<br>2. 为 10 种同步预设各自独立保存配置档案（`KEY_SYNC_PROFILES`）与独立凭据槽（`sync/backend_credentials/<provider>`）；<br>3. UI 清晰标出「当前生效源」与「已保存可一键切回的预设」。 | **中等可控（无脑裂，但需独立复制调度）**：<br>1. 零合并分裂（直接把主存储确认后的**同一份签名 `manifest.json` 原始字节 + 同一份加密快照字节**原样单向推给备用存储，共用同一 `vault_id` 与主密码）；<br>2. 但需额外实现：后台异步补传队列、主源成功而镜像失败的双状态展示、改密后镜像同步更新与独立快照修剪。 |
| **业界对标实践** | 1Password / Termius / Bitwarden / Obsidian 等主流工具**均严禁多主双向混同步** | KeePassXC / Obsidian / 思源笔记标准主流模式 | Restic / Borg 多仓库异地灾备复制模式 |

### 我们的明确结论与建议
1. **坚决不搞「方案 A（多主双向对等同步）」**：它会把原本确定性收敛的三路合并变成跨云墓碑复活与改密分裂泥潭，百害而无一利。
2. **强烈推荐立即落地「S3 按需自动建桶 + 方案 B（单一权威活动源 + 多后端配置档案记忆与显式切换）」**：
   - 彻底解决不用去后台建桶的痛点（一键保存即自动 `PUT` 建桶并初始化加密金库）；
   - 彻底解决“以谁为准”与“切到 S3 后坚果云配置丢失”的痛点：任何时候只有 1 个清晰标明的权威同步源，同时所有配过的云存储档案与密钥都安全记忆在本机，随时一键无损切换！
3. **「方案 C（一主多备单向加密灾备镜像）」完全可以实现且无脑裂隐患**：我们在 [22-方案篇](file:///home/wwwroot/mica-term-gpui/docs/22-s3-bucket-and-multi-sync-architecture-design.md) 第四节已为您完整设计了零脑裂单向镜像协议。建议先按 Stage 1～4 交付自动建桶与方案 B；如果您看完文档后明确希望一步到位加上“后台自动单向多云灾备双写”，我们可以直接将其作为独立 Stage 5 纳入实施！
