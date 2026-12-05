# Yania 技术架构设计文档（`architecture.md`）

> 状态：Draft v1（待架构深度审查与编码授权）  
> 项目路径：`/Users/andy/Project/yania`（单 Crate、单二进制纯 Rust 原生应用）  
> 目标平台：**macOS**（AppKit 原生 API）与 **Windows**（Win32 原生 API）  
> 核心定位：极轻量、离线可用的原生 Markdown 知识库桌面应用 + 本机回环 MCP 服务（内置 Bot 授权与 OAuth 2.1）。**零 Web 页面、零 WebView、零多用户体系。**

---

## 1. 产品定位与核心原则

### 1.1 设计目标
1. **100% 系统原生 Desktop 体验**：纯 Rust 直接调用操作系统原生 UI API（macOS AppKit / Windows Win32），不引入 Electron、Tauri、WebView、浏览器前端或重型自绘 UI 框架；天然获得原生中英文 IME、系统字体渲染、原生滚动/快捷键/剪贴板与深浅色主题，单二进制分发。
2. **极简本机权限模型（无多用户负担）**：
   - 人类用户在原生桌面窗口内直接读写本地笔记并管理配置，**无登录、无密码、无 JWT、无 Cookie/CSRF**。
   - 权限控制仅面向连接本机 MCP 服务的 **AI Agent（Bot）**：支持可视化 **Allow / Deny 目录规则列表（拒绝永远优先，默认拒绝）**、静态 **SK** 与 **OAuth 2.1 原生一键授权**（Cursor / Claude Code 接入时直接弹出原生桌面确认窗）。
3. **高性能增量向量索引与混合检索**：本地 Markdown 文件经结构化分块与静态内置 ONNX Runtime 本地推理（或可选远端 Embedding）持久化到嵌入式 **LanceDB**；支持实时监听、Chunk 级 Diff 向量复用、向量/BM25/RRF 混合检索与规模自适应 ANN 索引。
4. **严格单一职责与极简依赖**：单 Crate 清晰分模块；核心业务与原生 UI 经明确的状态机与异步事件通道彻底解耦。

### 1.2 明确不做的事情（Scope 边界）
- ❌ 不提供内置 Web 编辑器（`/ui`）或任意 HTML/CSS/JS 前端（OAuth `/oauth/authorize` 仅返回极简 20 行纯静态等待页以完成浏览器回调重定向，所有确认交互均在原生桌面弹窗中完成）。
- ❌ 不提供多用户系统、用户名密码登录、JWT 或远端公网部署（服务器版已独立封存于 `/Users/andy/Project/yania-server`）。
- ❌ HTTP 监听严格禁止绑定非回环地址（仅允许 `127.0.0.1` / `::1`）。

---

## 2. 总体系统架构与线程模型

原生操作系统 UI 要求所有窗口/控件操作必须在 **OS 主线程（Main Thread）** 执行，而索引、磁盘监听、ONNX 推理、LanceDB 检索与 HTTP MCP 服务均为异步/耗时任务。系统严格分为 **OS 主线程** 与 **后台 Tokio 运行时** 两层：

```text
+=======================================================================+
|                      OS Main Thread (Native UI)                       |
|  macOS: AppKit (NSApplication / NSWindow / NSOutlineView / NSTextView)|
|  Windows: Win32 (MsgLoop / SysTreeView32 / RICHEDIT50W / Dialogs)     |
|                                                                       |
|  - 目录树与右键/拖拽  - Markdown 编辑 & 原生富文本预览  - 语义搜索     |
|  - Bot & MCP 权限中心 - 原生 OAuth 2.1 授权确认弹窗     - 设置/目录选择 |
+====================+====================================^=============+
                     | UiCommand (mpsc, 非阻塞)            | UiEvent 队列 +
                     v                                    | OS 主线程唤醒原语
+=======================================================================+
|                  Background Tokio Multi-Thread Runtime                |
|                                                                       |
|  [ AppController ] -----> [ LocalDao / YaniaDao ] <-----+             |
|        |                     |           |              |             |
|        |                     v           v              |             |
|        |              [ FileSystem ] [ WikiCatalog ]    |             |
|        |                     |        (SQLite)          |             |
|        |                     v                          |             |
|        |              [ IndexerActor (单写协程) ]        |             |
|        |                Chunk Diff + Embedded ORT       |             |
|        |                     |                          |             |
|        |                     v                          |             |
|        |              [ Embedded LanceDB ]              |             |
|        |                                                |             |
|        +---> [ BotAuthService (bot_auth.db, SQLite) ] <-+             |
|                   Allow/Deny PolicyEngine + SK + OAuth 2.1            |
|                                   ^                                   |
|                                   |                                   |
|        [ Loopback MCP & OAuth HTTP Server (hyper, 127.0.0.1:3920) ]   |
|          /mcp (7 tools, Bearer Auth + Session Binding)                |
|          /health  /.well-known/oauth-*  /oauth/*                      |
+=======================================================================+
```

### 关键架构约束
1. **OS 主线程零阻塞**：主线程绝不执行文件 I/O、SQLite 事务、LanceDB 查询或 ONNX 推理；所有耗时操作经 `UiCommand` 发送至后台 Tokio 协程，结果写入线程安全事件队列并通过平台原生机制唤醒主线程：
   - macOS：`dispatch_async_f` / `MainThreadMarker` 投递到 `dispatch_get_main_queue()`；
   - Windows：`PostMessageW(main_hwnd, WM_APP_UI_WAKE, 0, 0)`。
2. **同进程零自鉴权开销**：原生 GUI 通过 `AppController` 直接调用 `LocalDao` 与 `BotAuthService`，不走 HTTP，不需要任何 Token 或登录态。
3. **人写与索引单链路**：编辑器保存文档只调用 `LocalDao::write_by_id` / `FileSystem::write_text` 落盘，随后由文件系统 Watcher 捕获事件增量重建向量，结构上消除双写不一致。

---

## 3. 技术栈选型与目录规划（单 Crate）

> Toolchain：Rust Edition 2024，`rustc >= 1.94`。二进制名：`yania`。

### 3.1 依赖清单（最小化原则）

