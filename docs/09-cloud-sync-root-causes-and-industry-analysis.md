# Mica Term GPUI（V3 云同步）：本地存储割裂、全量备份陷阱、多端合并业界实践与四云兼容根因诊断（原因篇）

> [!IMPORTANT]
> **文档定位**：本文档由 **Antigravity (AGY) × Codex (`gpt-6.2-astra`)** 基于当前代码基线（`refactor/gpui` @ `bcc8e45`）与锁定依赖（`Cargo.lock`）只读联合排查产出。当前阶段**未修改任何业务代码**。
> 配套文档：
> - 方案篇：[10-termius-e2ee-sync-architecture-design.md](file:///home/wwwroot/mica-term-gpui/docs/10-termius-e2ee-sync-architecture-design.md)
> - 计划篇：[11-cloud-sync-roadmap-plan.md](file:///home/wwwroot/mica-term-gpui/docs/11-cloud-sync-roadmap-plan.md)
> - 实施篇：[12-cloud-sync-step-by-step-execution-spec.md](file:///home/wwwroot/mica-term-gpui/docs/12-cloud-sync-step-by-step-execution-spec.md)

---

## 一、为什么现有架构不能直接把本地数据文件同步到 WebDAV / 对象存储？

经逐行追踪 `src/storage/`、`src/domain/`、`src/ssh/` 与 `src/ui/`，当前 Mica Term 的持久化层是纯单机模型，存在 **7 处直接阻碍跨设备同步的代码级根因**：

| 编号 | 核心病灶 | 精确源码位置 | 代码级根因机制剖析 |
| :---: | :--- | :--- | :--- |
| **R1** | **资产元数据与敏感凭据物理分家，密钥仅本机可解** | [store.rs](file:///home/wwwroot/mica-term-gpui/src/storage/store.rs#L19-L23)<br>[credentials.rs](file:///home/wwwroot/mica-term-gpui/src/domain/credentials.rs#L181-L206)<br>[credentials.rs](file:///home/wwwroot/mica-term-gpui/src/domain/credentials.rs#L307-L374) | 主机树 `HostTree`、密钥库元数据 `Vec<KeychainEntry>`、命令片段 `Vec<SnippetItem>` 与偏好设置 `AppSettings` 存在 `workspace.redb`（二进制 B-Tree 页文件，运行期持有写锁，不可跨机合并）；而 SSH 登录密码、内联私钥 PEM、密码短语与代理密码则单独存在 `FallbackCredentialStore`（OS Keyring + 本机首次随机生成的 32B `.vault_master_key` 加密的 `secrets/*.bin`）。若只同步 `workspace.redb`，新设备只有空壳主机没有密码；若把 `.vault_master_key` 一并传到第三方云盘，则形同裸奔（任何拿到 WebDAV 应用密码或对象存储 AK/SK 的人都能解密全部生产服务器 root 私钥）。 |
| **R2** | **`FallbackCredentialStore` 存在 OS Keyring 旧值回读与静默删错隐患** | [credentials.rs](file:///home/wwwroot/mica-term-gpui/src/domain/credentials.rs#L181-L205)<br>[credentials.rs](file:///home/wwwroot/mica-term-gpui/src/domain/credentials.rs#L332-L366) | `put_raw()` 总是先写 `fallback`（加密文件），再尽力写 `primary`（OS Keyring）；但 `get_raw()` 却**优先读 `primary`**。例如旧主机原本存了短密码（写入 Windows 凭据管理器成功），同步后改为内联 RSA-4096 私钥（超过 Windows 2560 字节上限导致 `primary.put_raw` 失败），若紧随其后的 `primary.delete` 偶发失败，下次重启 `get_raw` 会从 OS Keyring 读回**旧短密码**！同时 `.vault_master_key` 的检查与创建未纳入同一互斥临界区，并发首次写入存在竞态风险。 |
| **R3** | **全新设备启动自带随机 UUID 初始片段，导致“空设备误判”与“片段翻倍”** | [store.rs](file:///home/wwwroot/mica-term-gpui/src/storage/store.rs#L125-L128)<br>[store.rs](file:///home/wwwroot/mica-term-gpui/src/storage/store.rs#L219-L235)<br>[models.rs](file:///home/wwwroot/mica-term-gpui/src/domain/models.rs#L670-L685) | 新设备首次启动时 `KEY_SNIPPETS` 为 `None`，`load_snapshot()` 会调用 `default_starter_snippets()` 自动生成 3 条默认诊断片段，且每条都通过 `Uuid::new_v4()` 生成**全新随机 ID**。后果有二：① 若靠 `snippets.is_empty()` 判断是否为新设备，新设备永远被误判为“已有本地数据”；② 若按 UUID 求并集合并，2 台设备会出现 6 条重复默认片段，3 台设备变成 9 条；同时还必须区分 `None`（从未初始化）与 `Some([])`（用户主动删光了全部片段）。 |
| **R4** | **完全缺失实体级修改版本、删除墓碑（Tombstone）与变更序号** | [models.rs](file:///home/wwwroot/mica-term-gpui/src/domain/models.rs#L294-L299)<br>[models.rs](file:///home/wwwroot/mica-term-gpui/src/domain/models.rs#L621-L668)<br>[workspace.rs](file:///home/wwwroot/mica-term-gpui/src/ui/workspace.rs#L3224-L3236) | `HostNode`、`KeychainEntry`、`SnippetItem` 均只有当前快照字段，没有修订信息，删除操作（如 `delete_host_node`、`delete_snippet`）直接从 `Vec` 移除抹平痕迹。若无墓碑机制，设备 A 删除了废弃主机 X，设备 B 同步时看到自己本地还有 X，又会把 X 当成“新增主机”死灰复燃推回云端。 |
| **R5** | **UI 瞬态操作混入持久化，直接触发同步会造成请求风暴与跨机干扰** | [models.rs](file:///home/wwwroot/mica-term-gpui/src/domain/models.rs#L33-L71)<br>[models.rs](file:///home/wwwroot/mica-term-gpui/src/domain/models.rs#L283-L285)<br>[workspace.rs](file:///home/wwwroot/mica-term-gpui/src/ui/workspace.rs#L2994-L2998) | 用户每次点开或收起一个主机分组文件夹（`toggle_folder`）都会改写 `HostFolder.expanded` 并调用 `save_hosts`；每次连接主机都会改写 `recent_host_ids`；`AppSettings` 中还混有 `debug_logging`、`show_sftp_panel`、迁移标志位及跨系统差异项（Windows 默认 `16pt` / `Ctrl+Shift`，macOS 默认 `14pt` / `Cmd`）。若整表无差别触发自动同步，点一下折叠箭头就会发一次云端请求，还会把另一台电脑正在浏览的目录突然折叠。 |
| **R6** | **`PrivateKeyPath` 本机绝对路径与自定义主题大小写跨系统断链** | [models.rs](file:///home/wwwroot/mica-term-gpui/src/domain/models.rs#L176-L178)<br>[modals.rs](file:///home/wwwroot/mica-term-gpui/src/ui/modals.rs#L1869-L1878)<br>[theme_catalog.rs](file:///home/wwwroot/mica-term-gpui/src/ui/theme_catalog.rs#L112-L125)<br>[theme_catalog.rs](file:///home/wwwroot/mica-term-gpui/src/ui/theme_catalog.rs#L454-L466) | ① 若主机使用 `PrivateKeyPath { path: "C:\\Users\\A\\key.pem" }`，同步到另一台电脑或 macOS 后本地并无该路径文件；② 自定义主题文件保存在 `themes/` 目录，若只同步 `AppSettings.dark_theme = "custom-file:..."` 而不同步对应主题文件（或先 `reconcile_settings` 后加载主题文件），另一台设备会因找不到主题而强制回退成默认 `rex-obsidian`。 |
| **R7** | **多处静默吞错、网络上传飞行期并发编辑竞态与会话重连旧快照** | [workspace.rs](file:///home/wwwroot/mica-term-gpui/src/ui/workspace.rs#L3113-L3150)<br>[session.rs](file:///home/wwwroot/mica-term-gpui/src/terminal/session.rs#L203-L206)<br>[session.rs](file:///home/wwwroot/mica-term-gpui/src/terminal/session.rs#L297-L312) | ① `workspace.rs` 中大量 `let _ = self.store.save_*` 忽略落盘错误；② 后台上传耗时 1~2 秒期间若用户在 UI 新建或改了主机密码，同步回调若直接用上传前快照覆盖内存会吞掉刚刚的修改；③ 已打开的 SSH 标签页在 `TerminalSessionEntity` 内缓存了连接那一刻的 `ResolvedSshConfig`，云同步更新了该主机密码后，点击「重新连接会话」若不重新从资产树解析，仍会拿旧密码重连失败。 |

---

## 二、深度剖析您的核心疑问：为什么“只做时间节点全量备份、不处理冲突”不够用？

您在需求中敏锐指出了最关键的矛盾：
> *“要不就是简单一点？每同步一次做一个时间节点的文件备份？这样就不用处理冲突。新设备设置好是同步最新的一份，不是上传一个空白的；但是如果两台设备都不是新设备，比如设备 A 有主机 A，设备 B 有主机 B，这种怎么办？按道理都应该有主机 AB，业界内怎么做的？”*

您的直觉 **100% 命中了全量文件覆盖同步的死穴**。如果只做“单文件全量覆盖 + 时间节点历史备份”，会在以下 **4 个高频真实场景**中造成数据丢失或极差体验：

1. **双老设备首次配对必丢一边（设备 A 有主机 A，设备 B 有主机 B）**：
   - 设备 A 先开启同步，云端最新文件是 `{主机 A}`。
   - 设备 B 原本就攒了 `{主机 B}`，现在接入同一个云端目录：
     - 如果选「拉取最新云端覆盖本地」$\rightarrow$ 设备 B 原有的 **`{主机 B}` 直接被清空**；
     - 如果选「本地上传覆盖云端」$\rightarrow$ 云端原有的 **`{主机 A}` 被覆盖**（哪怕备份目录里躺着一份旧快照，用户也无法在软件里同时拥有 `{主机 A, 主机 B}`，只能人工翻备份重填）。
2. **多设备日常交替使用时的“时间差吞数据”**：
   - 公司电脑新增了 `生产机-03` 并自动同步上云；回家打开笔记本（尚未拉取完或离线状态下）顺手改了一条常用 `Docker 片段` 并点击保存同步——全量覆盖会把公司下午刚加的 `生产机-03` 整包抹掉。
3. **坚果云 / 阿里云 OSS 并发同秒上传时的“静默丢包”**：
   - 两台开启自动同步的电脑基于同一版本 `r41` 各自做了修改，先后写出 `r42`，后写者直接覆盖先写者的指针，先写者界面还提示“同步成功”。
4. **离线冲突输家密码甚至进不了任何云端备份**：
   - 若设备 A 离线把某主机密码改成了 `Pass_A`，设备 B 改成了 `Pass_B` 并先上了云；等设备 A 联网拉取云端时，若直接用云端覆盖本机，`Pass_A` 从未上传过任何云端时间点快照，一旦覆盖就彻底人间蒸发。

---

## 三、业界主流是怎么做的？Mica Term 应该选哪条路？

我们横向对比了目前终端工具、密码管理器与笔记软件的 **4 种主流同步架构**：

| 方案流派 | 代表产品 | 核心原理 | 在「WebDAV（坚果云）+ 国内对象存储」无服务端场景下的优劣评估 |
| :--- | :--- | :--- | :--- |
| **流派 1：中心化 API 增量同步** | **Termius**<br>**Bitwarden**<br>**1Password** | 官方自建数据库服务器，每台主机/密钥是独立加密行，由服务端分配全局递增版本号并校验冲突。 | 体验极佳（天然合并 `{A, B}`），但**强依赖官方自建后端服务器**，无法直接跑在用户自己的坚果云 WebDAV 或阿里云 OSS / 腾讯云 COS 桶上。 |
| **流派 2：单实体单小文件同步** | **Joplin**<br>**Obsidian 插件** | 每台主机、每把密钥、每条片段拆成几百个独立 `.enc` 小文件放在网盘目录，靠 `PROPFIND` / `LIST` 逐个比对。 | **在坚果云 WebDAV 上体验灾难**！坚果云明确限制免费版每 30 分钟仅允许 **600 次请求**（付费版 1500 次）。200 台主机 + 凭据拆成小文件，一次全量扫描与同步就消耗数百次请求，极易触发 `429/503` 限流且耗时十余秒。 |
| **流派 3：单文件整包覆盖 + 时间戳备份** | **早期 Electerm**<br>**简易 Gist 插件** | 整个配置打包成 1 个 JSON 上传，每次覆盖前重命名旧文件留作备份。 | 请求极少（仅 1~2 次 HTTP），但**无法合并 `{主机 A}` + `{主机 B}`**，多设备切换必丢修改。 |
| **流派 4（业界无服务端最优解）：<br>单包不可变快照 + 内存级实体三路合并** | **KeePassXC (KDBX 合并)**<br>**Firefox Sync**<br>**CloudKit Record Merge** | **传输层是 1 个压缩加密单包**（500 台主机+密钥仅 ~80KB，1 次请求秒传）；**合并层在客户端内存打开加密包，按每个实体的 `ID + Base 快照 + 墓碑` 做 Git 式三路合并**，同时每次同步文件本身就是带时间节点的不可变快照！ | **完美兼顾您想要的两大优点**：<br>① **远端极简**：云盘里就是干干净净的时间节点加密快照文件，天然自带版本历史回滚，绝不触发坚果云限流；<br>② **智能无损合并**：新设备自动只拉取、绝不传空库；设备 A（主机 A）+ 设备 B（主机 B）自动并集合并出 **`{主机 A, 主机 B}`**；日常单边增删改 100% 自动融合且不受电脑系统时间快慢影响！ |

> [!TIP]
> **结论（鱼和熊掌兼得）**：我们不需要复杂的分布式 CRDT 算法，也不需要放弃您提出的“每次同步生成时间节点备份”的好点子——
> 只要采用 **「远端每次变更仅上传 1 份不可变时间节点加密快照（`snapshots/<时间>-r<版本>-<提交ID>.mica.enc`） + 轻量头指针 `manifest.json` + 客户端内存级三路实体合并」**，就能用最精炼的代码同时实现 **Termius 级无感多端合并** 与 **时间机器级任意节点一键回滚**！

---

## 四、四大目标云存储（坚果云 / 腾讯云 COS / 阿里云 OSS / 七牛云 Kodo）真实兼容边界

经核查四家服务商官方文档与协议细节，实施时必须在架构层一次性解决以下真实差异，避免上线后踩坑：

1. **坚果云 WebDAV（`https://dav.jianguoyun.com/dav/...`）**：
   - **根目录禁写**：坚果云禁止直接在 `/dav/` 根路径上传文件，必须写入子文件夹（如 `/dav/MicaTerm/`），且自动建目录需按层级逐级执行 `MKCOL`；
   - **强制应用专用密码**：不能填坚果云登录密码，必须在坚果云网页端「安全选项 $\rightarrow$ 第三方应用管理」生成应用密码（遇到 `401` 需在 UI 直接给出该中文指引）；
   - **严苛请求频控与无锁保证**：免费版 600 次 / 30 分钟、单次目录列举上限 750 条，且无标准条件 `PUT (If-Match)` 保证——因此日常后台轮询必须只读 `manifest.json`（仅 **1 次轻量 GET**），不能每秒扫目录。
2. **腾讯云 COS / 阿里云 OSS / 七牛云 Kodo（统一走 S3 兼容协议 `AWS4-HMAC-SHA256`）**：
   - **绝不能引入重型 `aws-sdk-s3`**：`aws-sdk-s3` 不仅会拖入 200+ 依赖包，其近年默认附带的 `x-amz-checksum-crc32` / `aws-chunked` 头会导致阿里云 OSS 与七牛云 Kodo 直接报 `400 InvalidArgument / SignatureDoesNotMatch`！自研 ~150 行标准 `AWS4-HMAC-SHA256` REST 客户端（`GET` / `PUT` / `HEAD` / `DELETE` / `ListObjectsV2`）最轻量、最稳定；
   - **寻址风格（Virtual-Hosted vs Path-Style）硬约束**：阿里云 OSS 与腾讯云 COS（2024 年起新建桶）**强制要求虚拟主机风格**（`https://<bucket>.<endpoint>/<key>`），用 Path-Style 会被拒绝；而自建 MinIO 等通用 S3 常用 Path-Style；
   - **桶名与端点防呆**：腾讯云 COS 的 Bucket 必须带 `-APPID` 后缀（如 `micaterm-1250000000`），且用户常把已带桶名的完整域名直接粘进 Endpoint 输入框；七牛云 Kodo 需填写 S3 兼容域名（如 `s3.<region>.qiniucs.com`）与控制台显示的 S3 空间名——必须在单一 URL 归一化入口自动识别去重；
   - **条件写差异**：阿里云 OSS 原生接口不支持标准 `If-Match` 覆盖写，因此并发防覆盖不能单靠 HTTP `If-Match`，必须结合**唯一随机 `commit_id` 快照文件名 + 推送期 `snapshots/` 分支扫描自动三路合并**兜底。
