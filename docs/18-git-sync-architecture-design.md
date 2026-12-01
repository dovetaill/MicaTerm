# Mica Term GPUI（V4 Git 仓库云同步）：零外部依赖原生 Git 协议、单笔原子提交与私有库强校验架构设计（方案篇）

> [!NOTE]
> **核心设计理念**：**「内置纯 Rust 极简 Git 智能传输协议（HTTPS + SSH） $\times$ `PublishView` 单笔快进原子提交 $\times$ 客户端内存解密实体三路自动合并 $\times$ 私有仓库前置硬门禁 + 强制端到端加密」**——无需用户电脑安装 `git`、无需打包臃肿外部 `MinGit`、无需新增未锁定重型库，直接复用现有密码学与合并底座跑通 **GitHub / GitLab / Gitee / 通用 Git**。
>
> 配套文档：[17-原因篇](file:///home/wwwroot/mica-term-gpui/docs/17-git-sync-root-causes-and-tradeoffs.md) · [19-计划篇](file:///home/wwwroot/mica-term-gpui/docs/19-git-sync-roadmap-plan.md) · [20-实施篇](file:///home/wwwroot/mica-term-gpui/docs/20-git-sync-step-by-step-execution-spec.md)

---

## 一、总体架构与安全边界（零信任双锁机制）

Git 远程仓库在安全模型上与坚果云 WebDAV、公有云对象存储保持完全同级的**不可信存储介质假设**，并叠加**仓库可见性防暴露门禁**：

```mermaid
flowchart LR
    subgraph Local["Mica Term 客户端本机 (可信域)"]
        Vault["资产库 + 凭据库\n(Host / Keychain / Snippet / Theme)"]
        Merge["三路实体合并器\nmerge_vault_payloads()"]
        Crypto["E2EE 封包器\nArgon2id + XChaCha20-Poly1305"]
        GitWire["内置纯 Rust Git 协议栈\npkt-line + Packfile v2"]
        LocalSec["本机独立凭据槽\nsync/backend_credentials\n(PAT 或 同步专用 SSH 私钥)"]
        MasterKey["同步加密主密码派生密钥\nsync/vault_key/{vault_id}"]
    end

    subgraph Remote["Git 托管平台 (GitHub / GitLab / Gitee / 通用 Git)"]
        PrivGate{"私有性硬门禁\nrequire_private()\n仅允许 Private!"}
        GitRepo["私有 Git 仓库分支树\nmanifest.json + snapshots/*.mica.enc"]
    end

    Vault <--> Merge <--> Crypto <--> GitWire
    MasterKey --> Crypto
    LocalSec --> GitWire
    GitWire -- "1. 每次推送前校验私有状态" --> PrivGate
    PrivGate -- "Private 通过" --> GitRepo
    PrivGate -- "Public / Internal 阻断 (0字节上传)" --> GitWire
```

1. **第一道锁（通道鉴权 + 私有仓库硬门禁）**：
   - 访问令牌（PAT）或同步专用 SSH 私钥仅存于本机 `FallbackCredentialStore`（`sync/backend_credentials`），**绝不写入云端同步快照，也绝不引用被同步的业务 `KeychainEntry`**；
   - 在「测试连接」、「首次配对保存」以及**每一次向远端推送提交前**执行 `require_private()`：若目标仓库为 `public`（公开）或企业 `internal`（内部全员可见），立即抛出 `SyncError::RepositoryNotPrivate` 阻断上传。
2. **第二道锁（强制同步加密主密码 E2EE）**：
   - 100% 复用 [crypto.rs](file:///home/wwwroot/mica-term-gpui/src/sync/crypto.rs) 的 `Argon2id (64 MiB, t=3, p=4) -> HKDF-SHA256 -> XChaCha20-Poly1305 + HMAC-SHA256` 封包规范；
   - 远端分支工作树内存放的与 WebDAV / S3 完全一致：`<prefix>/manifest.json`（~600 B 签名清单）与 `<prefix>/snapshots/<UTC>-r<rev>-<commit_id>.mica.enc`（压缩密文包）。

---

## 二、纯 Rust 原生 Git 智能传输协议与有界 Packfile 设计

直接复用工程内已有的 `SyncHttpClient`（`hyper-rustls`）、`russh 0.65`、`flate2` 与 [Cargo.lock](file:///home/wwwroot/mica-term-gpui/Cargo.lock) 已锁定的 SHA-1 原语，实现紧凑自洽的 Git Wire Protocol（约 550～650 行纯 Rust 代码）：

### 2.1 双传输通道统一字节流模型
| 传输模式 | URL 识别形式（单一事实源推导） | 底层复用组件 | 握手与执行细节 |
| :--- | :--- | :--- | :--- |
| **Smart HTTPS** | `https://host/owner/repo[.git]`<br>`http://host/owner/repo[.git]` | [SyncHttpClient](file:///home/wwwroot/mica-term-gpui/src/sync/http_client.rs#L28) | 1. 发现引用：`GET .../info/refs?service=git-upload-pack`（或 `git-receive-pack`），校验 `200 OK`、Content-Type `application/x-<service>-advertisement` 及首包 `# service=<service>`；<br>2. 数据交互：`POST .../<service>`（携带 `Authorization: Basic ...` 与 `User-Agent: mica-term-gpui/0.2`）；<br>3. **严格重定向边界**：绝不跨域名或降级 HTTP 重放携带 PAT 的请求；若遇重定向返回明确规范化提示。 |
| **SSH 通道** | `git@host:owner/repo[.git]`<br>`ssh://[user@]host[:port]/owner/repo[.git]` | [russh 0.65](file:///home/wwwroot/mica-term-gpui/src/ssh/client.rs) + [KnownHostsStore](file:///home/wwwroot/mica-term-gpui/src/ssh/known_hosts.rs) | 建立已认证 SSH 会话后，打开**无 PTY 的二进制双向 `session` 通道**，执行 `git-upload-pack '<quoted_repo_path>'` 或 `git-receive-pack '<quoted_repo_path>'`，直接在同一 `pkt-line` 帧解析器上读写字节流（单次同步内可复用同一条已认证 SSH 连接完成拉取与推送，省去二次握手耗时）。 |

### 2.2 空闲轮询、冷启动浅拉取与增量拉取带宽优化
1. **后台 10 分钟空闲轮询（仅 ~300 Bytes，零 Packfile 下载）**：
   - 本地同步目录 `<sync_dir>/git_cache/` 按目标仓库缓存最近一次已验签分支头部的 `GitOid`（20 字节 SHA-1）及其树快照；
   - 定时轮询仅执行第 1 步引用发现（`info/refs` 或 SSH 读取广告后立即发 `0000` 结束）：若远端分支 `GitOid == cached_tip_oid`，**直接确认远端无变化，0 字节 Pack 下载**！
2. **首次接入冷启动（`deepen 1` 浅克隆）**：
   - 请求能力：`side-band-64k ofs-delta shallow no-progress agent=mica-term/0.2`（不请求 `thin-pack`，确保服务端只发自包含包）；
   - 发送 `want <tip_oid> ...` + `deepen 1` + `0000` + `done`：哪怕该 Git 仓库已有上千次历史同步提交，客户端也**只拉取最新 1 层提交树**（不拉历史旧包，网络与磁盘开销恒定 $O(1)$）。
3. **日常多端增量拉取（`shallow <prev> + have <prev>`，仅 ~20 KB）**：
   - 当本地已有上次浅提交 `prev_oid` 时，发送 `want <new_tip_oid>` + `shallow <prev_oid>` + `0000` + `have <prev_oid>` + `done`；
   - Git 服务端识别出客户端已持有 `prev_oid` 的全部旧快照 Blob，**只下发本次新增的 1 个快照文件 + 新 `manifest.json` + 更新的 Tree/Commit（实测仅 ~21 KB）**！若离线跨度过大（如超过 32 代提交），自动切回 `deepen 1` 单层刷新。

### 2.3 Packfile v2 安全解码与最小对象推送
- **防压缩炸弹与协议越界硬限额**（单一入口强约束）：
  - 拒绝实验性 `object-format=sha256` 仓库并给出明确提示；
  - 校验 `PACK` 魔数、版本 `2`、对象计数上限（`<= 4,096`）、使用 `flate2::Decompress` 精确跟踪每个对象的 Zlib 流结束边界（`Status::StreamEnd`），并校验末尾 20 字节整包 SHA-1 摘要；
  - 支持包内 `OBJ_OFS_DELTA` 与 `OBJ_REF_DELTA`（含包内前向基准引用拓扑解析），限制最大 Delta 链深 `<= 64`、单对象还原上限 `32 MiB`、整包累计还原上限 `128 MiB`，超限立报 `SyncError::ResourceLimitExceeded`。
- **最小增量推送包生成**：
  - 推送时客户端无需计算复杂 Delta，只需将本次新增的 Blob（新快照 + 新 `manifest.json`）、受影响路径上的新 Tree 以及 1 个新 Commit 编码为标准非 Delta Zlib 压缩的 `PACK v2` 流（一次常规同步推送仅包含 **4～6 个 Git 对象**）；
  - 严格解析 `git-receive-pack` 返回的 `report-status`（含 `side-band-64k` 通道解包）：**必须同时确认 `unpack ok` 与 `ok refs/heads/<branch>` 才算推送成功**，绝不因 HTTP `200` 或 SSH `exit 0` 误判成功！

---

## 三、`PublishView` 暂存视图与单笔原子提交合并协议（AGY × Codex 联合设计）

为了既让 WebDAV / S3 保持现有并发兄弟扫描能力，又让 Git 后端在单轮同步（含多分支收敛与快照保留清理）中**严格只产生 1 个干净的快进 Git Commit**，且不复制粘贴 [backend.rs](file:///home/wwwroot/mica-term-gpui/src/sync/backend.rs) 的核心逻辑，我们在 `backend.rs` 引入轻量操作级视图 `PublishView`：

```mermaid
sequenceDiagram
    participant Engine as engine.rs
    participant View as PublishView::Git
    participant Merge as merge_vault_payloads
    participant Remote as 远端私有 Git 仓库

    Engine->>View: 1. observe_manifest() (单次拉取锁定 branch_ref 与 tip_oid 树)
    View-->>Engine: 返回锁定的树视图 + Option<RemoteManifest>
    Engine->>Merge: 2. 解密远端 Head 与本机 Base/Local 执行三路实体合并
    Engine->>View: 3. publish_with_kdf(): stage_snapshot(新加密快照暂存内存, 不立即推网)
    View->>View: 4. 计算 retention_paths() 筛出超期旧快照 + 生成签名 manifest.json
    View->>Remote: 5. require_private() 复核私有状态 -> 构造新 Git Tree & Commit
    View->>Remote: 6. git-receive-pack 原子推送 (old_tip_oid -> new_commit_oid)
    alt 远端无并发抢写 (Fast-Forward 成功)
        Remote-->>View: unpack ok + ok refs/heads/<branch>
        View-->>Engine: 返回 ConfirmedSync (全程仅 1 个 Git Commit!)
    else 另一台设备同秒抢先推送 (Non-Fast-Forward 拒绝)
        Remote-->>View: ng refs/heads/<branch> non-fast-forward
        View->>Remote: 自动增量拉取胜出方新 tip_oid
        View->>Merge: 内存对 (公共Base, 本次候选快照, 胜出方Head) 自动二次三路合并
        View->>Remote: 基于新 tip_oid 生成快进合并 Commit 重推 (零人工干预!)
        Remote-->>View: unpack ok + ok refs/heads/<branch>
        View-->>Engine: 返回 ConfirmedSync
    end
```

### 五项关键一致性不变量
1. **单次读取锁定整棵树（消除历史时间线 N+1 拉取）**：
   `observe_manifest` 与 [engine.rs](file:///home/wwwroot/mica-term-gpui/src/sync/engine.rs#L485) 的 `load_snapshot_timeline` 在同一操作内复用同一次锁定的 Git 树与缓存对象，预览 30 个历史快照仅需 **1 次** Git 同步读取，绝不发 30 次网络请求。
2. **原样保留仓库内一切非同步文件**：
   构造新 Git Tree 时，仅在 `<remote_prefix>`（如 `MicaTerm/` 或根目录）下更新 `manifest.json` 与 `snapshots/*.mica.enc`；仓库中用户原有的 `README.md`、`.gitignore`、可执行脚本（`100755`）、符号链接（`120000`）、子模块（`160000`）及其他目录均**按原始字节名、原始文件模式与原始 20B `GitOid` 原封不动保留**，并严格遵守 Git Tree 目录名补 `'/'` 字节序规则（确保 `git fsck --full` 100% 零警告）。若目标路径被同名普通文件或软链接占据阻塞建目录，返回明确 `SyncError::Storage` 绝不静默覆盖用户文件。
3. **默认分支智能解析与持久化绑定**：
   - 若用户在设置中填写了分支名（如 `main` 或 `mica-sync`），固定读写 `refs/heads/<branch>`；
   - 若留空：优先解析远端引用广告中的 `symref=HEAD:refs/heads/<name>`；空仓库（无任何引用）若 REST API 返回了 `default_branch` 则采用该名称，否则初始化为 `main`，并在首次配对成功后将解析出的分支名写回 `SyncConfig.git_branch` 持久锁定。若已绑定金库的远端分支后续被意外删除，同目标重连时明确报错防静默新建空库。
4. **精确区分「并发旧引用冲突」与「分支保护/权限拒绝」**：
   - `ng` 原因为 `non-fast-forward` / `fetch first` / `stale info` $\rightarrow$ 映射为 `SyncError::PreconditionFailed`（展示文案去除了原有的 `"ETag"` 字样，统一为传输中立的并发冲突语义），自动触发重拉与内存三路合并重试（最多 `MAX_RETRIES = 3` 次）；
   - `ng` 原因为 `protected branch` / `GH006` / `pre-receive hook declined` / `permission denied` $\rightarrow$ **绝不盲目重试**，立即返回明确中文提示（例如指导用户在「同步分支」栏改填未锁定的独立分支 `mica-sync`，或开启令牌/密钥写权限）。
   - **网络丢包对账**：若 `git-receive-pack` 发送后遭遇连接闪断，重试前先重新发现远端分支引用，若远端 `tip_oid` 已等于刚刚提交的 `new_commit_oid`（或其已验签后继），直接确认成功，绝不重复提交。
5. **主密码轮换与快照可见性说明**：
   - 主密码轮换（`rotate_vault_master_password`）沿用既有安全契约：若推送期发现远端已被并发改写则明确中止报错，不拿新密钥静默混编旧密钥并发分支；
   - UI 与文档明确向用户说明 Git 存储特性：保留清理会从最新分支树移除超期快照（保持新机浅克隆轻量），但 Git 服务端历史 Commit 仍会保留旧密文直至仓库执行历史清理，因此请使用高强度同步加密主密码。

---

## 四、四大 Git 预设、URL 归一化与私有仓库强门禁方案

### 4.1 四个新增预设与单一解析入口 `NormalizedGitTarget`
在 `SyncProviderKind` 末尾追加 **4 个枚举变体**（UI 预设按钮索引为 `6..=9`，100% 兼容现有 `0..=5` 测试与旧版配置）：

| 索引 | 枚举变体 | UI 标签 | 支持的克隆地址示例与智能默认规则 |
| :---: | :--- | :--- | :--- |
| `6` | `GitHub` | `GitHub` | `https://github.com/owner/repo[.git]` 或 `git@github.com:owner/repo[.git]`（及 GHES 企业域名）。HTTPS 用户名留空自动填充 `x-access-token`。 |
| `7` | `GitLab` | `GitLab` | `https://gitlab.com/group/[subgroup/]repo[.git]` 或自建 GitLab HTTPS/SSH 地址。HTTPS 用户名留空自动填充 `oauth2`。 |
| `8` | `Gitee` | `Gitee 码云` | `https://gitee.com/owner/repo[.git]`（必填个人空间地址名 `login` + 私人令牌）或个人账户 SSH 地址 `git@gitee.com:owner/repo[.git]`。 |
| `9` | `GenericGit` | `通用 Git` | 适配 **Gitea / Forgejo / Codeberg / Coding / CNB / Bitbucket / Gogs / 自建 HTTPS 或 SSH 裸仓库**（含非标端口 `ssh://git@host:2222/path/repo.git` 与 IPv6）。 |

- **单一解析器 `NormalizedGitTarget::parse(config: &SyncConfig)`**：
  - 统一服务于「测试连接」、「保存配对」、`is_same_sync_target` 目标判等、Git 读写传输与私有性校验；
  - 自动区分 SCP 语法 `git@host:owner/repo.git`（冒号后为相对路径，端口 22）与标准 URL `ssh://git@host:2222/owner/repo.git`（显式端口），拒绝在 HTTPS URL 内直接内嵌明文账号密码（`https://user:token@...`）以防日志泄密。

### 4.2 私有仓库双重强门禁 `require_private()` 判定矩阵
为兼顾 **「零放过任何公开/企业全员可见仓库」** 与 **「让 SSH 部署密钥和自建通用 Git 真正可用」**，采用分层实证校验：

1. **GitHub / GitLab / Gitee（HTTPS 访问令牌模式 —— 平台 API 肯定性私有证明）**：
   - **GitHub**：请求 `GET https://api.github.com/repos/{owner}/{repo}`（自建 GHES 走 `{origin}/api/v3/repos/{owner}/{repo}`），携带 `Authorization: Bearer <token>` 与 `User-Agent` $\rightarrow$ **必须满足 `private == true` 且 `visibility` 不为 `"public"` / `"internal"`**，否则硬阻断报 `SyncError::RepositoryNotPrivate`！
   - **GitLab（官方与自建）**：请求 `GET {web_base}/api/v4/projects/{encoded_full_path}`，携带 `PRIVATE-TOKEN: <token>` $\rightarrow$ **必须满足 `visibility == "private"`**（明确拦截 `"public"` 与企业全员可见的 `"internal"`！若令牌漏勾 `read_api` 返回 `403 insufficient_scope`，精确提示补充 `read_api` 权限）。
   - **Gitee**：请求 `GET https://gitee.com/api/v5/repos/{owner}/{repo}`，携带 `Authorization: Bearer <token>` $\rightarrow$ **必须满足 `private == true` 且 `public == false` 且 `internal == false`**，否则硬阻断！
2. **SSH 私钥模式 & `GenericGit`（可选 API 令牌 + 匿名公开暴露反向探针）**：
   - 若用户在 SSH 模式下同时选填了只读 API Token，直接执行上述第 1 层平台 API 校验（并核对 API 返回的仓库克隆路径与当前 SSH 目标一致）；
   - 若仅配置了 SSH 私钥（如 GitHub/GitLab 最小权限 Deploy Key）或使用 `GenericGit`（如 Gitea / 自建 Git）：
     1. 对 GitHub / GitLab / Gitee 及任何可推导 HTTP(S) 端点的目标，发起**不带任何认证头的匿名反向探测**（含未认证平台 API 探测 + 未认证 `GET .../info/refs?service=git-upload-pack`）：
        - 任何公开仓库在 GitHub / GitLab / Gitee / Gitea / 自建 Smart HTTP 上均会对匿名请求返回 `200 OK`（暴露公开元数据或 Git 引用头）$\rightarrow$ **一旦匿名探测获准读取，100% 实锤为公开仓库，立即硬阻断拒绝同步**！
        - 私有仓库对匿名请求必然返回 `401 / 403 / 404`（而随后的已认证 SSH / HTTPS 握手成功证明仓库真实存在且受鉴权保护）。
     2. 对于纯内网无 HTTP 端口的自建 SSH 裸仓库，校验 SSH 公钥鉴权通过并在界面明确展示私有性责任提示，不因无 Web 端口而误杀离线内网环境。

---

## 五、UI / UX 交互融合方案（遵循 Rex 极简美学，完美适配 `880×560`）

完全复用 [modals.rs](file:///home/wwwroot/mica-term-gpui/src/ui/modals.rs#L4609) 持久化的 `Entity<SyncSettingsView>` 四卡片架构，不新增花哨层级：

```text
┌─ 云存储服务与端到端加密配置 (src/ui/modals.rs) ──────────────────────────────────┐
│  [坚果云 WebDAV] [通用 WebDAV] [腾讯云 COS] [阿里云 OSS] [七牛云 Kodo] [通用 S3] │
│  [GitHub] [GitLab] [Gitee 码云] [通用 Git]                                       │
│                                                                                  │
│  本机设备名        [ Office-PC                                                ]  │
│  Git 仓库克隆地址  [ https://github.com/alice/mica-vault.git                  ]  │
│                    快捷切换地址格式: [ HTTPS 令牌地址 ]  [ SSH 密钥地址 ]        │
│  同步分支 (选填)   [ 留空自动跟随远端默认分支 (如 main / master)               ]  │
│  仓库内子目录前缀  [ MicaTerm (可留空直接存于仓库根目录)                       ]  │
│                                                                                  │
│  ── 当克隆地址为 HTTPS 时显示 ──                                                 │
│  用户名 / 空间名   [ GitHub 可留空自动填 x-access-token；Gitee 必填个人空间名  ]  │
│  个人访问令牌 PAT  [ ••••••••••••••••••••••••••••••••                       👁 ]  │
│                                                                                  │
│  ── 当克隆地址为 SSH (git@... 或 ssh://...) 时显示 ──                            │
│  同步专用 SSH 私钥 [ 已配置 Ed25519 私钥 (SHA256:4k9x...) ]                      │
│                    [ 粘贴/导入私钥… ]  [ 一键生成同步专用密钥 ]  [ 复制公钥 ]    │
│                                                                                  │
│  ⓘ 必须使用私有 (Private) 仓库；系统将在连接测试与每次上传前自动校验并拦截公开仓库 │
│  同步加密主密码    [ ••••••••••••••••••••••••••••••••                       👁 ]  │
│  ... (同步数据范围复选框 + [测试连接] + [保存并开启云同步] 保持原位不变)         │
└──────────────────────────────────────────────────────────────────────────────────┘
```

### 交互体验亮点
1. **一键生成同步专用部署密钥（零门槛玩转 GitHub / GitLab Deploy Key）**：
   点击 `[一键生成同步专用密钥]` 即在内存调用 `generate_ssh_keypair(SshKeyAlgorithm::Ed25519, ...)` 生成高强度密钥对，私钥直接填入当前同步草稿（保存后仅入本机 `sync/backend_credentials`），同时自动展示并支持一键复制 `ssh-ed25519 AAAA...` 公钥，用户直接粘贴到 GitHub / GitLab 私有仓库的 `Settings -> Deploy keys`（勾选 `Allow write access`）即可，全程 30 秒搞定且与全部代码仓库权限完全隔离！
2. **智能防串泄凭据缓存**：
   扩展 `SavedProviderSecret` 按归一化目标与认证主体还原草稿凭据，切去其他预设浏览再切回原 Git 仓库时，PAT 或同步专用 SSH 私钥毫发无损自动恢复；切换到不同域名/仓库时自动清空防止凭据误发。