| 能力域 | 选型 Crate | 说明 |
| :--- | :--- | :--- |
| 异步运行时 | `tokio` (`rt-multi-thread`, `macros`, `sync`, `fs`, `signal`, `io-std`, `time`), `futures`, `async-trait`, `tokio-util` | 后台索引、文件监听、MCP HTTP 与异步命令调度 |
| 向量数据库 | `lancedb` (`0.41`, `default-features = false`), `arrow-array`, `arrow-schema` | 嵌入式向量与 FTS 存储，免独立数据库进程 |
| 关系元数据 | `rusqlite` (`0.32`, `bundled`) | 支撑 `wiki_catalog.db`（目录树排序）与 `bot_auth.db`（Bot/ACL/SK/OAuth） |
| 本地 Embedding | `fastembed` (`7.8`, 默认 feature `local-embedder`) | 静态嵌入 ONNX Runtime（禁用动态加载与图像模型） |
| 远端 Embedding | `reqwest` (`0.13`, 可选 feature `remote-embedder`) | 可选 OpenAI 兼容 `/v1/embeddings`（关闭本地 ONNX 时消除模型内存） |
| MCP 与回环 HTTP | `rmcp` (`3.11`), `schemars`, `hyper`, `hyper-util`, `http-body-util`, `http`, `bytes`, `tower-service` | 不引入 axum，直接用 hyper 托管 `StreamableHttpService` 与 OAuth 端点 |
| 文件与 Markdown | `notify-debouncer-full`, `ignore`, `pulldown-cmark`, `blake3` | 跨平台监听防抖、目录遍历、CommonMark AST 分块与预览 IR |
| 极简密码学 | `sha2`, `base64`, `subtle`, `getrandom` | 仅用于 SK/OAuth Token 的 CSPRNG 生成、SHA-256 存储哈希、PKCE `S256` 与常量时间比对（**不引入 `argon2`/`hmac`/JWT 库**） |
| macOS 原生 UI | `objc2`, `objc2-foundation`, `objc2-app-kit`, `block2`（仅 `target_os = "macos"`） | 直接调用 Cocoa / AppKit 原生窗口与控件 |
| Windows 原生 UI | `windows`（仅 `target_os = "windows"`，按需开启 Win32 UI/Controls/RichEdit/Gdi/Dwm/Shell/HiDpi/Com/DataExchange） | 直接调用 Win32 原生窗口、TreeView、RichEdit、Dialog 与 DWM Dark Mode |
| 配置与日志 | `clap`, `serde`, `serde_json`, `toml`, `thiserror`, `tracing`, `tracing-subscriber`, `dirs` | `deny_unknown_fields` 配置校验；日志强制输出 `stderr` |

### 3.2 单 Crate 目录结构

```text
yania/
├── Cargo.toml
├── build.rs                   # macOS: 链接 libclang_rt.osx.a；Windows: 嵌入 DPI v2 + ComCtl32 v6 manifest
├── architecture.md            # 本文档
├── CLAUDE.md                  # 工程规范与开发红线
├── RUN.md                     # macOS & Windows 编译/运行/测试/打包手册
├── config.example.toml
└── src/
    ├── main.rs                # 无子命令启原生 Desktop GUI；子命令支持 serve/index/search/bench
    ├── lib.rs
    ├── config.rs              # 配置结构、TOML 加载（deny_unknown_fields）、优先级分层
    ├── error.rs               # 统一错误类型（含 RateLimited / Forbidden / Unauthorized）
    ├── fs/
    │   ├── mod.rs             # FileSystem trait、跨平台 normalize_rel_path、Windows 保留名过滤
    │   └── local.rs           # LocalFileSystem（macOS + Windows canonicalize/UNC 沙箱 + Watcher）
    ├── catalog.rs             # SQLite wiki_catalog.db（延迟 ID、Group 同名首页、拖拽排序/移动）
    ├── chunker.rs             # pulldown-cmark 标题感知分块与行号映射
    ├── embedder/
    │   ├── mod.rs             # Embedder trait
    │   ├── local.rs           # fastembed 静态嵌入 ORT
    │   └── remote.rs          # 可选远端 HTTP Embedding
    ├── store/
    │   ├── mod.rs             # LanceDB 初始化、Schema、SQL 转义与字节区间谓词
    │   ├── repo.rs            # Vector/FTS/Hybrid 检索（支持 Allow AND NOT Deny 前置过滤）
    │   └── optimize.rs        # 自动 Compaction 与规模自适应 ANN 索引
    ├── indexer/
    │   ├── mod.rs             # 先 Watch 后扫描对账（Zero Startup Gap）
    │   ├── scanner.rs         # Fast-Path (mtime+size) + Blake3 内容校验
    │   └── worker.rs          # Single-Writer Actor、微批合并、Chunk Diff 向量复用
    ├── dao.rs                 # YaniaDao trait、LocalDao、AuthorizedDao（单层 Bot ACL 装饰器）
    ├── auth/
    │   ├── mod.rs             # BotAuthService 门面、Principal、热缓存与 OAuth Consent 事件通知
    │   ├── store.rs           # bot_auth.db（WAL、Unix 0600、bots/keys/acl/oauth/audit DDL）
    │   ├── crypto.rs          # CSPRNG、SK/Token 生成、SHA-256、PKCE S256、常量时间比对
    │   ├── policy.rs          # Allow/Deny（拒绝永远优先）、精确防误杀 SQL 谓词、目录树裁剪
    │   ├── oauth.rs           # Discovery、DCR、Authorize（PendingConsent 原子状态机）、Token 轮换、Revoke
    │   └── rate_limit.rs      # 内存滑动窗口限流器（OAuth register/token 防刷）
    ├── mcp/
    │   ├── mod.rs             # stdio 传输（默认本机超管，支持 --as-bot <bot_id>）
    │   ├── http.rs            # hyper 仅回环 HTTP 服务（/mcp + /health + /.well-known/* + /oauth/*）
    │   └── tools.rs           # 7 个 MCP Tools（含 write_markdown / delete_markdown）
    ├── bench.rs               # 离线确定性合成语料基准测试
    └── ui/
        ├── mod.rs             # UiCommand、UiEvent、UiHandle、MarkdownDoc 富文本 IR 渲染器
        ├── controller.rs      # 后台 AppController（桥接 UI 命令与 DAO/BotAuth/MCP 生命周期）
        ├── macos/             # #[cfg(target_os = "macos")] AppKit 原生实现
        │   ├── mod.rs         # NSApplication 启动、主线程唤醒桥、主窗口与 NSSplitView
        │   ├── sidebar.rs     # NSOutlineView 目录树（Group 首页、右键菜单、拖拽排序/移动）
        │   ├── editor.rs      # NSTextView 编辑 + NSAttributedString 原生预览 + 工具栏/搜索
        │   ├── bot_window.rs  # Bot & MCP 权限中心窗口（Allow/Deny 规则表、SK、OAuth 令牌）
        │   ├── consent.rs     # 原生 OAuth 2.1 授权确认弹窗（置顶唤醒）
        │   └── settings.rs    # 原生设置面板与 NSOpenPanel 目录选择
        └── windows/           # #[cfg(target_os = "windows")] Win32 原生实现
            ├── mod.rs         # 消息循环、WM_APP_UI_WAKE、主窗口、DPI v2 与 DWM Dark Mode
            ├── sidebar.rs     # SysTreeView32 目录树（右键菜单、拖拽移动/排序）
            ├── editor.rs      # Msftedit RICHEDIT50W 编辑 + RTF 原生预览 + 工具栏/搜索
            ├── bot_dialog.rs  # Bot & MCP 管理窗口（ListView + Allow/Deny 规则 + SK/OAuth）
            ├── consent.rs     # 原生 OAuth 2.1 授权确认对话框（SetForegroundWindow 置顶）
            └── settings.rs    # 设置对话框与 IFileOpenDialog 目录选择
```

