# RUN.md — Building, Running and Packaging Yania

Yania is one Rust binary (`yania`) containing:

- the native desktop GUI (launched when no subcommand is given),
- a headless loopback MCP/OAuth 2.1 server (`serve`),
- one-shot/index maintenance (`index`), terminal search (`search`), and a synthetic benchmark
  (`bench`).

> Status: macOS is the primary, locally verified platform. The Windows Win32 code compiles in an
> isolated type-check harness, but the full crate cross-build and the GUI have **not** been
> verified on a real Windows machine. Items marked **【需在 Windows 真机验证】** must be checked
> before claiming Windows support.

---

## 1. Prerequisites

### macOS (verified)

- macOS 13+ (Apple Silicon or Intel), Xcode Command Line Tools (`xcode-select --install`).
- Rust 1.94+ (Edition 2024). Install via <https://rustup.rs>.
- `libclang_rt.osx.a`, found by `cc --print-file-name=libclang_rt.osx.a`; `build.rs` links it so
  the statically embedded ONNX Runtime's CoreML provider resolves `___isPlatformVersionAtLeast`.
  If it is missing, install the Command Line Tools again.
- First run with the default `local-embedder` downloads the ONNX model and tokenizer into
  `~/.cache/yania/models` (or `[embedder].cache_dir`). This requires network access once.

### Windows **【需在 Windows 真机验证】**

- Windows 10/11 x64.
- Rust 1.94+ with the MSVC toolchain: `rustup default stable-x86_64-pc-windows-msvc`.
- Visual Studio 2022 Build Tools with “Desktop development with C++” (MSVC, Windows SDK,
  CMake/Ninja as required by the build scripts).
- The `windows` crate targets Common Controls v6, Per-Monitor V2 DPI, DWM dark mode, and RichEdit
  (`Msftedit.dll`, present since Vista). The application manifest is embedded by `build.rs` from
  `build/windows-app.manifest`.
- Model download happens on first local-embedder launch, same as macOS.

### Linux

Not supported: there is no native UI implementation for Linux. `cargo test --no-default-features`
may still be useful for engine-only work, but the GUI returns an “unsupported platform” error.

---

## 2. Feature matrix

| Features | Embedder | Use |
| --- | --- | --- |
| `default` (`local-embedder`) | Embedded ONNX via `fastembed`, static ORT | Normal desktop app, fully offline after first model download |
| `--no-default-features` | `Unavailable` (no vectors; FTS-only) | CI, offline tests, quick builds without ONNX |
| `--no-default-features --features remote-embedder` | OpenAI-compatible `POST /v1/embeddings` | Small binary, external embedding service |
| `--features remote-embedder` | Local + remote | Runtime choice via `[embedder].kind` |

```bash
cargo build --release                         # local embedder
cargo build --release --no-default-features   # no embedder
cargo build --release --no-default-features --features remote-embedder
cargo build --release --features remote-embedder
```

All four `cargo check --all-targets` combinations must be warning-free.

---

## 3. Configuration

Priority: **CLI flag > environment variable > config file > built-in default**.

Config path: `--config <FILE>` or `$YANIA_CONFIG`, otherwise the platform config directory:

- macOS: `~/Library/Application Support/yania/config.toml`
- Windows: `%APPDATA%\yania\config.toml`

Start from `config.example.toml`. Relative paths are anchored to the config file's directory and
`~` is expanded. Global flags: `--root`, `--data-dir`, `--model`, `--config`.

