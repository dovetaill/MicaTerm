# Mica Term GPUI（V3 云同步）：对标 Termius 的端到端加密、三路实体合并与时间节点快照架构设计（方案篇）

> [!NOTE]
> **核心设计理念**：**「单包不可变加密快照传输 $\times$ 客户端内存级 Git 式三路合并 $\times$ 时间节点双端安全回滚」**——用最克制的单包架构跑通坚果云 WebDAV 与腾讯云 COS / 阿里云 OSS / 七牛云 Kodo，既彻底解决“新设备不传空库、老设备 A+B 自动合出 AB”的核心诉求，又完整保留“每次同步自动生成时间节点备份”的零心智负担回滚能力，且 **100% 复用 `Cargo.lock` 现有密码学与网络底座，零新增原生 C 库**。
> 配套文档：[09-原因篇](file:///home/wwwroot/mica-term-gpui/docs/09-cloud-sync-root-causes-and-industry-analysis.md) · [11-计划篇](file:///home/wwwroot/mica-term-gpui/docs/11-cloud-sync-roadmap-plan.md) · [12-实施篇](file:///home/wwwroot/mica-term-gpui/docs/12-cloud-sync-step-by-step-execution-spec.md)

---

## 一、总体架构与安全边界（零信任端到端加密 E2EE）

第三方网盘（坚果云）与公有云对象存储均被视为**不可信传输与存储介质**。方案在架构上严格分离两把钥匙：

1. **存储通道凭据（仅存本机，绝不同步）**：
   - WebDAV 的用户名 + 应用密码，或对象存储的 `AccessKeyId` + `SecretAccessKey`；
   - 仅保存在当前设备的 `FallbackCredentialStore`（键名：`sync/backend_credentials`），绝不进入任何云端快照。
2. **同步加密主密码（Master Password，端到端加密核心）**：
   - 用户首次创建云端同步库时设定「同步加密主密码」；第二台设备接入时输入该主密码即可解锁派生同一把密钥，密码本身永不上传；
   - **密钥派生链（100% 复用锁定依赖 `argon2 0.6` + `hkdf 0.12` + `sha2 0.10` + `chacha20poly1305 0.10`）**：
     ```text
     用户同步主密码 (UTF-8) + manifest.kdf_salt (32B 随机盐)
        │
        ▼ Argon2id (v19, m = 64 MiB, t = 3, p = 4)
     MasterKey (32 Bytes, ZeroizeOnDrop)
        ├──▶ HKDF-SHA256("mica-term-sync/v1/vault-aead")   ──▶ vault_aead_key (32B, XChaCha20-Poly1305)
        ├──▶ HKDF-SHA256("mica-term-sync/v1/manifest-mac") ──▶ manifest_mac_key (32B, HMAC-SHA256)
        └──▶ HKDF-SHA256("mica-term-sync/v1/key-verifier") ──▶ verifier_tag (32B, 秒级校验主密码是否正确)
     ```
   - **无感自动同步解锁**：派生出的 `MasterKey` 缓存在本机 `FallbackCredentialStore`（键名：`sync/vault_key/<vault_id>`，按 `vault_id` 隔离），平时启动与后台自动同步静默完成，无需每次弹窗输密码；同时支持随时轮换修改主密码。
   - **严防本机明文泄漏（Codex 交叉审查重点加固）**：本机用于三路合并的基准快照 `base_snapshot.mica.enc` 与历史保护备份 `sync_backups/*.mica.enc` **直接以同一套 `XChaCha20-Poly1305` 密文格式落盘**，绝不把明文密码或私钥写进未加密的 `workspace.redb`！

---

## 二、远端存储布局：把“当前金库”与“时间节点备份”合二为一

为了极致适配坚果云 WebDAV 的请求频率限制（600 次 / 30 分钟），同时避免每次同步重复上传两份文件（`vault.enc` + `backup.enc`），远端目录仅包含 **1 个轻量指针文件 + 1 个不可变时间节点快照目录**：

```text
<远端同步根目录，如 /dav/MicaTerm/ 或 s3://my-bucket/mica-term/>
 ├── manifest.json                                                 # ~600 Bytes：KDF 参数 + 头指针 + 整包 HMAC
 └── snapshots/
      ├── 20261128T140012Z-r000001-8f3a91c2d4e5f601.mica.enc       # 不可变加密快照 #1 (Gzip + XChaCha20-Poly1305)
      ├── 20261128T153240Z-r000002-19b4e702a8c3d914.mica.enc       # 不可变加密快照 #2
      └── 20261128T161005Z-r000003-7c2d5e88f1049ab3.mica.enc       # 当前 Head 快照（同时也是最新时间节点备份！）
```

### 四大核心优势
1. **上传流量与请求数直接减半**：每次发生数据变更，客户端只上传 **1 份** `snapshots/<UTC时间>-r<版本>-<16位随机commit_id>.mica.enc`，上传校验成功后再更新 600 字节的 `manifest.json` 指向它。
2. **天然零撕裂读取（Zero Torn-Read）**：所有快照文件一旦写入永不原地覆盖修改；在 `manifest.json` 更新完成前，其他设备读到的永远是上一份完整快照。
3. **日常空闲轮询仅需 1 次 600B `GET`**：后台定时检查只需拉取 `manifest.json` 比对 `head_commit_id`；无变化时 0 快照下载，24 小时每 10 分钟检查一次全天仅消耗 144 次轻量请求（不到坚果云单半小时配额的 1/4）。
4. **无锁防并发覆盖（通杀阿里云 OSS 与坚果云）**：
   - 每个快照文件名带 64-bit/128-bit 随机 `commit_id`，两台电脑同秒上传绝不会互相覆盖快照文件；
   - 快照密文内部记录父提交 `parent_commit_ids: Vec<String>`；
   - 更新 `manifest.json` 时：若后端支持 `ETag` 条件写（S3 标准桶），附带 `If-Match`（新建带 `If-None-Match: *`）；同时在**发生推送（Push）时**顺带执行一次 `snapshots/` 列举，若发现存在未被纳入祖先链的并发兄弟快照（例如阿里云 OSS 或坚果云忽略了条件头导致两台设备同秒写了不同 `r42`），立即拉取兄弟快照在内存跑同一套三路合并，生成合并提交 `r43`（`parents: [cid_A, cid_B]`）并更新指针，**无需脆弱的 WebDAV `LOCK/UNLOCK` 即可做到零并发丢包**！
   - **滚动容量治理**：默认保留最近 **30 个**已合并的历史时间节点快照（可配 10~100），异步安全清理更早的过期快照（严格保护当前 `head` 及任何未合并分支不被误删）。

---

## 三、全场景合并算法：新设备、双老设备（A+B）与离线冲突如何完美闭环？

### 3.1 同步范围与原子绑定模型

在加密载荷 `SyncVaultPayload` 内，数据按业务不变量封装为 **5 类实体集合**（设备名、资产统计等隐私元信息也全部放入密文内，不在明文 `manifest.json` 暴露）：

| 同步维度 | 密文内原子结构 | 关键设计细则（消除错位与噪音） |
| :--- | :--- | :--- |
| **1. 主机与目录树** | `SyncedRecord<HostRecord>`<br>（含 `HostNode` + `SecretPayload`） | **主机配置与密码/内联私钥/代理密码原子打包在同一条记录中**，绝不出现“认证切成了密码但密码没同步过来”的半残状态。`HostFolder.expanded`（折叠箭头状态）留作本机视图状态，**不计入同步哈希、不触发上传**。 |
| **2. 身份与 SSH 密钥** | `SyncedRecord<KeychainRecord>`<br>（含 `KeychainEntry` + `SecretPayload`） | 完整同步登录身份、生成的 Ed25519/RSA 私钥 PEM、密码短语、SHA256 指纹与身份关联 `key_id`。 |
| **3. 命令片段** | `SyncedRecord<SnippetItem>` | 为内置 3 条初始诊断片段赋予固定确定性 ID（`builtin-snippet-*`），升级首次同步时对未改动的内置片段做一次性归一，彻底根除多机默认片段翻倍。 |
| **4. 偏好设置与自定义主题** | `SyncedRecord<SyncableSettings>` +<br>`SyncedRecord<CustomThemeBlob>` | 采用**明确白名单**同步：`dark_mode`、`dark_theme`、`light_theme`、`tint_ui_with_theme`、`font_family`、`scrollback_lines`、`follow_sftp_cwd`、终端高亮开关、鼠标动作、同平台快捷键 `overrides`（按 `windows_linux` / `macos` 分槽保存，互不污染）及 `themes/` 下的自定义主题原文件。`debug_logging`、面板开合态、迁移位与本机默认字号留在本机。 |
| **5. 删除墓碑集合** | `BTreeMap<EntityKey, Tombstone>` | 记录 `(entity_kind, id, deleted_at_ms, deleted_by_device)`，确保单端删除能准确传达给其他设备，不会死灰复燃。 |

---

### 3.2 四大核心场景推演（逐一对照您的关切）

```mermaid
flowchart TD
    Start["触发同步 (手动 / 启动拉取 / 本地变更防抖 / 定时轮询)"] --> CheckManifest{"远端存在 manifest.json ?"}
    CheckManifest -- "不存在 (首个接入设备)" --> InitCloud["生成 vault_id + salt\n加密上传 r1 快照并写入 manifest.json\n保存本机加密 base 快照"]
    CheckManifest -- "已存在" --> HasBase{"本机存在该 vault_id 的\n上次同步基准 Base ?"}

    HasBase -- "无 Base (新设备 或 老设备首次接入)" --> CheckEmpty{"本机是否为空白新设备?\n(无主机/密钥/自定义主题/改动片段)"}
    CheckEmpty -- "是纯新设备" --> PullClean["直接拉取云端最新快照落盘\n绝不上传空库覆盖云端!"]
    CheckEmpty -- "否! 本机已有资产 (如设备B有主机B, 云端有主机A)" --> BackupFirst["① 强制生成本机加密保护快照 pre-first-sync\n② 执行无 Base 的 ID 并集合并: {主机A} ∪ {主机B} = {A, B}\n③ 落盘 {A, B} 并上传合并后新快照 r(N+1)"]

    HasBase -- "有 Base (日常多端同步)" --> ThreeWay["基于 (Base, Local, Remote) 逐实体执行 Git 式三路合并"]
    ThreeWay --> ApplyAndPush["若有远端变更: 原子落盘更新 UI (有本地冲突输家先存本机保护快照)\n若有本地新增/合并变更: 上传新快照并推进 manifest"]
```

#### 场景 A：全新空白设备接入已同步的云端
- **判定条件**：本机无该 `vault_id` 的 `Base`，且无任何用户主机、无密钥凭据、无自定义主题、无显式修改过的设置，片段处于未初始化或未改动的默认初始态。
- **执行动作**：验证主密码通过后，**100% 纯拉取云端最新快照到本地**，更新本地 `Base` 指针，0 字节上传，绝不可能拿空白状态覆盖云端！

#### 场景 B：两台都不是新设备（设备 A 已有 `{主机 A}`，设备 B 已有 `{主机 B}`）
- **首次配对合并提示与自动双保险**：
  1. 设备 A 先开启同步 $\rightarrow$ 云端 `r1` 存有 `{主机 A}`；
  2. 设备 B 配置同一云端地址与主密码：系统检测到云端已有 `{主机 A}`、本机亦有 `{主机 B}`，在首次同步时：
     - **第一步（本机兜底备份）**：自动在本机 `sync_backups/` 生成加密快照 `pre-first-sync-<时间>.mica.enc`；
     - **第二步（并集无损融合）**：不同 UUID 的主机、文件夹、密钥、片段**全部求并集保留** $\rightarrow$ 得到完整的 **`{主机 A, 主机 B}`**！即使极端情况下两台旧设备恰好有相同 ID 但内容不同的项（例如同 ID 内置片段被两边改成不同命令），胜出方保留原位，输家自动克隆为 `xxx (同步冲突副本)`，**首次合库 0% 丢数据**；
     - **第三步（双向对齐）**：设备 B 落盘 `{主机 A, 主机 B}` 并发布 `r2`；设备 A 下次同步自动拉取 `r2`，两端从此完全一致拥有 `{主机 A, 主机 B}`！

#### 场景 C：日常多端交替与离线编辑（基于 `Base` 的 Git 式三路合并）
有了上次同步确认的加密基准 `Base`，对比 `(Base, Local, Remote)` 每一条实体记录，**单边增删改完全不依赖两台电脑的系统时钟谁快谁慢**：
1. `Local == Base` 且 `Remote != Base` $\rightarrow$ **仅云端改了（或删了）** $\rightarrow$ 直接采纳 `Remote`；
2. `Remote == Base` 且 `Local != Base` $\rightarrow$ **仅本机改了（或删了）** $\rightarrow$ 直接保留 `Local` 并推送上云；
3. `Local == Remote` $\rightarrow$ 两端一致 $\rightarrow$ 无操作；
4. `Local != Base` 且 `Remote != Base` 且 `Local != Remote`（**真正的离线双边同时改同一台主机/同一条片段**）：
   - 按确定的 `(updated_at_ms, updated_by_device_id)` 选出胜者（LWW）；
   - **关键防丢机制**：只要本次合并覆盖或删除了任何一条带有本机未推送修改（`Local != Base`）的记录，在写回本机前**立即把当前本机状态写入 `sync_backups/conflict-guard-<时间>.mica.enc`**，并在设置页时间轴标记「含本机离线冲突保护点」，哪怕输掉的那版密码从未上过云，也能随时一键找回！

#### 场景 D：合并后目录树与引用的自愈不变量（Tree & Reference Healing）
- **防孤儿隐身**：若设备 A 删除了分组文件夹 `F`（只对 A 当时看到的子项记墓碑），而设备 B 离线在 `F` 下新建了 `主机 H`，合并后 `H` 存活但 `F` 已删——树自愈纯函数 `heal_host_tree` 自动将失去父文件夹的 `H` 提升至根目录（`parent_id = None`），绝不让 `H` 变成看不见的幽灵节点。
- **防互移成环**：若设备 A 将文件夹 `F1` 移入 `F2`，同时设备 B 将 `F2` 移入 `F1`，合并后环检测按确定性字典序自动断开其中一条父边回到根目录，杜绝死循环。
- **活跃终端零中断**：后台同步更新资产时，**绝不断开当前正在运行的 SSH 终端与 SFTP 传输**；当用户后续点击终端右键「重新连接会话」时，按 `host_id` 重新从最新资产树与凭据库解析连接参数，无缝启用新同步过来的密码或密钥。

---

## 四、WebDAV 与对象存储统一后端及四云预设方案

### 4.1 统一 `SyncBackend` 抽象与 HTTP/TLS 底座
- **零新增 C 依赖的桌面端 HTTPS 客户端**：直接采用 `Cargo.lock` 已锁定的 `hyper 1.12` + `hyper-util 0.1.21` + `hyper-rustls 0.27.10`（显式启用 `http1` + `native-tokio` + `tls12` + `aws-lc-rs` + `rustls-native-certs`），直接复用 `russh` 已链接的 `aws-lc-rs` 密码库与操作系统根证书，完美兼容 `build-win-64.sh` 的 `cargo-xwin` Windows 交叉编译！
- **极简 `SyncBackend` Trait（仅 5 个原子原语，拒绝过度抽象）**：
  - `ensure_ready()`（初始化校验连接与 WebDAV 逐级 `MKCOL` 建目录）
  - `get_object(rel_path) -> Result<Option<(Bytes, Option<String>)>>`（返回内容与原始强 `ETag`）
  - `put_object(rel_path, body, PutCondition) -> Result<Option<String>>`（支持 `Any` / `IfNoneMatchStar` / `IfMatch(etag)`）
  - `list_objects(rel_prefix) -> Result<Vec<RemoteObjectMeta>>`（自动处理分页）
  - `delete_object(rel_path) -> Result<()>`

### 4.2 五大开箱即用预设模板与 URL 单一事实源归一化

| 预设服务商 | 协议后端 | 默认寻址模式 | 智能填写引导与防呆归一化规则 |
| :--- | :--- | :--- | :--- |
| **坚果云 WebDAV** | `WebDavBackend` | URL 路径拼接 | 默认端点 `https://dav.jianguoyun.com/dav/` + 必填子目录（默认 `MicaTerm`）；若遇 `401` 明确提示需使用坚果云「第三方应用密码」而非登录密码。 |
| **通用 WebDAV** | `WebDavBackend` | URL 路径拼接 | 适配 Nextcloud、群晖 Synology、OpenList / AList、自建 Nginx/Caddy WebDAV，支持 HTTP/HTTPS 与自定义子路径。 |
| **腾讯云 COS** | `S3Backend` (SigV4) | **Virtual-Hosted** | 选择地域（如 `ap-shanghai`）+ 桶名（校验或提示含 `-APPID`）；若用户在 Endpoint 中误粘贴了完整桶域名 `https://<bucket>.cos.<region>.myqcloud.com`，自动剥离去重，杜绝拼出 `<bucket>.<bucket>.cos...`！ |
| **阿里云 OSS** | `S3Backend` (SigV4) | **Virtual-Hosted** | 输入 Region（如 `oss-cn-hangzhou` 或 `cn-hangzhou` 自动归一）+ Bucket 名，强制走虚拟主机域名 `https://<bucket>.oss-<region>.aliyuncs.com`。 |
| **七牛云 Kodo** | `S3Backend` (SigV4) | **Virtual-Hosted** | 引导填写七牛 S3 区域 ID（如 `cn-east-1` $\rightarrow$ `https://s3.cn-east-1.qiniucs.com`）与控制台 S3 空间名，标准 SigV4 签名不附带非标 CRC 头。 |
| **通用 S3 / R2 / MinIO** | `S3Backend` (SigV4) | 可选 Virtual / Path | 支持自定义 Endpoint、Region（默认 `auto` / `us-east-1`）与 `Path-Style` 开关（自建 IP+端口 MinIO 默认开启 Path-Style）。 |

---

## 五、UI / UX 交互融合方案（遵循 Superlogical Rex 极简克制美学）

严格遵守现有顶栏设计铁律——**绝不在顶栏常驻堆砌新图标、绝不引起标签区跳动**：

```text
1. 顶栏工作区菜单 [⋯] (src/ui/workspace.rs):
   ├─ 切换为浅色模式 (Rex Daylight)
   ├─ 左侧快捷抽屉                   Ctrl+Shift+B
   ├─ ☁ 立即云同步 (上次: 2 分钟前)          ◀── 已启用时一键触发手动同步
   ├─ ☁ 云同步与备份设置…                   ◀── 直达 open_settings_modal_at(SettingsTab::Sync)
   └─ 偏好设置…                         Ctrl+,

2. 资产库顶栏右侧操作区 (src/ui/vault_view.rs):
   [ 主机 | 片段 | 身份与密钥 ]   [ 🔍 搜索... ]          [ ☁ 已同步 · 刚刚 ] [ + 新建主机 ] [ >_ ]
                                                          └── 紧凑轻量状态胶囊：显示「未开启 / 同步中 / 已同步 / 待处理」，
                                                              点击在未配置时打开设置向导，已配置时可一键立即同步或查看快照历史

3. 偏好设置新增第 4 页：`数据云同步` (SettingsTab::Sync, src/ui/modals.rs):
   ┌──────────────────┬──────────────────────────────────────────────────────────────┐
   │ 外观与主题        │ 数据云同步                                                    │
   │ 通用与终端        │ 端到端加密同步主机、密钥、片段与主题配置，支持多端自动合并与时间点回滚 │
   │ 快捷键            ├──────────────────────────────────────────────────────────────┤
   │ ☁ 数据云同步  ●   │ [ 状态卡片 ] ● 已连接 · 坚果云 WebDAV  |  上次同步: 11:20:05   │
   │                  │             [ ↻ 立即同步 ]  [ 修改同步主密码 ]  [ 断开此设备 ]  │
   │                  │                                                              │
   │                  │ [ 存储后端 ] [坚果云] [腾讯云COS] [阿里云OSS] [七牛云] [通用S3] │
   │                  │   服务地址 / 地域 / Bucket / 同步子目录 / 访问凭据  [ 测试连接 ] │
   │                  │                                                              │
   │                  │ [ 同步策略与范围 ]                                            │
   │                  │   ☑ 自动同步（启动拉取 + 本地修改 5 秒防抖上云 + 每 10 分钟检查）│
   │                  │   ☑ 主机与分组   ☑ 身份与密钥   ☑ 命令片段   ☑ 外观与自定义主题 │
   │                  │                                                              │
   │                  │ [ 时间节点历史快照 (云端 12 份 · 本机保护点 3 份) ]             │
   │                  │   • 2026-11-28 11:20 · Office-PC · 42 主机 / 5 密钥 / 12 片段  │
   │                  │     [ 合并找回缺失项 ]  [ 完整回滚到此节点… ]                  │
   │                  │   • 2026-11-28 09:15 · MacBook   · 40 主机 / 5 密钥 / 11 片段  │
   └──────────────────┴──────────────────────────────────────────────────────────────┘
```

### 两种一键快照恢复模式（让时间节点备份真正好用）
- **「合并找回缺失项」（推荐、零破坏）**：解密选中的历史时间点快照，只把其中当前已被误删的主机、密钥、片段重新并入当前列表，不删除近期新增的任何资产；
- **「完整回滚到此节点…」**：先弹窗预览「将新增 X 项、覆盖 Y 项、移除 Z 项」，确认后**先将当前状态自动存为一条新保护备份**，再将该时间节点状态作为最新 revision 应用到本机并发布至云端（同时为移除项生成墓碑，让其他设备也一致回滚到该节点）。