---

## 4. 跨平台文件系统与增量索引引擎（macOS + Windows）

### 4.1 跨平台路径归一化与沙箱安全（重点补强 Windows）
`normalize_rel_path` 与 `LocalFileSystem` 必须同时通过 macOS 与 Windows 的路径安全约束：
1. **统一 POSIX 相对路径**：入参中的 `\` 归一化前校验合法性，拒绝以 `/`、`\` 开头、含驱动器盘符（如 `C:`、`c:/`）、含 UNC 前缀（`\\server\share`）、含 `..`、`.`、空段或 NUL 字节。
2. **Windows 保留设备名拒绝**：跨平台统一拒绝任意路径段（去扩展名后大小写不敏感）为 `CON`、`PRN`、`AUX`、`NUL`、`COM1`..`COM9`、`LPT1`..`LPT9`（例如 `docs/CON.md`、`nul.markdown` 一律拒绝），确保笔记库在 macOS 与 Windows 间同步零异常。
3. **Windows `\\?\` UNC 前缀剥离**：Windows 上 `std::fs::canonicalize()` 会返回 `\\?\C:\...` 扩展路径；`LocalFileSystem` 统一使用辅助函数规范化比较 `root` 与目标路径的 canonical 前缀，防止沙箱误判或逃逸。
4. **隐藏文件与编辑器临时文件拒绝写入**：沿用 Scanner `hidden(true)` 一致性约束，拒绝 `.` 开头任意路径段及 `*.swp`、`*~`、`.#*`、`#*#` 写入；同时允许 `.gitignore`/`.yaniaignore` 显式忽略路径的写入。
5. **写入祖先校验**：新建文件时校验最深已存在祖先目录位于 `canonical(root)` 内，写入后复查最终路径防符号链接逃逸。

### 4.2 数据目录与索引引擎
- **数据目录策略**：默认位于 `<data_local_dir>/yania/<blake3(canonical_root)[..16]>/`（macOS：`~/Library/Application Support/yania/...`，Windows：`%LOCALAPPDATA%\yania\...`），同级存放：
  - `lancedb/`（向量与 FTS 分块表 `md_chunks`）
  - `wiki_catalog.db`（SQLite 目录树与排序）
  - `bot_auth.db`（SQLite Bot/ACL/SK/OAuth 授权数据，Unix `0600`）
- **应用全局配置**：`<config_dir>/yania/config.toml`（保存最近打开的笔记根目录、MCP 端口与自动启动开关、Embedding 配置、界面主题与分屏模式）。
- **索引引擎与检索铁律**：
  - 启动顺序固定：先启 `FileSystem::watch()` → 加载 LanceDB Manifest → 全量对账（`mtime+size` Fast-Path + `blake3`）→ 消费运行时合并队列。
  - Chunk 级 Diff 向量复用 + 重命名短时 `RecentVectorCache` 零推理复用。
  - `IndexerActor` 单写微批提交、自动 `optimize` 与规模自适应 ANN（< 10,000 行精确扫描；跨阈值建 `IVF_PQ`/`HNSW_SQ`，严格遵循 Lance `num_bits ∈ {4,8}`、动态 `sample_rate`、重启识别索引并开启 `refine_factor(5)`、显式投影 `_distance`/`_score` 避免废弃警告）。

---

## 5. 纯 Desktop 单层 Bot 授权与 OAuth 2.1 设计（`bot_auth.db`）

### 5.1 身份主体（极简无用户层）
```rust
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Principal {
    /// 原生 GUI 进程内调用，或 stdio 未指定 --as-bot 时的本机身份（拥有完整权限）
    LocalOwner,
    /// 通过静态 SK 或 OAuth 2.1 Access Token 访问 MCP 的受控 Bot
    Bot {
        bot_id: i64,
        name: String,
        credential: BotCredentialKind,
    },
}
```
- **无多用户、无权限天花板嵌套**：`LocalOwner` 短路放行一切；`Principal::Bot` 仅受该 Bot 自身的 Allow/Deny 规则列表约束，清晰直观。

### 5.2 Allow / Deny 规则列表（拒绝永远优先，默认拒绝）
```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Effect { Allow, Deny }

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AclRule {
    pub effect: Effect,
    pub scope: ScopeType, // All | Group(String) | File(String)
    pub can_read: bool,
    pub can_write: bool,
    pub can_delete: bool,
}
```
- **匹配语义**：
  - `All`（`""`）：全库所有合法 `.md`/`.markdown` 文件。
  - `Group(g)`（严禁带 `.md` 后缀）：匹配同名首页 `g.md` / `g.markdown`（扩展名大小写不敏感）+ `g/**` 全部子文件（不匹配兄弟前缀 `g-old.md` / `g2/a.md`）。
  - `File(p)`：精确匹配单个 `.md`/`.markdown` 文件。