```toml
root = "~/Notes"

[mcp]
auto_start = true
bind = "127.0.0.1:3920"     # only 127.0.0.1 / ::1 / localhost are accepted
require_auth = true
json_response = true
access_token_ttl_secs = 900
refresh_token_ttl_secs = 2592000
max_oauth_clients = 128

[embedder]
kind = "local"              # local | remote | none (availability depends on features)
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

Data directory default: `<root>/.yania`. It contains `lancedb/`, `wiki_catalog.db`, and
`bot_auth.db`. Keep it out of version control.

GUI preference changes (last root, MCP auto-start/port) are written back to the same config file
with unknown keys preserved.

---

## 4. Running the desktop app

```bash
cargo run --release
# or
cargo run --release -- --root ~/Notes
```

- **macOS**: a normal AppKit application window with menu bar, toolbar, sidebar tree/search,
  editor/preview split, Bot & MCP window, OAuth consent panel, and settings.
- **Windows 【需在 Windows 真机验证】**: Win32 window with native menu/accelerators, toolbar,
  `SysTreeView32`, `RICHEDIT50W` editor/RTF preview, Bot window, consent dialog, settings dialog,
  folder picker, DPI scaling, and dark mode.

First launch with no `root` in the config opens a folder picker. On macOS, run the raw binary
(`target/release/yania`) if you want a plain window; a proper bundle is described in §8.

Keyboard shortcuts: `Cmd/Ctrl+O` open root, `Cmd/Ctrl+N` new page, `Cmd/Ctrl+S` save,
`Cmd/Ctrl+,` settings, `Cmd/Ctrl+1/2/3` edit/split/preview.

### Desktop behavior notes

- Opening another page with unsaved edits prompts Save / Discard / Cancel.
- File changes on disk are observed by the background watcher and re-indexed incrementally.
- MCP auto-start is controlled in Settings; changing the port while running restarts the loopback
  server, and stopping it never affects the GUI.
- **Windows file locking**: RichEdit holds only the in-memory buffer; saves go through the DAO to
  disk. Antivirus/indexers can briefly lock a freshly written file — retry is handled by the
  watcher, but **【需在 Windows 真机验证】** with Defender enabled.

---

## 5. CLI

```bash
yania serve [--transport http|stdio] [--bind 127.0.0.1:3920] [--as-bot <ID>] [--require-auth BOOL]
yania index
yania search "query" [--mode vector|fts|hybrid] [--top 5] [--prefix docs/]
yania bench [--files 200] [--queries 20] [--top 5] [--corpus-dir DIR] [--db-dir DIR]
```

- `serve --transport http` starts the Streamable HTTP MCP server plus OAuth endpoints. It refuses
  non-loopback binds.
- `serve --transport stdio` speaks JSON-RPC on stdin/stdout; logs go to stderr. `--as-bot` acts as
  a specific Bot instead of the local owner.
- `index` performs one reconciliation and exits.
- `search` uses the existing index; `--mode` selects vector/FTS/hybrid.
- `bench` writes a throwaway corpus/database under the data directory.

---

## 6. MCP and OAuth 2.1 integration

Default endpoint: `http://127.0.0.1:3920`.

| Path | Purpose |
| --- | --- |
| `/mcp` | Streamable HTTP MCP (7 tools), Bearer-authenticated when `require_auth = true` |
| `/health` | Liveness/status |
| `/.well-known/oauth-protected-resource` | RFC 9728 protected-resource metadata |
| `/.well-known/oauth-authorization-server` | RFC 8414 authorization-server metadata |
| `/oauth/register` | Dynamic client registration (public clients, `none` auth) |
| `/oauth/authorize` | Starts authorization; opens the **native** consent dialog |
| `/oauth/authorize/status` | Polling endpoint for the static browser redirect page |
| `/oauth/token` | Authorization-code + PKCE (`S256`) and refresh-token exchange |
| `/oauth/revoke` | Token revocation |

Typical client flow:

1. The client registers (`/oauth/register`) and sends the user to `/oauth/authorize` with PKCE.
2. Yania posts `UiEvent::OAuthConsentRequested`; the native dialog is brought to the front.
3. The user creates a new Bot or binds an existing Bot. Existing ACL rules are shown; leaving them
   untouched preserves them.
4. Approve → one-time authorization code → the browser is redirected back to the client.
5. The client exchanges the code at `/oauth/token`; access and rotating refresh tokens are issued.

