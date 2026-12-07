# RUN.md — Building, Running and Packaging Yania

Yania is one Rust binary (`yania`) containing:

- the native desktop GUI (launched when no subcommand is given),
- a headless loopback MCP/OAuth 2.1 server (`serve`),
- one-shot/index maintenance (`index`), terminal search (`search`), and a synthetic benchmark
  (`bench`).

> Status: macOS is the primary, locally verified platform. The Win32 code is compile-verified in
> an isolated type-check harness on this development machine and in CI on a real Windows MSVC
> runner (see §9), but the full Win32 GUI has **not** been verified on a real Windows machine.
> Items marked **【需在 Windows 真机验证】** must be checked before claiming Windows support.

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

- Windows 10/11 x64; the Windows ARM64 release targets Windows 11 ARM64
  (`aarch64-pc-windows-msvc`).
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

[update]
auto_check = true                       # check silently after startup (default: true)
repo = "v39lfy/yania"                   # GitHub owner/repo that publishes releases
check_interval_hours = 24               # automatic-check cooldown
# ignored_version = "0.2.0"             # skip this version unless checked manually
# last_checked_at = 0                   # Unix seconds, written by the app
# token = "ghp_..."                     # optional; prefer $YANIA_GITHUB_TOKEN
```

`YANIA_GITHUB_TOKEN` (read-only public access needs no token) takes precedence over
`[update].token`; the token is never logged and is redacted from config `Debug` output. Update
preferences (`auto_check`, `ignored_version`, `last_checked_at`) are stored in `[update]`, with
unknown keys preserved.

Data directory default: `<root>/.yania`. It contains `lancedb/`, `wiki_catalog.db`, and
`bot_auth.db`. Keep it out of version control.

GUI preference changes (last root, MCP auto-start/port, update auto-check/ignored version) are
written back to the same config file with unknown keys preserved.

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

Keyboard shortcuts: `Cmd/Ctrl+N` new page, `Cmd/Ctrl+S` save, `Cmd/Ctrl+Z` / `Cmd/Ctrl+Shift+Z`
undo/redo, `Cmd/Ctrl+X` / `Cmd/Ctrl+C` / `Cmd/Ctrl+V` / `Cmd/Ctrl+A` cut/copy/paste/select-all. On
Windows, `Ctrl+1/2/3` switches edit/split/preview; on macOS the view switch is the segmented
toolbar control. **Directory switching (changing the knowledge-base root) is only available in
the Settings window** — there is no `Cmd/Ctrl+O` shortcut.

### Desktop behavior notes

- Opening another page with unsaved edits prompts Save / Discard / Cancel.
- File changes on disk are observed by the background watcher and re-indexed incrementally.
- MCP auto-start is controlled in Settings; changing the port while running restarts the loopback
  server, and stopping it never affects the GUI.
- **Windows file locking**: RichEdit holds only the in-memory buffer; saves go through the DAO to
  disk. Antivirus/indexers can briefly lock a freshly written file — retry is handled by the
  watcher, but **【需在 Windows 真机验证】** with Defender enabled.

### Application updates

The `update-check` feature (part of the default build; `--no-default-features` stays fully
offline and reports “当前构建未启用更新检查”) checks GitHub Releases for `v39lfy/yania`:

- Three seconds after startup the app checks silently if `[update].auto_check` is true, the
  24-hour cooldown (`check_interval_hours`) has elapsed, and the latest version is not the
  ignored one. Manual checks are available from **Yania → 检查更新…** (macOS) and
  **帮助 → 检查更新…** (Windows) and ignore both cooldown and ignored version.
- Version comparison uses a self-contained SemVer parser (`v?MAJOR.MINOR.PATCH[-PRERELEASE]`);
  final releases sort above prereleases. Draft and prerelease GitHub releases are skipped.
- The platform asset is matched exactly (`-macos-arm64.dmg`, `-macos-x86_64.dmg`,
  `-windows-x86_64.msi`, `-windows-arm64.msi`) and its `SHA256SUMS.txt` entry is fetched. Downloads stream to
  `<cache_dir>/updates/<version>/<asset>.part`, hashing incrementally; the hash is compared in
  constant time before an atomic rename. A missing or mismatched checksum deletes the partial
  file — **an unverified file is never installed**. Cancelling also removes the partial file.
- HTTP redirects are allowed only over HTTPS and only to `github.com`,
  `objects.githubusercontent.com`, `release-assets.githubusercontent.com`, and `api.github.com`;
  production URLs are never plain HTTP.
- **One-click restart (macOS)**: when running from `Yania.app`, the app writes an argv-only
  `apply-update.sh` under the cache directory, launches it detached, and exits. The script waits
  up to 30 s for the old PID, attaches the DMG with `hdiutil`, checks the new binary, copies it
  with `ditto`, keeps a backup for rollback, clears quarantine, detaches, reopens the app, and
  deletes itself. A bare binary or a read-only parent directory falls back to opening the DMG in
  Finder.
- **One-click restart (Windows) 【需在 Windows 真机验证】**: `apply-update.ps1` is launched
  hidden (`CREATE_NO_WINDOW | DETACHED_PROCESS`), waits for the old PID, runs
  `msiexec /i <msi> /passive /norestart`, restarts the app on exit codes 0 or 3010, and removes
  itself. The MSI self-upgrade has not been exercised on real Windows hardware.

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
isolated Win32 module type-check has been performed locally. **CI on `windows-latest` compiles
and tests the full crate on a real Windows MSVC runner** (see §9). Do not claim the Win32 GUI is
verified on real Windows hardware (the 【需在 Windows 真机验证】 items above still must be).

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

For release builds, `.github/scripts/package-macos-app.sh <version> <binary-path> <dmg-name>`
wraps the ad-hoc-signed `Yania.app` in a compressed read-only `.dmg`. It stages a clean
`dmg-staging/` directory containing the app, a symlink to `/Applications`, and a bilingual
`初次打开必读.txt`, runs the native `hdiutil create -format UDZO`, and then deletes the staging
directory. Opening the `.dmg` shows `Yania.app` next to the `Applications` shortcut, so installing
is a simple drag and drop. The `Info.plist` sets `CFBundleInfoDictionaryVersion = 6.0` and
`LSApplicationCategoryType = public.app-category.productivity`.

**First launch after downloading (Gatekeeper).** The `.dmg` is ad-hoc signed but not notarized, so
macOS may report “cannot verify the developer” or “is damaged” after the download carries the
`com.apple.quarantine` attribute. Clear it once with:

```bash
xattr -dr com.apple.quarantine /Applications/Yania.app
```

Then open Yania normally. The same note is included as `初次打开必读.txt` inside the `.dmg` and in
the GitHub Release notes.

**No workspace selected yet.** When neither `--root`/`$YANIA_ROOT` nor `config.toml` points at a
usable folder (first install, or the old folder was deleted/moved), the GUI opens with
`Yania — 未选择知识库` and a native folder picker instead of exiting. The root is only written to
the config file after a workspace opens successfully. On Windows the Start-menu shortcut starts the
GUI without a console window; running `yania.exe serve|index|search|bench` from a terminal attaches
to that terminal's console instead.

### Windows **【需在 Windows 真机验证】**

```powershell
cargo build --release
copy target\release\yania.exe dist\
```

The manifest is embedded by `build.rs` (`/MANIFEST:EMBED`), enabling Common Controls v6 and
Per-Monitor V2 DPI. The ONNX runtime is statically linked with the local embedder. The release MSI
(`build/yania.wxs`, built with WiX Toolset v5) installs `yania.exe`, `config.example.toml`, and
`RUN.md` into `C:\Program Files\Yania` by default, creates a
`Start > All Programs > Yania > Yania` shortcut, lets the user browse to another directory in the
install wizard, upgrades in place via `MajorUpgrade`, and removes the installed files, shortcut,
and empty start-menu folder on uninstall. Two MSIs are published: `yania-<version>-windows-x86_64.msi`
(`-arch x64`) for x64 Windows and `yania-<version>-windows-arm64.msi` (`-arch arm64`) for Windows 11
ARM64, both built with the default `local-embedder` + `update-check` features. Release builds use
the Windows GUI subsystem
(`windows_subsystem = "windows"`), so the Start-menu shortcut opens the app with no console window;
CLI subcommands run from a terminal re-attach to that terminal's console with `AttachConsole`.
An “Open with Yania” file association can be added later. Code-sign the exe before distributing.

### Application icons

The finalized app icon lives under `assets/`:

| File | Role |
| --- | --- |
| `assets/icon.svg`, `assets/icon.png` | Source art (1024×1024 PNG) |
| `assets/AppIcon.icns` | macOS bundle icon — 16/32/128/256/512 px plus `@2x` (10 representations), built with macOS `sips` + `iconutil` |
| `assets/yania.ico` | Windows icon — 16/24/32/48/64/128/256 px, standard PNG-in-ICO container (built with `sips` + the Python standard library) |
| `build/yania.rc` | Win32 resource script (`1 ICON "../assets/yania.ico"`), compiled by `build.rs` |

- **macOS**: `.github/scripts/package-macos-app.sh` copies `assets/AppIcon.icns` to
  `Yania.app/Contents/Resources/AppIcon.icns` and sets `CFBundleIconFile = AppIcon`; it fails
  early if the icon is missing.
- **Windows**: in the `target_os == "windows"` branch, `build.rs` locates `rc.exe` (`RC` env var,
  then `PATH`, then the Windows SDK) and compiles `build/yania.rc` to `$OUT_DIR/yania.res`, which
  is linked into the binary. `src/ui/windows/mod.rs` loads resource ID `1` from the executable's
  module and falls back to `IDI_APPLICATION` if the resource is absent (e.g. a build without
  `rc.exe` — that is a `cargo:warning`, not an error).

### Notes

- Build artifacts, model caches, and `<root>/.yania` data must not be committed.
- Release profile uses `lto = "thin"`, `codegen-units = 1`, `strip = true`, `opt-level = "s"`.
- Logging is stderr-only and controlled by `RUST_LOG` (e.g. `RUST_LOG=debug`); stdio MCP keeps
  stdout clean for JSON-RPC.

---

## 9. CI and releases (GitHub Actions)

Two workflows live in `.github/workflows/` and run on GitHub's hosted runners (they do **not**
require anything on this development machine beyond `git`).

### CI — `.github/workflows/ci.yml`

- Trigger: `push` to `main`, `pull_request` to `main`, `workflow_dispatch`.
- Matrix: `macos-latest` and `windows-latest`.
- Steps: Rust + `rustfmt`, `protoc`, cargo cache, `cargo fmt --all -- --check`,
  `cargo check --all-targets --no-default-features --locked`,
  `cargo test --no-default-features --locked`. The workflow sets `CARGO_PROFILE_DEV_DEBUG: 0`
  because full dev-profile debuginfo makes LLVM run out of memory while linking the
  `lancedb`/`datafusion`/`windows` test binaries on the small Windows runner.
- Purpose: on every push to `main`, verify the Win32 modules (`src/ui/windows/*`) and the full
  crate compile and pass tests on a **real Windows MSVC runner** — not just in the isolated
  type-check harness used on this development machine.

### Release — `.github/workflows/release.yml`

- Trigger: `push` of a tag matching `v*` (formal release), or `workflow_dispatch` (manual trial
  run — builds and uploads artifacts but **does not** create a Release).
- Build matrix and targets:

  | Leg | Runner | Target | Features | Notes |
  | --- | --- | --- | --- | --- |
  | macOS Apple Silicon | `macos-latest` | `aarch64-apple-darwin` | default (`local-embedder`) | `.dmg` with ad-hoc-signed `Yania.app` and an `/Applications` shortcut |
  | macOS Intel | `macos-latest` | `x86_64-apple-darwin` | `--no-default-features --features remote-embedder,update-check` | remote `/v1/embeddings` service instead of the embedded ONNX embedder (see note below); `.dmg` |
  | Windows x64 | `windows-latest` | `x86_64-pc-windows-msvc` | default (`local-embedder`, `update-check`) | `.msi` (WiX v5, `-arch x64`) installing to `C:\Program Files\Yania` with a Start menu shortcut |
  | Windows ARM64 | `windows-11-arm` | `aarch64-pc-windows-msvc` | default (`local-embedder`, `update-check`) | `.msi` (WiX v5, `-arch arm64`) for Windows 11 ARM64; native compile verified on real hardware. `protoc` is downloaded directly because `arduino/setup-protoc` has no ARM64 runner mapping |

  `ort-sys` (used by `fastembed`) ships no prebuilt `x86_64-apple-darwin` binaries — the
  `x64-osx` static link would require a from-source ONNX Runtime build. The macOS Intel bundle is
  therefore built with `--no-default-features --features remote-embedder`: it uses an external
  OpenAI-compatible `POST /v1/embeddings` service for vectors (set `[embedder].kind = "remote"`
  and `[embedder].base_url`), so opening a real workspace still gets vector/hybrid search. A
  build with no embedder feature at all cannot open a workspace (`build_embedder` errors); this
  is why Intel ships with `remote-embedder` enabled. Everything else (packaging, signing,
  disk-image creation) is unchanged.

- Artifacts produced (attached to the Release):
  - `yania-<version>-macos-arm64.dmg` — ad-hoc-signed `Yania.app` plus an `/Applications` shortcut (see `.github/scripts/package-macos-app.sh`)
  - `yania-<version>-macos-x86_64.dmg` — same disk image, `remote-embedder` build
  - `yania-<version>-windows-x86_64.msi` — WiX v5 installer (`build/yania.wxs`) with `yania.exe` + `config.example.toml` + `RUN.md`, defaulting to `C:\Program Files\Yania`
  - `yania-<version>-windows-arm64.msi` — the same WiX v5 installer built with `-arch arm64` for Windows 11 ARM64
  - `SHA256SUMS.txt` — checksums for every `.dmg` and `.msi`

### Cutting a release

```bash
# Cargo.toml [package].version must match the tag without `v`; the workflow fails otherwise.
git tag v0.2.0           # pick a meaningful version (or v0.2.0-rc.1 for a prerelease)
git push origin v0.2.0
```

The Release workflow verifies that the `v*` tag equals `Cargo.toml`'s `[package].version` before
building, so the version embedded by `env!("CARGO_PKG_VERSION")` and used by the in-app updater
always matches the published release. It then builds the four legs, attaches the two `.dmg`
images, the two `.msi` installers and `SHA256SUMS.txt` to a GitHub Release, and generates release notes.
**Prereleases:** if the tag contains a `-` (e.g. `v0.2.0-rc.1`, `v0.2.0-beta.1`), the Release is
automatically marked as a prerelease.

To try the workflow without publishing a Release, run it manually from the **Actions** tab
(`Release` → **Run workflow**). It still builds and uploads the artifacts, but the `release`
job is skipped.

### Verifying an artifact

```bash
# macOS / Linux / Git Bash
shasum -a 256 -c SHA256SUMS.txt   # or: sha256sum -c SHA256SUMS.txt on Linux

# Windows PowerShell
Get-FileHash -Algorithm SHA256 -Path yania-<version>-windows-x86_64.msi
```

Compare the hash against the line for that file in `SHA256SUMS.txt`.