- **单动作判定公式（绝对无歧义）**：
  1. 命中任意 `r.effect == Deny && r.matches(target) && r.covers(action)` → **直接拒绝（`false`）**；
  2. 否则命中任意 `r.effect == Allow && r.matches(target) && r.covers(action)` → **允许（`true`）**；
  3. 否则 → **默认拒绝（`false`）**。
- **LanceDB 检索前置谓词（精确防误杀）**：
  - 无可读 `Allow` 或存在 `Deny All (can_read)` → 短路 `deny_all = true`，直接返回空结果。
  - 组合 `[allow_sql] AND [NOT (deny_sql)]`：
    - `allow_sql` 中 `Group(g)` 用 `((rel_path >= '<g>.' AND rel_path < '<g>/') OR (rel_path >= '<g>/' AND rel_path < '<g>0'))`；
    - **`deny_sql` 中 `Group(g)` 必须精确匹配首页扩展名** `(rel_path = '<g>.md' OR rel_path = '<g>.markdown' OR (rel_path >= '<g>/' AND rel_path < '<g>0'))`，绝不用宽范围 `[g., g/)` 避免 `NOT (...)` 误杀 `g.v2.md`；非常规大小写扩展名（如 `.MD`）由后置内存 `PolicyEngine::can_read` 兜底拒绝。
- **固化修复的 3 项规则体验细节**：
  1. 原生 UI 点击添加 **「拒绝」** 规则时，默认**全勾 `读 + 写 + 删`**（避免漏勾写/删导致可越权写入）；添加 **「允许」** 规则默认勾 `读`。
  2. OAuth 授权确认窗选择 **「绑定已有 Bot」** 时，**自动加载并回显该 Bot 现有规则列表**，用户在其上微调或直接确认均不会误清空原规则。
  3. 规则目标既支持从当前目录树下拉选择，也支持**手动输入空目录/未来目录路径**（提交前自动校验合法性）。
- **页面移动联动**：在原生 GUI 中拖拽移动/重命名文件或 Group 后，自动同步迁移 `acl_rules` 中精确匹配的 `File` 与 `Group` 路径并刷新内存缓存。

### 5.3 静态 SK 与 OAuth 2.1 原生一键授权
1. **静态 SK**：
   - 格式：`yania_sk_<8位base62前缀>_<32字节Base64URL>`；`bot_auth.db` 仅存 `key_prefix` 与 `SHA-256(full_key)`。
   - 创建时在原生弹窗中展示一次性明文 + 一键复制到系统剪贴板；支持随时单条吊销或禁用整个 Bot 即刻失效。
2. **OAuth 2.1（Authorization Code + 强制 PKCE `S256` + Discovery + DCR + Revoke）**：
   - 符合 MCP Authorization Spec：本机回环 `http://127.0.0.1:<port>` 属于 OAuth 2.1 免 HTTPS 例外。
   - **`redirect_uri` 强校验**：禁止 `@`（userinfo）、`#`、`*`；仅允许 `http://127.0.0.1[:port]/...`、`http://[::1][:port]/...`、`http://localhost[:port]/...` 或 `https://...`，端口严格校验合法 `u16`。
   - **原生弹窗一键授权闭环**：
     1. Cursor / Claude Code 访问 `/mcp` 无 Token → 返回 `401` + `WWW-Authenticate: Bearer realm="yania", resource_metadata="http://127.0.0.1:<port>/.well-known/oauth-protected-resource"`；
     2. 客户端自动拉取 `/.well-known/oauth-protected-resource` 与 `/.well-known/oauth-authorization-server`，调 `POST /oauth/register`（DCR，带限流与上限 128）；
     3. 客户端弹起系统浏览器访问 `GET /oauth/authorize?...&code_challenge=...&code_challenge_method=S256`；
     4. 服务端注册 5 分钟有效 `PendingConsent`（状态机 `Pending -> Resolving -> Resolved | Denied`，原子抢占防并发重入），向主线程发送 `UiEvent::OAuthConsentRequested` **立即唤醒并置顶原生授权确认窗口**；浏览器显示极简等待提示并轮询 `GET /oauth/authorize/status?consent_id=...`；
     5. 用户在原生窗口中选择「新建 Bot」或「已有 Bot（自动回显已有规则）」、编辑 Allow/Deny 规则并点击「同意授权」或「拒绝」；
     6. 浏览器等待页立即收到 `redirect_url` 并跳转，客户端凭一次性 60 秒 `code` + `code_verifier` 调 `POST /oauth/token` 换取 `yania_at_*`（15m）+ `yania_rt_*`（30d，刷新轮换 + 重用检测吊销整族）；支持 `POST /oauth/revoke`（RFC 7009）。
     - 若以无头 CLI（`yania serve` 无 GUI）运行，`GET /oauth/authorize` 返回明确提示引导开启桌面窗口或使用静态 SK。

### 5.4 SQLite `bot_auth.db` Schema

WAL 模式、`synchronous = FULL`、`foreign_keys = ON`、`busy_timeout = 5000`，Unix 下 `chmod 0600`：

