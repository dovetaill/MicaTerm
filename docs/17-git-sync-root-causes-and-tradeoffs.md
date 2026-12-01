# Mica Term GPUI（V4 Git 仓库云同步）：内置 Git 体积博弈、密文冲突自动合并真相、双模鉴权与私有库加密边界深度分析（原因篇）

> [!IMPORTANT]
> **文档定位**：本文档由 **Antigravity (AGY) × Codex (`gpt-6.2-astra`)** 基于当前代码基线（`refactor/gpui`）与锁定依赖（[Cargo.lock](file:///home/wwwroot/mica-term-gpui/Cargo.lock)）联合只读审查产出。当前阶段**未修改任何业务代码**，待您审阅确认四篇设计文档后再按文档实施。
>
> 配套文档：
> - 方案篇：[18-git-sync-architecture-design.md](file:///home/wwwroot/mica-term-gpui/docs/18-git-sync-architecture-design.md)
> - 计划篇：[19-git-sync-roadmap-plan.md](file:///home/wwwroot/mica-term-gpui/docs/19-git-sync-roadmap-plan.md)
> - 实施篇：[20-git-sync-step-by-step-execution-spec.md](file:///home/wwwroot/mica-term-gpui/docs/20-git-sync-step-by-step-execution-spec.md)

---

## 一、核心疑问 1：Git 同步要不要内置 Git？会不会让软件包变得很大？用户没装 Git 怎么办？

您的顾虑非常精准：**既不能指望所有用户的电脑都装了 `git`，也绝不能为了一个同步功能把原本轻巧的单文件绿色包塞成一个臃肿巨物**。

我们结合当前工程底座（[Cargo.toml](file:///home/wwwroot/mica-term-gpui/Cargo.toml) 与 [build-win-64.sh](file:///home/wwwroot/mica-term-gpui/build-win-64.sh)）对业界 **4 种 Git 接入路线**进行了量化对比：

| 技术路线 | 是否需要用户安装 Git | 对安装包体积与分发形态的影响 | 致命缺陷 / 工程代价分析 | 结论 |
| :--- | :---: | :--- | :--- | :---: |
| **路线 A：调用系统外部 `git` 命令** | **强依赖**<br>（未安装即报错） | `+0 KB` | 1. 普通运维/Windows 新机或未装 Xcode Command Line Tools 的 macOS 根本没有 `git`，开箱即断链；<br>2. 子进程调用在 Windows 上易出现黑框闪烁、杀软拦截、`GIT_ASKPASS` / `SSH_ASKPASS` 临时脚本泄漏凭据，以及遇到未知 SSH 指纹时子进程挂死等问题。 | ❌ 淘汰 |
| **路线 B：随安装包捆绑 `MinGit / PortableGit`** | 不依赖 | **压缩包暴涨 `+25 MB`**<br>**解压后暴涨 `+55 MB`**<br>（多出上百个 `.exe`/`.dll`） | 当前 [build-win-64.sh](file:///home/wwwroot/mica-term-gpui/build-win-64.sh#L194-L213) 产出的便携包核心只有 **1 个独立的 `mica-term-gpui.exe`**。捆绑 `MinGit` 会引入 `git.exe`、`libcurl`、`openssl`、`msys-2.0.dll` 等上百个外部文件，彻底破坏单文件绿色便携形态。 | ❌ 淘汰 |
| **路线 C：引入 C 库 `git2` (`libgit2` + `libssh2`) 或全量 `gix`** | 不依赖 | 可执行文件增加数 MB，且拉入几十个新 crate 或 C 源码 | 1. `git2` 依赖 C 语言 `libgit2` 与 `libssh2`，不仅破坏 `cargo-xwin` 纯 Rust 跨平台构建稳定性，还与项目已有的 `russh` + `rustls` 重复造了两套 SSH/TLS 栈；<br>2. 全量 `gix` 面向完整代码开发仓库（包含工作区检出、submodule、index、mmap 索引等数十个子包），对仅需同步加密快照的场景属于重度冗余。 | ❌ 淘汰 |
| **路线 D（采用）：复用软件现有网络与密码底座，纯 Rust 内置极简「Git 智能传输协议（Smart HTTP + SSH Pack）」** | **完全不依赖！**<br>（裸机开箱即用） | **极微增量（代码仅数百行，零外部二进制，保持单 `.exe`）** | 外部 `git.exe` 之所以有 50 MB，是因为它包含 `rebase / blame / diff / bisect / gui / perl` 等上百个代码研发工具；而云同步只需要 Git 标准网络协议中最核心的 **`git-upload-pack`（拉取）+ `git-receive-pack`（原子推送）+ `Packfile v2` 对象打包**！<br>更关键的是：Mica Term **已经内置了** HTTPS 客户端（[http_client.rs](file:///home/wwwroot/mica-term-gpui/src/sync/http_client.rs) 的 `hyper-rustls`）、SSH 客户端（[client.rs](file:///home/wwwroot/mica-term-gpui/src/ssh/client.rs) 的 `russh 0.65`）、Zlib 压缩（`flate2 1.1.11`）以及锁定在 [Cargo.lock](file:///home/wwwroot/mica-term-gpui/Cargo.lock#L7002-L7017) 中的 SHA-1 实现（`sha1_smol` / `sha1`）！ | ✅ **最优解** |

### 追问：为什么不只调用 GitHub / GitLab / Gitee 的网页版 REST 文件接口（Contents API），而非要实现标准 Git 传输协议？
如果只调各家 REST Contents API，看似省事，实则有 **4 个硬伤**：
1. **平台协议高度碎片化，无法通杀「其他 Git 平台」**：GitHub（`/repos/{o}/{r}/contents/{p}`）、GitLab（`/api/v4/projects/{id}/repository/files/{p}` 且创建用 `POST`、更新用 `PUT`）、Gitee、Bitbucket、Coding 的文件读写 API 各不相同，而自建裸 Git 仓库（`git init --bare` / Nginx `git-http-backend`）根本没有 REST API。**唯有 Git Smart Protocol 是全行业 100% 统一的标准协议**，写一套即可通杀所有 Git 平台！
2. **不支持纯 SSH 密钥同步**：REST API 只能用 HTTP Token，无法使用 `git@github.com:user/repo.git` 的 SSH 私钥 / 部署密钥（Deploy Key）。
3. **非原子碎提交爆炸**：现有同步每轮需要写入新快照、更新 `manifest.json`、清理超期旧快照。用单文件 Contents API 会产生 **3～5 个零碎 Git Commit**，且中途断网会留下半残状态；而用原生 `git-receive-pack` 可以将「新增快照 + 更新签名清单 + 移除过期快照」打包进 **唯一 1 个原子 Git Commit** 一次推送完成！
4. **无 Base64 膨胀与单文件 1 MB 限制**：Contents API 强制 Base64 编码（体积膨胀 33%）且部分平台对单文件 API 限制 1 MB；原生 Packfile 二进制直传既快又省流量。

---

## 二、核心疑问 2：Git 同步文件是不是更容易处理冲突？如何做到「100% 自动处理冲突」而不让用户手动处理？

这是一个极其关键的架构认知分水岭——**必须把「Git 的文本行合并（`git merge`）」与「Git 的提交图原子并发控制 + 客户端实体级三路合并」区分开来**：

### 2.1 为什么绝不能靠传统 `git merge` 文件行合并来处理同步冲突？
1. **端到端加密（E2EE）对 Git 文本合并完全不可见**：
   为了保护您的服务器密码与私钥，所有快照都经过 `XChaCha20-Poly1305`（带 24 字节随机 Nonce）高强度加密。即便只改了一台主机的备注，密文每一个字节都会发生雪崩式变化。如果依赖 Git 传统文件合并，两台设备并发修改时只会触发 `CONFLICT (binary): Merge conflict`，根本无法按行合并，只会把冲突甩给用户手动处理。
2. **即便按主机拆成几百个独立 `.enc` 小文件放进 Git 树也弊大于利**：
   - **暴露敏感结构侧信道**：任何人拿到仓库都能从文件名数量和提交时间直接看出“您有 86 台生产服务器、今天凌晨改了哪 3 台”；
   - **依然解不了业务级冲突**：两台设备离线同时改了同一台主机的密码，或者设备 A 把目录 `F1` 移入 `F2`、设备 B 把 `F2` 移入 `F1`（成环），Git 树合并照样报错或写出坏树，不懂终端资产自愈规则。

### 2.2 那 Git 同步究竟如何让冲突处理变得更强，并实现「100% 全自动、零人工干预」？
答案是：**用 Git 协议天生的「强一致分支引用 CAS（Compare-And-Swap）」守住并发大门，再用 Mica Term 已成熟的「客户端内存解密三路合并引擎（[merge.rs](file:///home/wwwroot/mica-term-gpui/src/sync/merge.rs)）」全自动消解一切冲突！**

对比之前的 WebDAV / 部分对象存储：坚果云 WebDAV 与阿里云 OSS 原生接口不支持或忽略条件写 `If-Match`，因此 [backend.rs](file:///home/wwwroot/mica-term-gpui/src/sync/backend.rs#L479-L592) 不得不先盲传快照，再靠扫描 `snapshots/` 目录捞取并发兄弟文件来事后兜底。

而在 **所有 Git 平台** 上，`git-receive-pack` 更新分支 `refs/heads/<branch>` 时都强制携带 `(old_git_oid -> new_git_oid)` 原子校验：
1. **单边修改 / 不同资产并发修改（日常 99% 场景）**：
   - 设备 A 新增了 `主机 A` 并率先将远端分支从 `c1` 推进到 `c2`；
   - 设备 B 离线新增了 `主机 B`（或改了 `片段 S`），尝试推送 `c1 -> c2'`；
   - Git 服务端**毫秒级原子拒绝非快进覆盖（Non-Fast-Forward）**，绝不发生后写覆盖先写的静默丢包；
   - **客户端全自动闭环（用户完全无感）**：Mica Term 捕获该状态后，**不弹窗报错、不要求用户手动 merge**，自动增量拉取 `c2`（仅约 20 KB），在内存中解密 `(Base=c1, Local=设备B, Remote=c2)` 调用 `merge_vault_payloads` 自动合出 `{主机 A, 主机 B}`，以 `c2` 为父节点生成快进提交 `c3`（`c2 -> c3`）自动重推成功！
2. **极端离线同实体硬冲突（设备 A 与设备 B 离线同时把同一台主机的密码改成了不同值）**：
   - 同样全自动收敛，绝不弹 `<<<< ==== >>>>` 让用户手改；
   - 合并器按确定性时序与字典序规则（[merge.rs](file:///home/wwwroot/mica-term-gpui/src/sync/merge.rs#L47-L82)）自动选出胜出版本，同时在落盘前自动触发 `overwrote_unpushed_local = true`，将输掉的那一版未推送本地状态加密保存到本机 `sync_backups/conflict-guard-*.mica.enc`（[local_store.rs](file:///home/wwwroot/mica-term-gpui/src/sync/local_store.rs#L373)）。用户无需任何手动干预即可继续工作，万一需要旧密码也能在「时间节点历史快照」一键找回。
3. **全程纯快进提交（Fast-Forward Only），零 `--force` 强推**：
   - GitLab、GitHub、Gitee 默认将主分支设为**受保护分支（Protected Branch，禁止 Force Push）**。我们的方案从不重写历史、从不强推，每一轮同步都是标准快进提交，完美兼容默认分支保护策略（若用户给分支额外开启了“禁止直接 Push、仅限 PR 合并”的企业锁，则精确识别钩子拒绝原因并引导填写独立同步分支如 `mica-sync`，绝不与普通并发冲突混淆死循环重试）。

---

## 三、核心疑问 3：Git 同步需要 SSH 密钥还是 API Key？主流 Git 平台有哪些真实坑点？

Mica Term 本身就是专业 SSH 终端工具，因此在架构上同时支持 **「HTTPS + 个人访问令牌（PAT / API Token）」** 与 **「SSH + 私钥（Deploy Key / 账户 SSH 公钥）」** 两种方式，且**无需新增切换开关——直接由用户填写的仓库地址自动唯一决定**（`https://...` 走令牌，`git@...` 或 `ssh://...` 走 SSH 私钥，杜绝配置项互相打架）。

经 AGY × Codex 逐一核查官方文档与接口规范，以下 **5 个真实平台差异与工程死锁陷阱** 必须在设计阶段前置化解：

| 编号 | 平台 / 场景 | 真实坑点与隐藏限制 | 架构级解决方案 |
| :---: | :--- | :--- | :--- |
| **G1** | **SSH 同步密钥引用死锁（鸡生蛋问题）** | 若 Git SSH 同步直接引用「身份与密钥库（`KeychainEntry`）」里的密钥 ID：新设备首次配对时还没拉下云端数据，密钥库是空的；或者回滚历史快照删掉了该密钥，同步通道当场自锁瘫痪！ | **严格物理隔离**：同步专用的 SSH 私钥 PEM 与口令直接加密保存在本机专属凭据槽 `sync/backend_credentials`（[credentials.rs](file:///home/wwwroot/mica-term-gpui/src/domain/credentials.rs#L35)），绝不耦合被同步的业务密钥库；并在同步设置页提供**「一键生成同步专用 Ed25519 密钥并复制公钥」**快捷入口（复用 [keys.rs](file:///home/wwwroot/mica-term-gpui/src/ssh/keys.rs#L71) 原语，不污染业务密钥库）。 |
| **G2** | **Gitee（码云）的两大特殊规则** | 1. **Gitee 的仓库「部署公钥（Deploy Key）」官方仅支持只读（Pull），不支持推送（Push）**！若引导用户配 Gitee 部署公钥会导致推送永远报权限拒绝；<br>2. Gitee 的 HTTPS Git Basic 鉴权不能像 GitHub 那样省略用户名，且用户名必须填**个人空间地址（`login`）**而非中文昵称。 | 1. 选择 `Gitee` 预设时，默认引导最稳妥的 **HTTPS + 私人令牌（`projects` 权限）**，必填个人空间地址名；若用户填入 `git@gitee.com:...`，界面明确提示需将公钥添加至 Gitee「个人设置 $\rightarrow$ SSH 公钥」而非只读仓库部署公钥；<br>2. 调用 Gitee API 校验私有性时使用 `Authorization: Bearer <token>` 请求头，避免把令牌拼进 URL 查询串留痕。 |
| **G3** | **GitLab 的权限拆分与多层子群组** | 1. GitLab 的 `write_repository` 令牌权限只允许 Git 拉取/推送，**不包含 REST API 读取权限**，若不勾 `read_api` 调 `/api/v4/projects/:id` 会报 `403 insufficient_scope`；<br>2. GitLab 支持无限层子群组 `group/sub1/sub2/repo`，API 路径必须整段单次百分号编码为 `group%2Fsub1%2Fsub2%2Frepo`；且缺少 `.git` 后缀时网页路由易 `302` 跳登录页。 | 1. UI 明确提示 GitLab 访问令牌勾选 **`read_api` + `write_repository`**，遇到 `insufficient_scope` 给出精确中文指引；<br>2. 单一 URL 归一化器保留完整子群组大小写，克隆端点统一规范化 `.git` 后缀，API 项目标识对完整相对路径执行单次编码。 |
| **G4** | **GitHub 的 `User-Agent` 硬门禁与最小权限令牌** | GitHub REST API 对缺失 `User-Agent` 头的请求直接返回 `403 Forbidden`（现有 [http_client.rs](file:///home/wwwroot/mica-term-gpui/src/sync/http_client.rs#L73) 默认未附带 `User-Agent`）；且传统 Classic PAT `repo` 权限过大（可读写账号下全部仓库）。 | 1. Git 与 Forge API 请求统一注入标准 `User-Agent: mica-term-gpui/0.2`；<br>2. 优先引导用户创建 GitHub **Fine-grained PAT（细粒度令牌）**，仅授权**单个同步私有仓库**的 `Contents: Read and write`（及自动默认的 `Metadata: Read-only`），HTTPS 用户名留空时自动补全 `x-access-token`。 |
| **G5** | **后台自动同步时的 SSH 主机指纹确认（`KnownHostsStore`）** | 终端交互会话首次连陌生 SSH 主机会弹模态框确认指纹（[client.rs](file:///home/wwwroot/mica-term-gpui/src/ssh/client.rs#L97-L118)）；但后台定时同步没有前台操作上下文，既不能卡死等待，更不能静默无条件信任陌生指纹或覆盖并发写入。 | 1. 用户在前台点击「测试连接」或「保存并开启云同步」遇到未知指纹时，复用现有指纹确认弹窗（[workspace.rs](file:///home/wwwroot/mica-term-gpui/src/ui/workspace.rs#L4646)）交由用户显式信任后落盘；<br>2. 后台静默同步遇到 `Unknown` 立即返回明确提示引导打开设置确认，遇到 `Changed`（指纹篡改）在前后台均**无条件硬阻断报警**；同时加固 [known_hosts.rs](file:///home/wwwroot/mica-term-gpui/src/ssh/known_hosts.rs#L66) 首次写入锁避免并发互覆。 |

---

## 四、核心疑问 4：为什么必须强制要求「私有仓库」，且私有仓库下为什么「依然必须要求加密主密码」？

您的安全直觉完全符合密码学纵深防御（Defense-in-Depth）黄金准则：**「强制私有仓库」与「强制端到端加密主密码」缺一不可，二者防御的是完全不同维度的威胁**。

### 4.1 为什么必须强制校验并拦截非私有仓库（Public / Internal）？
1. **阻断无速率限制的离线暴力穷举**：如果仓库是 **Public（公开）**，全网爬虫和任何人都能免密克隆走 `manifest.json`（含盐值）与 `.mica.enc` 快照，在本地用多卡 GPU 集群对您的同步主密码进行每秒数万次的**无限离线字典攻击**，没有任何平台登录限流能拦住。
2. **阻断企业内部越权克隆（`Internal` 陷阱）**：在公司自建 GitLab 或企业版 GitHub/Gitee 中，除了 `private` 和 `public`，还有一种 **`internal`（内部公开）** 级别——意味着**全公司所有员工账号都能读取并克隆该仓库**！把个人 SSH 资产库放到公司 `internal` 仓库极其危险，必须同样硬性拦截，**只允许 `private`（私有）**。
3. **防中途手滑改公开**：不仅在首次配对和测试连接时校验，**在每一次向远端推送新快照之前（含日常推送、修改主密码、快照回滚推送）都必须在发送任何 Pack 数据前先校验私有状态**——一旦发现仓库在网页端被误改成了公开，**立即熔断拒绝上传（0 字节泄漏）**！

### 4.2 既然已经是私有仓库了，为什么还必须像 WebDAV 一样强制设置「同步加密主密码」？
1. **平台零信任（防云端与自建管理员明文窥探）**：「私有仓库」只防外部游客，**不防平台自身**。在自建 GitLab / Gitea 上，公司运维 root 管理员可以直接在服务器磁盘打开裸仓库读取所有 Blob；在公有平台上，后台存储、备份与合规扫描同样能读取未加密文件。不加密就等于把所有生产服务器 root 私钥明文交给了第三方。
2. **凭据泄露爆炸半径隔离（Token / SSH Key 丢了 ≠ 服务器沦陷）**：Git 访问令牌（PAT）或同步 SSH 私钥必须可逆保存在本机以便后台自动同步，一旦因为电脑木马、误传日志或第三方平台安全事件泄露，攻击者就能克隆整个私有仓库。**有了独立的同步加密主密码（`Argon2id + XChaCha20-Poly1305`），攻击者克隆下来的只是一堆无法解密的乱码文件**。
3. **Git 历史不可擦除特性要求全生命周期密文落地**：与 WebDAV 删除文件不同，Git 的每次提交都会留在远端历史对象库中（直至服务端触发历史重写与 GC）。哪怕未来某一天您不小心在网页上把私有仓库误点成了 Public 10 秒钟被爬虫抓走历史提交，只要全程受强加密主密码保护，历史快照中的私钥依然安全无虞；同时密文二进制包也彻底避免了触发 GitHub / GitLab 的明文私钥扫描（Secret Scanning）封禁告警。
4. **100% 复用单一密码学底座**：与现有 WebDAV / S3 共用完全一致的 `MICASYNC\x01` 封包、主密码派生缓存（`sync/vault_key/<vault_id>`）与一键修改主密码机制，零降级特例、零心智负担。
