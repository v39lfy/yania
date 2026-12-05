# CLAUDE.md — Yania

Yania is a **single-crate, single-binary native desktop** Markdown knowledge base with an embedded
incremental vector index and a **loopback-only** MCP server (built-in Bot ACLs, static secret keys,
and OAuth 2.1). It is not a web application: there is no WebView, no HTML/JS UI, no browser login,
no multi-user system, and no JWT/Cookie/CSRF/session-cookie stack.

Platforms: macOS (AppKit via `objc2`) and Windows (Win32 via the `windows` crate). The current
development machine is macOS arm64; the Win32 GUI is type-checked but **has not been run on real
Windows** (see `RUN.md`).

## Build and test

```bash
cargo build                       # native GUI + CLI (default: local-embedder)
cargo test                        # offline test suite (first local-model run may download files)
cargo test --no-default-features  # fully offline: no ONNX, no network, no model download
cargo fmt --all -- --check
cargo clippy --all-targets
```

Feature matrix (all four combinations must compile with zero warnings):

| Command | Embedder |
| --- | --- |
| `cargo check --all-targets` | local ONNX (`fastembed`, default) |
| `cargo check --all-targets --no-default-features` | none (`EmbedderConfig::Unavailable`) |
| `cargo check --all-targets --no-default-features --features remote-embedder` | OpenAI-compatible remote `/v1/embeddings` |
| `cargo check --all-targets --features remote-embedder` | local + remote (runtime `[embedder].kind` picks one) |

Windows cross-check: `cargo check --target x86_64-pc-windows-msvc` requires a Windows SDK and a
Windows C toolchain. On macOS the local-embedder build fails inside `zstd-sys` (missing Windows
headers) before Rust code is checked, so the Win32 modules are validated with an isolated stub
crate containing only the `windows` crate. Always state that limitation rather than claiming a
full Windows check.

## Architecture in one screen

- **OS main thread** owns only native UI objects. It must never do file I/O, SQLite, LanceDB,
  ONNX inference, or start/stop the HTTP server.
- **Background Tokio runtime** owns `AppController` (or `run_with_runtime`), the workspace, the
  indexer, the MCP server, and all auth work.
- Communication is one-way commands plus an event queue:
  - UI → background: `UiCommand` over `mpsc` (`src/ui/mod.rs`).
  - background → UI: `UiEvent` pushed into `EventQueue`; `UiNotifier` wakes the OS main thread
    (`PostMessageW(WM_APP_UI_WAKE)` on Windows, `NSOperationQueue.mainQueue` on macOS).
- The GUI and the MCP HTTP server share the **same `Arc<dyn YaniaDao>`** and the same
  `AuthService`/indexer inside `Workspace`; GUI operations bypass HTTP and need no token.
- Markdown flows through a platform-neutral IR: `pulldown-cmark` → `ui::markdown::MarkdownDoc` →
  `NSAttributedString` (macOS) or RTF (Windows). Raw HTML is dropped; `javascript:` / `vbscript:`
  links are blocked. Never render Markdown by interpreting HTML.

Key modules:

| Path | Responsibility |
| --- | --- |
| `src/main.rs` | CLI (`serve`, `index`, `search`, `bench`); no subcommand = native GUI |
| `src/config.rs` | layered config, path expansion, preference persistence, validation |
| `src/fs/` | cross-platform file access, Windows path/UNC/reserved-name rules |
| `src/catalog.rs` | SQLite catalog of groups/pages and tree structure |
| `src/indexer/`, `src/store/` | chunk diffing, LanceDB storage, FTS/vector/hybrid retrieval |
| `src/embedder/` | local ONNX, remote HTTP, or unavailable stub |
| `src/auth/` | Bot registry, ACL policy engine, secret keys, OAuth 2.1 + consent registry |
| `src/mcp/` | 7 MCP tools, loopback HTTP/OAuth endpoints, stdio transport |
| `src/ui/mod.rs` | `UiCommand`, `UiEvent`, `EventQueue`, `UiNotifier`, `run_native_app` |
| `src/ui/controller.rs` | background state machine for every command and event |
| `src/ui/markdown.rs` | Markdown IR, dangerous-protocol filtering, pure-Rust RTF renderer |
| `src/ui/macos/` | AppKit windows: main, sidebar, editor, Bot window, consent, settings |
| `src/ui/windows/` | Win32 parity implementation (TreeView, RichEdit, dialogs, DPI, dark mode) |

## Non-negotiable constraints

1. **No web surface.** Do not add `/ui`, HTML templates, WebViews, `src/web`, or `/api/*`.
   The only HTTP output is the MCP/OAuth endpoints and the static OAuth redirect page.
2. **Loopback only.** `[mcp].bind` and every CLI `--bind` must parse to `127.0.0.1`, `::1`, or
   `localhost`; non-loopback values are rejected at validation time.
3. **No human authentication.** There is no `users` table, no passwords, no Argon2/HMAC/JWT,
   no cookies or CSRF tokens. The local GUI is trusted as `LocalOwner`; MCP callers authenticate as
   a Bot via a secret key or an OAuth access token.
4. **Bot ACL safety.** Policy is default-deny and deny-wins. The OAuth consent dialog must echo an
   existing Bot's current ACL. Resolving consent for an existing Bot with an empty submitted rule
   list means **preserve the stored ACL** (`None`), never clear it. Any code path that could wipe
   existing rules is a security regression.
5. **UI thread discipline.** Native controls are touched only on the OS main thread. Background
   work posts events; it never calls UI code directly. On Windows, `SendMessageW` can re-enter
   Rust while a `RefCell` is mutably borrowed — defer view refreshes (pending flags applied after
   the borrow) and use non-borrowing suppression flags for programmatic control updates.
6. **Persistence.** Preferences live in `<config_dir>/yania/config.toml` (macOS:
   `~/Library/Application Support/yania/config.toml`, Windows: `%APPDATA%\yania\config.toml`).
   Saving must preserve unknown keys and write atomically (temp file + rename).
7. **Secrets.** Raw bot secret keys are displayed exactly once and stored only as hashes/prefixes.
   Never log tokens, secret keys, or Authorization headers.

## Common tasks

- **Add a UI command**: add a variant to `UiCommand`, handle it in `AppController::dispatch`
  (spawn heavy work with `tokio::spawn`), post a `UiEvent`, render it in both `macos` and `windows`
  handlers. Keep both platforms in parity.
- **Add an MCP tool**: implement it in `src/mcp/tools.rs` (or the tools module), require a
  `Principal`, route every filesystem/DB access through `YaniaDao` so ACL checks apply, and add a
  loopback HTTP integration test in `tests/mcp_http.rs`.
- **Change config**: update `YaniaConfig`, `config.example.toml`, validation, and preference
  save/load together. Relative paths anchor to the config file's directory; `~` is expanded.
- **Tests**: prefer offline tests. Use `tempfile`, a deterministic `Embedder` stub (as in
  `src/ui/controller.rs` tests), and loopback `127.0.0.1:0` servers. Do not require model downloads
  or external network.

## Verification checklist before delivery

```bash
cargo fmt --all
cargo test --no-default-features
cargo test
cargo check --all-targets
cargo check --all-targets --no-default-features
cargo check --all-targets --no-default-features --features remote-embedder
cargo check --all-targets --features remote-embedder
```

Also grep the diff for forbidden constructs (`/ui`, `/api`, `argon2`, JWT/cookie/CSRF,
non-loopback binds) and confirm the OAuth existing-Bot ACL-preservation test still passes.