```sql
CREATE TABLE IF NOT EXISTS system_meta (
    key         TEXT PRIMARY KEY,
    value       BLOB NOT NULL,
    updated_at  INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS bots (
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    name        TEXT NOT NULL,
    description TEXT NOT NULL DEFAULT '',
    disabled    INTEGER NOT NULL DEFAULT 0 CHECK (disabled IN (0, 1)),
    created_at  INTEGER NOT NULL,
    updated_at  INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS bot_secret_keys (
    id           INTEGER PRIMARY KEY AUTOINCREMENT,
    bot_id       INTEGER NOT NULL REFERENCES bots(id) ON DELETE CASCADE,
    name         TEXT NOT NULL,
    key_prefix   TEXT NOT NULL,
    key_hash     BLOB NOT NULL UNIQUE,
    expires_at   INTEGER,
    revoked_at   INTEGER,
    last_used_at INTEGER,
    created_at   INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_bot_sk_bot ON bot_secret_keys(bot_id);

CREATE TABLE IF NOT EXISTS acl_rules (
    id           INTEGER PRIMARY KEY AUTOINCREMENT,
    bot_id       INTEGER NOT NULL REFERENCES bots(id) ON DELETE CASCADE,
    effect       TEXT NOT NULL DEFAULT 'allow' CHECK (effect IN ('allow', 'deny')),
    scope_type   TEXT NOT NULL CHECK (scope_type IN ('all', 'group', 'file')),
    scope_path   TEXT NOT NULL,
    can_read     INTEGER NOT NULL DEFAULT 0 CHECK (can_read IN (0, 1)),
    can_write    INTEGER NOT NULL DEFAULT 0 CHECK (can_write IN (0, 1)),
    can_delete   INTEGER NOT NULL DEFAULT 0 CHECK (can_delete IN (0, 1)),
    created_at   INTEGER NOT NULL,
    UNIQUE(bot_id, effect, scope_type, scope_path)
);
CREATE INDEX IF NOT EXISTS idx_acl_bot ON acl_rules(bot_id);

CREATE TABLE IF NOT EXISTS oauth_clients (
    client_id                   TEXT PRIMARY KEY,
    client_name                 TEXT NOT NULL,
    redirect_uris_json          TEXT NOT NULL,
    grant_types_json            TEXT NOT NULL,
    token_endpoint_auth_method  TEXT NOT NULL DEFAULT 'none',
    created_at                  INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS oauth_auth_codes (
    code_hash              BLOB PRIMARY KEY,
    client_id              TEXT NOT NULL REFERENCES oauth_clients(client_id) ON DELETE CASCADE,
    bot_id                 INTEGER NOT NULL REFERENCES bots(id) ON DELETE CASCADE,
    family_id              TEXT NOT NULL,
    redirect_uri           TEXT NOT NULL,
    code_challenge         TEXT NOT NULL,
    code_challenge_method  TEXT NOT NULL CHECK (code_challenge_method = 'S256'),
    expires_at             INTEGER NOT NULL,
    used_at                INTEGER,
    created_at             INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS oauth_tokens (
    id                  INTEGER PRIMARY KEY AUTOINCREMENT,
    family_id           TEXT NOT NULL,
    bot_id              INTEGER NOT NULL REFERENCES bots(id) ON DELETE CASCADE,
    client_id           TEXT NOT NULL REFERENCES oauth_clients(client_id) ON DELETE CASCADE,
    access_token_hash   BLOB NOT NULL UNIQUE,
    refresh_token_hash  BLOB UNIQUE,
    access_expires_at   INTEGER NOT NULL,
    refresh_expires_at  INTEGER,
    refresh_used_at     INTEGER,
    revoked_at          INTEGER,
    last_used_at        INTEGER,
    created_at          INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_oauth_tokens_bot ON oauth_tokens(bot_id);
CREATE INDEX IF NOT EXISTS idx_oauth_tokens_family ON oauth_tokens(family_id);

CREATE TABLE IF NOT EXISTS audit_logs (
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    ts          INTEGER NOT NULL,
    actor_type  TEXT NOT NULL,
    actor_id    TEXT NOT NULL,
    action      TEXT NOT NULL,
    target      TEXT NOT NULL DEFAULT '',
    result      TEXT NOT NULL CHECK (result IN ('ok', 'denied', 'error'))
);
CREATE INDEX IF NOT EXISTS idx_audit_ts ON audit_logs(ts DESC);
```

---

## 6. 回环 MCP 服务、端点与 CLI 设计

### 6.1 启动与配置（`config.example.toml`）
```toml
# 默认打开的 Markdown 知识库目录（GUI 首次启动若未配置则弹出系统文件夹选择框）
# root = "~/Notes"

[mcp]
# App 启动时自动拉起回环 MCP + OAuth 2.1 服务
auto_start = true
# 仅允许回环地址（127.0.0.1 / ::1）；非回环配置直接报错拒绝启动
bind = "127.0.0.1:3920"
# 默认强鉴权（要求 Bot SK 或 OAuth 2.1 Access Token）；仅本地调试可显式关闭
require_auth = true
json_response = true
access_token_ttl_secs = 900
max_oauth_clients = 128

[embedder]
kind = "local"
model = "bge-small-zh-v1.5"
threads = 2

[chunking]
max_chars = 1200
overlap_chars = 150

[watch]
debounce_ms = 400

[index]
optimize_commit_threshold = 50
optimize_idle_secs = 300
vector_index_min_rows = 10000
vector_index_kind = "ivf_pq"
```

### 6.2 HTTP 端点清单（仅回环，零 `/ui` 与 `/api/*`）
| 方法与路径 | 说明 |
| :--- | :--- |
| `GET /health` | 存活探针，固定返回 `{"status":"ok"}` |
| `POST/GET/DELETE /mcp` | MCP Streamable HTTP；强制 Bearer（SK / OAuth Token），未认证返回 `401 + WWW-Authenticate`；`Mcp-Session-Id` 仅在成功响应返回新 ID 时绑定 `Principal::key()`，跨 Bot 复用返回 `403` |
| `GET /.well-known/oauth-protected-resource`（含 `/mcp` 后缀） | RFC 9728 受保护资源元数据 |
| `GET /.well-known/oauth-authorization-server` | RFC 8414 授权服务器元数据 |
| `POST /oauth/register` | RFC 7591 动态客户端注册（限流 + 数量上限） |
| `GET /oauth/authorize` + `GET /oauth/authorize/status` | 唤醒原生 GUI 授权确认弹窗 + 等待页轮询跳转 |
| `POST /oauth/token` | OAuth 2.1 `authorization_code`（PKCE `S256`）与 `refresh_token`（轮换 + 重用吊销整族），限流 `429 + Retry-After` |
| `POST /oauth/revoke` | RFC 7009 吊销令牌族 |

### 6.3 7 个 MCP Tools
| Tool | 权限要求 | 说明 |
| :--- | :--- | :--- |
| `search_markdown` | `Read`（下推 `Allow AND NOT Deny` SQL 谓词 + 内存二次复查） | 向量 / FTS / 混合检索 TopN |
| `read_markdown` | `Read` | 读取最新原文或行区间 |
| `write_markdown` | `Write` | 创建或覆写 `.md`/`.markdown`（复用沙箱校验，由 Watcher 自动增量建索引） |
| `delete_markdown` | `Delete` | 删除指定文档 |
| `list_indexed_files` | `Read` | 列出 Bot 可读的已索引文件 |
| `index_status` | 仅 `LocalOwner`（对 Bot 拒绝） | 索引队列与状态 |
| `trigger_reindex` | 仅 `LocalOwner`（对 Bot 拒绝） | 手动触发增量对账 |