Static secret keys are an alternative to OAuth: create one in **Bot & MCP → Keys**, copy the
one-time plaintext, and send it as `Authorization: Bearer yania_sk_…`. Raw keys are never stored.

Security rules enforced by the engine: loopback-only binding, default-deny ACLs, deny-wins
precedence, scoped path predicates, PKCE `S256` only, refresh-token rotation/replay revocation,
rate limiting with `Retry-After`, and atomic single-winner consent resolution.

### Client configuration example

For an MCP client that supports HTTP servers:

```json
{
  "mcpServers": {
    "yania": {
      "type": "http",
      "url": "http://127.0.0.1:3920/mcp"
    }
  }
}
```

OAuth-capable clients discover the metadata endpoints and open the native consent dialog on first
connect. Stdio-only clients can run `yania serve --transport stdio --as-bot <ID>` instead.

---

## 7. Verification

```bash
cargo fmt --all -- --check
cargo test --no-default-features        # recommended baseline: fully offline
cargo test                              # includes local-embedder paths
cargo check --all-targets
cargo check --all-targets --no-default-features
cargo check --all-targets --no-default-features --features remote-embedder
cargo check --all-targets --features remote-embedder
```

Manual smoke test (macOS):

1. Launch, pick a folder, confirm the tree and home-page markers.
2. Create/edit/save a page; verify tree/title/dirty indicator, search, and line jump.
3. Open **Bot & MCP**, start the server, copy the address, create a Bot with Allow/Deny rules,
   create and revoke a secret key, revoke an OAuth token.
4. Point an OAuth client at `/oauth/authorize`, confirm the native dialog is foregrounded, bind an
   existing Bot, leave its rules untouched, approve, and verify the rules are unchanged.
5. Change the MCP port in Settings and confirm the server restarts on the new port.

Windows **【需在 Windows 真机验证】**:

- Cross-build/type-check with a real Windows SDK.
- Launch the GUI, check DPI scaling at 100/150/200%, dark mode, IME input, menus/accelerators,
  tree context menu and drag-move, RichEdit editing/undo/preview, folder picker, clipboard copy,
  and the consent dialog coming to the foreground.

Known limitation on this development machine: `cargo check --target x86_64-pc-windows-msvc`
fails while building transitive C code (`zstd-sys` cannot find Windows SDK headers), so only the
isolated Win32 module type-check has been performed. Do not report a full Windows build as passed.

---

## 8. Packaging

### macOS

```bash
cargo build --release
mkdir -p Yania.app/Contents/MacOS Yania.app/Contents/Resources
cp target/release/yania Yania.app/Contents/MacOS/yania
```

Add `Info.plist` with `CFBundleIdentifier` (e.g. `app.yania.desktop`), `CFBundleName`,
`CFBundleExecutable = yania`, `CFBundlePackageType = APPL`, and a minimum system version. Then:

```bash
codesign --force --deep --sign - Yania.app   # ad-hoc for local use
```

The app is not sandboxed in development. If distributing through the App Store, add the sandbox
entitlement and user-selected read/write access for the knowledge-base folder. A universal binary
can be produced with `rustup target add aarch64-apple-darwin x86_64-apple-darwin` and `lipo`.

### Windows **【需在 Windows 真机验证】**

```powershell
cargo build --release
copy target\release\yania.exe dist\
```

The manifest is embedded by `build.rs` (`/MANIFEST:EMBED`), enabling Common Controls v6 and
Per-Monitor V2 DPI. Ship `yania.exe` alone; the ONNX runtime is statically linked with the local
embedder. For an installer, wrap the exe with WiX/Inno Setup and optionally register an “Open with
Yania” file association. Code-sign the exe before distributing.

### Notes

- Build artifacts, model caches, and `<root>/.yania` data must not be committed.
- Release profile uses `lto = "thin"`, `codegen-units = 1`, `strip = true`, `opt-level = "s"`.
- Logging is stderr-only and controlled by `RUST_LOG` (e.g. `RUST_LOG=debug`); stdio MCP keeps
  stdout clean for JSON-RPC.