### 6.4 CLI 子命令
- `yania [--config <FILE>] [--root <DIR>]`：默认启动原生 Desktop GUI。
- `yania serve [--config <FILE>] [--root <DIR>] [--transport http|stdio] [--bind 127.0.0.1:3920] [--as-bot <bot_id>]`：无头服务模式（`stdio` 严格保持 `stdout` 纯净，日志全部走 `stderr`）。
- `yania index` / `yania search` / `yania bench`：离线索引、命令行检索、隔离合成语料基准测试。

---

## 7. 跨平台原生 UI 规范（macOS AppKit & Windows Win32）

### 7.1 共享 UI 契约与 Markdown 富文本 IR（`src/ui/mod.rs`）
- **`UiCommand`**（UI → 后台）：`OpenWorkspace(PathBuf)`、`LoadTree`、`OpenPage(i64)`、`SavePage { id, content }`、`CreatePage { rel_path }`、`DeletePage(i64)`、`MoveNode(MoveRequest)`、`Search { query, mode }`、`ToggleMcpServer(bool)`、`UpdateMcpPort(u16)`、`LoadBots`、`CreateBot`、`UpdateBot`、`DeleteBot`、`SaveBotAcl`、`CreateBotKey`、`RevokeBotKey`、`RevokeBotToken`、`ResolveOAuthConsent { consent_id, decision, bot_choice, rules }`。
- **`UiEvent`**（后台 → UI）：`WorkspaceReady`、`TreeUpdated(Vec<CatalogTreeNode>)`、`PageLoaded(FileRecord)`、`PageSaved`、`SearchResults(Vec<SearchHit>)`、`McpStatusChanged(McpRuntimeStatus)`、`BotsLoaded`、`BotDetailLoaded`、`SecretKeyCreated { bot_id, plaintext }`、`OAuthConsentRequested(ConsentPromptData)`、`Toast { message, is_error }`。
- **`MarkdownDoc` 富文本 IR**：由 `pulldown-cmark` 解析生成跨平台结构化段落/行内样式（`Heading(1..=6)`、`Paragraph`、`CodeBlock`、`BlockQuote`、`ListItem`、`Bold`、`Italic`、`InlineCode`、`Link { text, url }`，自动过滤 `javascript:`/`vbscript:` 等危险协议），分别渲染为：
  - **macOS**：`NSAttributedString`（系统字体 + SF Mono 等宽代码块 + 语义系统色自适应 Dark/Light Mode），显示在只读 `NSTextView`；
  - **Windows**：标准 RTF 1.x（Segoe UI + Consolas 等宽代码块 + 跟随深浅色配色），写入只读 `RICHEDIT50W`。

### 7.2 界面结构与原生控件映射

| 界面模块 | 功能要点 | macOS AppKit 控件 | Windows Win32 控件 |
| :--- | :--- | :--- | :--- |
| 主窗口与分栏 | 左侧目录/搜索 + 右侧编辑/预览；分隔条命中区 ≥12pt、可见线 1pt，编辑/预览最小宽度 180pt，侧栏最小 180pt 且不超过窗口一半；单栏模式仅保留一个 arranged subview，不绘制分隔条，切回分栏恢复上次比例 | `NSWindow` + 自定义 `NSSplitView` 子类 + `NSSplitViewDelegate` | 顶层 `HWND` + 8px DPI 缩放分隔区 + 最小面板宽度 + DWM Dark Mode + Per-Monitor DPI v2 |
| 顶部工具栏 | 新建页面、搜索框、编辑/分屏/预览切换、保存（含未保存圆点）、MCP 状态徽标、「Bot & MCP」按钮、「设置」按钮；**不再提供“打开目录”**，知识库根目录只能从设置窗口切换 | 顶部栏 `NSView` + `NSSearchField` + `NSSegmentedControl` + `NSButton` | 顶部 ToolBar / Rebar 区域 + `EDIT` 搜索框 + 原生按钮与状态标签 |
| 目录树 | 展示 Group 与文件；名称统一去掉尾部 `.md`/`.markdown`，Group 不再加前缀、不再标记“首页”；点击打开；右键以实际点击节点为目标执行新建根页/子页/同名首页/删除；拖拽移动与排序 | `NSScrollView` + `NSOutlineView` + `NSMenu` | `SysTreeView32` (`TVS_HASLINES \| TVS_HASBUTTONS \| TVS_SHOWSELALWAYS`) + `TVM_HITTEST` + `TrackPopupMenu` |
| 搜索结果 | 输入关键词防抖检索，列表展示路径、标题路径与片段，点击直跳页面与行号 | `NSTableView`（覆盖侧栏列表区） | `SysListView32`（`LVS_REPORT`） |
| 编辑器与预览 | 纯文本编辑（`Cmd/Ctrl+S` 保存、未保存切换前原生确认弹窗）+ 分屏/预览切换 | `NSTextView`（编辑 + 只读 `NSAttributedString` 预览） | `Msftedit.dll` `RICHEDIT50W`（纯文本编辑 + 只读 RTF 预览） |
| Bot & MCP 权限中心 | MCP 地址一键复制与启停；Bot 列表；右侧两页签：①「目录权限 (ACL)」可视化 Allow/Deny 规则表（默认拒绝全勾 R/W/D，支持树下拉+手输路径）②「授权管理」上区 OAuth 2.1 授权令牌（客户端/过期时间/状态、撤销选中、刷新）与下区静态密钥 SK（名称/前缀/状态、一次性明文弹窗+复制、撤销选中），两区标题与说明明确分隔 | 独立 `NSWindow` + `NSTabView` + `NSTableView` + `NSPopUpButton` + `NSButton(checkbox)` | 独立模型窗口 + `SysTabControl32` + `SysListView32` + `COMBOBOX` + `BUTTON(BS_AUTOCHECKBOX)` |
| OAuth 2.1 授权确认窗 | 后台收到授权请求自动弹出并置顶（浮动层级/跨 Space/全屏辅助）；选择新建 Bot 或已有 Bot（自动回显已有规则）；可视化 Allow/Deny 规则表；同意/拒绝后窗口立即关闭并释放；点击红 X 等同拒绝并回传 `deny` | 浮动 `NSWindow` + `NSFloatingWindowLevel` + `activateIgnoringOtherApps(true)` + `orderFrontRegardless()` + `NSWindowDelegate` | `WS_EX_TOPMOST` + `SetWindowPos(HWND_TOPMOST)` + `SetForegroundWindow`；同意/拒绝/关闭均 `DestroyWindow` |
| 设置与目录选择 | 唯一的知识库根目录切换入口；修改 MCP 端口/自动启动、查看索引统计与手动重建索引 | `NSOpenPanel`（`canChooseDirectories = true`）+ 设置 `NSWindow` | `IFileOpenDialog`（`FOS_PICKFOLDERS`）+ 设置 Dialog |

### 7.3 跨平台验证与构建诚实原则
- 本机开发环境为 macOS arm64（`aarch64-apple-darwin`）：
  - macOS 全链路（引擎 + MCP + OAuth 2.1 + AppKit 原生窗口实机运行）均可在本机完整编译、自动化测试与实机核验。
  - Windows Win32 实现（`src/ui/windows/`）与 Windows 路径兼容逻辑将在本机完成跨平台单测与交叉类型检查（如 `x86_64-pc-windows-msvc`），其 Win32 GUI 实机交互与 `.exe` 最终链接在 `RUN.md` 中显式标注 `【需在 Windows 真机验证】`。
  - `build.rs`：macOS 下自动链接 `libclang_rt.osx.a`（解决 ONNX CoreML `@available` 符号）；Windows 下嵌入应用 Manifest（启用 Common Controls v6 现代视觉样式与 Per-Monitor DPI Awareness v2）。

---

## 8. 分阶段实施与验收计划（授权后交由 Claude Code 执行）

### Milestone 1：单 Crate 基础骨架、跨平台文件系统与增量索引引擎
- 初始化 `/Users/andy/Project/yania`（`Cargo.toml`、`build.rs`、`config.example.toml`、`src/fs`、`src/catalog.rs`、`src/chunker.rs`、`src/embedder`、`src/store`、`src/indexer`、`src/dao.rs`、`src/bench.rs`）。
- 重点落地 Windows 路径/UNC/保留名兼容逻辑及离线单测 + 增量索引/ANN 集成测试。

### Milestone 2：纯 Desktop 单层 Bot 授权、回环 MCP 与 OAuth 2.1
- 实现 `src/auth/*`（`bot_auth.db`、Allow/Deny 拒绝永远优先、精确防误杀 SQL 谓词、SK、OAuth 2.1 + `PendingConsent` 原子状态机 + 绑定已有 Bot 保留原规则）与 `src/mcp/*`（严格仅回环、7 工具、`Mcp-Session-Id` 绑定、`stdio --as-bot`）。
- 补齐端到端离线集成测试（覆盖 Allow/Deny 拒绝优先、防误杀 `g.v2.md`、`redirect_uri` `@` 防绕过、PKCE `S256`、Refresh 轮换与重放吊销、`429 + Retry-After`、并发 consent `409`、已有 Bot 规则保留）。

### Milestone 3：跨平台 UI 状态机 + macOS AppKit 原生桌面应用
- 实现 `src/ui/{mod,controller}.rs`、`MarkdownDoc` 富文本 IR 与 `src/ui/macos/*` 全部 AppKit 原生窗口、目录树、编辑器、富文本预览、实时搜索、Bot & MCP 权限中心、原生 OAuth 授权确认弹窗与设置/目录选择器。
- 实机编译运行 macOS 原生应用，逐项核验交互体验与 OAuth 弹窗闭环。

### Milestone 4：Windows Win32 原生实现 + 文档与交付验收
- 实现 `src/ui/windows/*`（Win32 主窗口、`SysTreeView32`、`RICHEDIT50W` + RTF 预览、Bot/ACL/SK/OAuth 原生窗口、OAuth 确认弹窗、设置与 `IFileOpenDialog`、DPI v2 与 DWM Dark Mode）。
- 完成 `CLAUDE.md` 与 `RUN.md`（含 macOS 与 Windows 原生构建、特性矩阵与打包指南），四特性组合零警告编译与全量离线测试通过后进入交付验收。

---

## 9. 应用内检查更新与一键重启升级规范

### 9.1 设计原则与依赖约束
- **零外部自动更新框架**：不引入 Sparkle / Squirrel / 第三方更新器 crate，也不引入新的外部依赖。
- **特性开关复用现有 `reqwest`**：在 `Cargo.toml` 新增 `update-check = ["dep:reqwest"]` 并纳入 `default = ["local-embedder", "update-check"]`；`--no-default-features` 保持 100% 离线纯净，调用检查更新时返回清晰提示“当前构建未启用更新检查”。
- **单一职责模块**：所有版本解析、GitHub Releases 查询、流式下载、SHA-256 校验与双平台重启替换逻辑均收归 `src/updater.rs`，不侵入引擎或 DAO。

### 9.2 版本源、安全校验与配置
- **查询端点**：`GET https://api.github.com/repos/{repo}/releases/latest`（默认 `repo = "v39lfy/yania"`，仅查询**正式版**，自动跳过 draft 与 prerelease）。
  - 请求头必带 `User-Agent: yania/{CARGO_PKG_VERSION}` 与 `Accept: application/vnd.github+json`；
  - 强超时保护：连接超时 5s、检查请求总超时 10s；下载流读取超时按块防卡死，支持 `CancellationToken` 随时取消；
  - 公开仓库匿名直拉；同时支持可选环境变量 `YANIA_GITHUB_TOKEN` 或配置 `[update].token` 作为只读 Bearer Token（方便私有仓库联调，公开后留空即可；日志严禁打印 Token）。
- **SemVer 比较**：手写极简 SemVer 比较器（零新增 crate），当前版本取编译期 `env!("CARGO_PKG_VERSION")`，解析 `v?MAJOR.MINOR.PATCH[-PRERELEASE]`，按数字比较主/次/修订号，且正式版严格大于同号预发布版；仅当远端版本严格大于当前版本时触发提醒。
- **下载域名白名单与重定向校验**：使用自定义 `reqwest::redirect::Policy`，每一跳必须为 `https://` 且 Host 属于 `github.com`、`objects.githubusercontent.com`、`release-assets.githubusercontent.com` 或 `api.github.com`（防任意域名劫持）。
- **强制 SHA-256 完整性校验**：
  - 按当前编译目标精准匹配资产：
    - `aarch64-apple-darwin` → `yania-{ver}-macos-arm64.dmg`（或以 `-macos-arm64.dmg` 结尾）
    - `x86_64-apple-darwin` → `yania-{ver}-macos-x86_64.dmg`（或以 `-macos-x86_64.dmg` 结尾）
    - `x86_64-pc-windows-msvc` → `yania-{ver}-windows-x86_64.msi`（或以 `-windows-x86_64.msi` 结尾）
  - 同步拉取同 Release 中的 `SHA256SUMS.txt` 并解析该文件对应的 64 位十六进制 SHA-256 摘要；
  - 流式下载到 `<cache_dir>/updates/<version>/<filename>.part` 并实时计算 `sha2::Sha256`，完成后以常量时间（`subtle::ConstantTimeEq`）比对摘要：
    - 校验通过 → 原子重命名为 `<filename>`（若本地已存在且校验通过则直接复用缓存，不重复下载）；
    - 校验失败或缺少 `SHA256SUMS.txt` 条目 → 立即删除 `.part` 并报错终止，绝不安装未校验文件。
- **配置持久化（`config.toml` `[update]` 段，保存时保留未知键）**：
  ```toml
  [update]
  auto_check = true
  repo = "v39lfy/yania"
  check_interval_hours = 24
  # ignored_version = ""
  # last_checked_at = 0
  ```

### 9.3 触发时机与极简原生交互
- **启动自动静默检查**：GUI 启动后延迟 3 秒在后台执行，遵守 `check_interval_hours`（默认 24 小时）冷却期；网络异常或限流时静默吞掉不弹红错；若命中 `ignored_version` 不弹窗。
- **手动检查入口**：
  - 菜单栏：macOS `Yania → 检查更新…` / Windows `帮助 → 检查更新…`；
  - 「设置」窗口：展示当前版本号（如 `v0.1.0`）、开关「启动时自动检查更新」（默认开）、「检查更新」按钮、内联状态/下载进度文字、下载中可「取消下载」、就绪后展示「立即重启并更新」按钮。
- **完整两段式原生提醒流**：
  1. **发现新版本弹窗**（展示当前版本 → 新版本、发布时间与精简更新说明）：
     - **「立即下载更新」**：后台流式下载并实时在状态栏/设置页显示进度（如 `正在下载 v0.2.0… 18.4 / 48.2 MB (38%)`）；
     - **「稍后提醒」**；
     - **「忽略此版本」**（写入 `[update].ignored_version`）。
  2. **下载并校验完成弹窗**（「新版本 vX.Y.Z 已下载并校验完成，重启即可完成更新」）：
     - **「立即重启并更新」**：启动独立后台更新助手并触发应用优雅退出（`UiCommand::Shutdown`，确保 SQLite / LanceDB / MCP 刷盘关闭）；
     - **「稍后手动重启」**（状态栏与设置页保留「重启并安装 vX.Y.Z」入口）。

### 9.4 双平台一键重启安装机制
- **macOS（`.dmg` → 替换 `.app` → 重启）**：
  - 通过 `std::env::current_exe()` 检测当前是否运行在 `<dir>/Yania.app/Contents/MacOS/yania`：
    - **`.app` 形态**：向 `<updates_dir>/apply-update.sh` 写入极简自清理脚本并以脱离进程方式启动（所有路径经 argv 传参，绝不拼接进脚本代码）：
      1. 等待原进程 PID 优雅退出（上限 30s）；
      2. `hdiutil attach "$dmg" -nobrowse -readonly -mountpoint "$mnt"` 挂载已校验 `.dmg`；
      3. 验证 `"$mnt/Yania.app/Contents/MacOS/yania"` 存在；
      4. `ditto "$mnt/Yania.app" "$target_app.new"` → 安全替换（旧包暂移 `$target_app.bak`、新包移入 `$target_app`、成功后删 `.bak`，异常自动回滚恢复 `.bak`），并尝试清除 `com.apple.quarantine`；
      5. `hdiutil detach "$mnt" -force`；
      6. `open "$target_app"` 启动新版本并清理临时脚本与 `.dmg`。
      - 若 `.app` 所在目录不可写（例如需要管理员权限），先提示并自动 `open "$dmg"` 回退到手动拖拽安装。
    - **裸二进制开发/调试形态（非 `.app`）**：无法自替换 bundle，直接 `open "$dmg"` 挂载镜像并友好提示用户将 `Yania.app` 拖入「应用程序」。
- **Windows（`.msi` → `msiexec` 覆盖升级 → 重启）**：
  - 写入 `<updates_dir>\apply-update.ps1` 并以 `CREATE_NO_WINDOW | DETACHED_PROCESS` 脱离启动（参数经命令行安全传递）：
    1. 等待原进程 PID 优雅退出（上限 30s）；
    2. 执行 `msiexec.exe /i "<msi>" /passive /norestart`（触发标准 UAC 提权并展示原生进度条，利用相同 `UpgradeCode` 的 `<MajorUpgrade>` 平滑覆盖 `C:\Program Files\Yania`，用户配置与知识库数据不受影响）；
    3. 安装成功（退出码 `0` 或 `3010`）后重新启动安装目录中的 `yania.exe`（优先原路径存在则用原路径，否则回退 `C:\Program Files\Yania\yania.exe`）；
    4. 清理临时脚本与已安装的 `.msi`。

### 9.5 发版防呆校验（`.github/workflows/release.yml`）
- 推送 `vX.Y.Z` Tag 触发 `release.yml` 时，自动校验 `Cargo.toml` 的 `[package].version` 与 Tag 去掉 `v` 前缀后的版本一致，不一致立即失败阻断发版，避免打包出内置版本号滞后的二进制导致更新死循环。
