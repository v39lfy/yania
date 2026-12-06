//! macOS AppKit implementation (Milestone 3).
//!
//! The application object graph lives in a thread-local [`UiState`] that is only ever touched on
//! the OS main thread. Background work is posted into the shared [`EventQueue`]; the notifier
//! wakes the main queue with `dispatch_async_f`, and [`drain_pending`] applies the resulting
//! events to AppKit controls.

mod bot_window;
mod consent;
mod editor;
mod settings;
mod sidebar;

use std::cell::RefCell;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use objc2::rc::Retained;
use objc2::runtime::{AnyObject, NSObjectProtocol, ProtocolObject};
use objc2::{MainThreadOnly, define_class, msg_send, sel};
use objc2_app_kit::{
    NSAlert, NSAlertFirstButtonReturn, NSAlertThirdButtonReturn, NSApplication,
    NSApplicationActivationPolicy, NSApplicationDelegate, NSApplicationTerminateReply,
    NSAutoresizingMaskOptions, NSBackingStoreType, NSButton, NSColor, NSControl, NSFont, NSMenu,
    NSMenuItem, NSModalResponse, NSModalResponseOK, NSOpenPanel, NSRectFill, NSSearchField,
    NSSegmentedControl, NSSplitView, NSSplitViewDelegate, NSTextDelegate, NSTextField,
    NSTextViewDelegate, NSView, NSWindow, NSWindowDelegate, NSWindowStyleMask,
};
use objc2_foundation::{
    MainThreadMarker, NSInteger, NSNotification, NSNumber, NSOperationQueue, NSPoint, NSRect,
    NSSize, NSString,
};

use crate::catalog::CatalogTreeNode;
use crate::config::YaniaConfig;
use crate::error::{Result, YaniaError};
use crate::indexer::worker::IndexerStatus;
use crate::store::repo::SearchHit;

use super::Background;
use super::{
    EventQueue, McpRuntimeStatus, UiBotChoice, UiCommand, UiEvent, UiNotifier, UpdateUiPhase,
    child_page_dir, display_node_name, format_download_progress, group_home_page_path,
};

// ---------------------------------------------------------------------------
// Public entry point
// ---------------------------------------------------------------------------

/// Notifier wake primitive: schedule one drain on the AppKit main queue.
pub fn make_notifier(queue: Arc<EventQueue>) -> UiNotifier {
    let _ = &queue;
    UiNotifier::new(
        queue,
        Arc::new(|| {
            // `NSOperationQueue.mainQueue` is safe to enqueue onto from any thread and runs the
            // block on the AppKit main thread, exactly like dispatch_async(main_queue).
            let block = block2::RcBlock::new(drain_pending);
            unsafe { NSOperationQueue::mainQueue().addOperationWithBlock(&block) };
        }),
    )
}

pub fn run_native_app(
    initial_config: YaniaConfig,
    config_path: PathBuf,
    initial_root_reason: Option<String>,
) -> Result<()> {
    let mtm = MainThreadMarker::new().ok_or_else(|| {
        YaniaError::Internal("the native UI must be started from the main thread".into())
    })?;

    let auto_start = initial_config.mcp.auto_start;
    let preferred_port = initial_config.mcp.bind.port();
    let auto_check_update = initial_config.update.auto_check;
    let bg = super::spawn_background(initial_config, config_path, initial_root_reason)?;
    let app = NSApplication::sharedApplication(mtm);
    app.setActivationPolicy(NSApplicationActivationPolicy::Regular);

    let target = ActionTarget::new(mtm);
    install_menu_bar(mtm, &app, &target);

    let state = UiState::build(
        mtm,
        app.clone(),
        target,
        bg,
        auto_start,
        preferred_port,
        auto_check_update,
    )?;
    STATE.with(|cell| {
        *cell.borrow_mut() = Some(state);
    });

    app.activate();
    app.run();
    Ok(())
}

/// Drain every queued event on the main thread. Safe to call before the state exists (early
/// background posts are left queued for the next wake-up).
pub fn drain_pending() {
    if STATE.with(|cell| cell.borrow().is_none()) {
        return;
    }
    let events = with_state_mut(|s| s.bg.queue.drain());
    for event in events {
        apply_event(event);
    }
}

// ---------------------------------------------------------------------------
// Thread-local state
// ---------------------------------------------------------------------------

thread_local! {
    static STATE: RefCell<Option<UiState>> = const { RefCell::new(None) };
}

fn with_state<R>(f: impl FnOnce(&UiState) -> R) -> R {
    STATE.with(|cell| {
        let borrow = cell.borrow();
        let state = borrow
            .as_ref()
            .expect("UI state accessed before the AppKit application started");
        f(state)
    })
}

fn with_state_mut<R>(f: impl FnOnce(&mut UiState) -> R) -> R {
    STATE.with(|cell| {
        let mut borrow = cell.borrow_mut();
        let state = borrow
            .as_mut()
            .expect("UI state accessed before the AppKit application started");
        f(state)
    })
}

fn with_state_opt<R>(f: impl FnOnce(&UiState) -> R) -> Option<R> {
    STATE.with(|cell| cell.borrow().as_ref().map(f))
}

fn with_state_mut_opt<R>(f: impl FnOnce(&mut UiState) -> R) -> Option<R> {
    STATE.with(|cell| cell.borrow_mut().as_mut().map(f))
}

// ---------------------------------------------------------------------------
// Borrow-safe UI application
//
// Every helper below copies the `Retained` handles (and any plain data) it needs inside a short
// `with_state` / `with_state_mut` closure, releases the `RefCell` borrow, and only then talks to
// AppKit. This matters because AppKit calls such as `reloadData`, `selectRowIndexes`, `runModal`
// and `expandItem` synchronously re-enter our data sources, delegates, or nested event loops; a
// live `RefCell::borrow_mut` at that moment would panic on the next `with_state`.
// ---------------------------------------------------------------------------

fn title_text(s: &UiState) -> String {
    let dir = match s.root.as_ref().and_then(|p| p.file_name()) {
        Some(name) => name.to_string_lossy().to_string(),
        None => "未选择知识库".to_string(),
    };
    let page = s
        .current
        .as_ref()
        .map(|p| p.path.clone())
        .unwrap_or_default();
    let dirty = if s.current.as_ref().is_some_and(|p| p.dirty) {
        " — 未保存"
    } else {
        ""
    };
    if page.is_empty() {
        format!("Yania — {dir}{dirty}")
    } else {
        format!("Yania — {dir} — {page}{dirty}")
    }
}

fn update_title_ui() {
    let Some((window, title)) = with_state_opt(|s| (s.window.clone(), title_text(s))) else {
        return;
    };
    window.setTitle(&NSString::from_str(&title));
}

fn set_status_ui(message: &str, is_error: bool) {
    let Some(label) = with_state_opt(|s| s.status_label.clone()) else {
        return;
    };
    label.setStringValue(&NSString::from_str(message));
    let color = if is_error {
        NSColor::systemRedColor()
    } else {
        NSColor::secondaryLabelColor()
    };
    label.setTextColor(Some(&color));
}

fn update_mcp_controls_ui() {
    let Some((button, mcp, terminating)) =
        with_state_opt(|s| (s.mcp_button.clone(), s.mcp, s.terminating))
    else {
        return;
    };
    let title = if mcp.running {
        match mcp.bind {
            Some(bind) => format!("MCP {}:{}", bind.ip(), bind.port()),
            None => "MCP 运行中".to_string(),
        }
    } else {
        "MCP 已停止".to_string()
    };
    button.setTitle(&NSString::from_str(&title));
    if !terminating {
        let counts = format!(
            "MCP {} · 已索引 {} 文件 / {} 分块",
            if mcp.running {
                "运行中"
            } else {
                "已停止"
            },
            mcp.indexed_files,
            mcp.indexed_chunks
        );
        set_status_ui(&counts, false);
    }
}

fn select_current_ui() {
    let Some((outline, item_id)) = with_state_opt(|s| {
        let page = s.current.as_ref()?;
        Some((s.outline.clone(), s.outline_item_id(page.id)))
    })
    .flatten() else {
        return;
    };
    let item: Retained<AnyObject> = unsafe { Retained::cast_unchecked(NSNumber::new_i64(item_id)) };
    let row = unsafe { outline.rowForItem(Some(&item)) };
    with_state_mut_opt(|s| s.suppress_selection = true);
    if row >= 0 {
        let indexes = objc2_foundation::NSIndexSet::indexSetWithIndex(row as usize);
        outline.selectRowIndexes_byExtendingSelection(&indexes, false);
        outline.scrollRowToVisible(row);
    } else {
        unsafe { outline.deselectAll(None) };
    }
    with_state_mut_opt(|s| s.suppress_selection = false);
}

fn refresh_preview_ui() {
    let Some(editor) = with_state_opt(|s| s.editor.clone()) else {
        return;
    };
    let text = editor.string().to_string();
    let Some(preview) = with_state_opt(|s| s.preview.clone()) else {
        return;
    };
    editor::update_preview(&preview, &text);
}

fn apply_mode_ui() {
    let Some((mode, editor_scroll, preview_scroll, mode_control, content_split)) =
        with_state_opt(|s| {
            (
                s.mode,
                s.editor_scroll.clone(),
                s.preview_scroll.clone(),
                s.mode_control.clone(),
                s.content_split.clone(),
            )
        })
    else {
        return;
    };
    let had_both = content_split.arrangedSubviews().count() >= 2;
    match mode {
        ViewMode::Edit => arrange_single(&content_split, &editor_scroll, &preview_scroll),
        ViewMode::Preview => arrange_single(&content_split, &preview_scroll, &editor_scroll),
        ViewMode::Split => {
            arrange_both(&content_split, &editor_scroll, &preview_scroll);
        }
    }
    mode_control.setSelectedSegment(match mode {
        ViewMode::Edit => 0,
        ViewMode::Split => 1,
        ViewMode::Preview => 2,
    });
    content_split.adjustSubviews();
    if mode == ViewMode::Split && !had_both {
        let ratio = with_state_opt(|s| s.divider_ratio).unwrap_or(0.5);
        let available = content_split.bounds().size.width - content_split.dividerThickness();
        if available > 1.0 {
            content_split.setPosition_ofDividerAtIndex(available * ratio, 0);
        }
    }
    if mode != ViewMode::Edit {
        refresh_preview_ui();
    }
}

/// Remove one editor/preview pane from the split view entirely, so a single-pane mode has exactly
/// one arranged subview and AppKit therefore draws no divider at all.
fn arrange_single(split: &NSSplitView, keep: &NSView, other: &NSView) {
    detach_split_view(split, other);
    if !split_contains(split, keep) {
        split.addArrangedSubview(keep);
    }
    keep.setHidden(false);
}

/// Ensure the split view has exactly the editor followed by the preview. Returns whether both were
/// present before this call (used to decide whether a saved divider ratio must be restored).
fn arrange_both(split: &NSSplitView, editor: &NSView, preview: &NSView) {
    let has_editor = split_contains(split, editor);
    let has_preview = split_contains(split, preview);
    let correct_order = has_editor && has_preview && {
        let views = split.arrangedSubviews();
        std::ptr::eq(
            views.objectAtIndex(0).as_ref() as *const NSView,
            editor as *const NSView,
        )
    };
    if !correct_order {
        detach_split_view(split, editor);
        detach_split_view(split, preview);
        split.addArrangedSubview(editor);
        split.addArrangedSubview(preview);
    }
    editor.setHidden(false);
    preview.setHidden(false);
}

fn split_contains(split: &NSSplitView, view: &NSView) -> bool {
    split
        .arrangedSubviews()
        .iter()
        .any(|candidate| std::ptr::eq(candidate.as_ref(), view))
}

fn detach_split_view(split: &NSSplitView, view: &NSView) {
    if split_contains(split, view) {
        split.removeArrangedSubview(view);
    }
    view.removeFromSuperview();
}

/// Compute and remember the current editor/preview ratio while the split view still has both
/// panes. Called *before* the mode changes away from Split.
fn remember_divider_ratio_ui() {
    let Some((split, editor)) =
        with_state_opt(|s| (s.content_split.clone(), s.editor_scroll.clone()))
    else {
        return;
    };
    let views = split.arrangedSubviews();
    if views.count() < 2 {
        return;
    }
    let first = views.objectAtIndex(0);
    let editor_view: &NSView = &editor;
    if !std::ptr::eq(first.as_ref(), editor_view) {
        return;
    }
    let available = split.bounds().size.width - split.dividerThickness();
    if available > 1.0 {
        let ratio = (first.frame().size.width / available).clamp(0.05, 0.95);
        with_state_mut_opt(|s| s.divider_ratio = ratio);
    }
}

fn show_search_results_ui(show: bool) {
    let Some((outline_scroll, search_scroll)) =
        with_state_opt(|s| (s.outline_scroll.clone(), s.search_scroll.clone()))
    else {
        return;
    };
    outline_scroll.setHidden(show);
    search_scroll.setHidden(!show);
}

fn save_current_ui() {
    let Some((editor, id)) =
        with_state_opt(|s| s.current.as_ref().map(|page| (s.editor.clone(), page.id))).flatten()
    else {
        return;
    };
    let content = editor.string().to_string();
    with_state_mut_opt(|s| s.last_saved = Some((id, content.clone())));
    send_ui(UiCommand::SavePage { id, content });
    set_status_ui("正在保存…", false);
}

fn mark_dirty_ui() {
    let Some((changed, mode, enabled)) = with_state_mut_opt(|s| {
        if s.suppress_editor_change {
            return None;
        }
        let changed = if let Some(page) = s.current.as_mut() {
            if !page.dirty {
                page.dirty = true;
                true
            } else {
                false
            }
        } else {
            false
        };
        Some((changed, s.mode, s.current.is_some()))
    })
    .flatten() else {
        return;
    };
    if changed {
        update_title_ui();
    }
    if let Some(save_button) = with_state_opt(|s| s.save_button.clone()) {
        save_button.setEnabled(enabled);
    }
    if mode != ViewMode::Edit {
        refresh_preview_ui();
    }
}

fn ask_unsaved_ui(window: &NSWindow) -> NSModalResponse {
    let mtm = MainThreadMarker::from(window);
    let alert = NSAlert::new(mtm);
    alert.setMessageText(&NSString::from_str("当前页面尚未保存"));
    alert.setInformativeText(&NSString::from_str("是否保存修改后再打开其他页面？"));
    alert.addButtonWithTitle(&NSString::from_str("保存并打开"));
    alert.addButtonWithTitle(&NSString::from_str("不保存"));
    alert.addButtonWithTitle(&NSString::from_str("取消"));
    alert.runModal()
}

/// Explain why no workspace is open and offer an `NSOpenPanel` directory picker.
///
/// The state borrow is released (only `Retained` handle copies are taken) before any modal call:
/// `runModal` pumps the event loop and can re-enter our callbacks. A flag keeps the prompt from
/// stacking when events arrive while it is already visible.
fn prompt_for_workspace(reason: Option<String>) {
    let already_active =
        with_state_mut_opt(|s| std::mem::replace(&mut s.workspace_prompt_active, true))
            .unwrap_or(true);
    if already_active {
        return;
    }
    let window = with_state_opt(|s| s.window.clone());
    let Some(window) = window else {
        with_state_mut_opt(|s| s.workspace_prompt_active = false);
        return;
    };

    let mtm = MainThreadMarker::from(&*window);
    let alert = NSAlert::new(mtm);
    alert.setMessageText(&NSString::from_str("请选择知识库目录"));
    alert.setInformativeText(&NSString::from_str(
        reason
            .as_deref()
            .unwrap_or("首次使用，请选择本地 Markdown 知识库目录"),
    ));
    alert.addButtonWithTitle(&NSString::from_str("选择目录…"));
    alert.addButtonWithTitle(&NSString::from_str("稍后"));
    if alert.runModal() == NSAlertFirstButtonReturn {
        let panel = NSOpenPanel::openPanel(mtm);
        panel.setCanChooseDirectories(true);
        panel.setCanChooseFiles(false);
        panel.setAllowsMultipleSelection(false);
        panel.setMessage(Some(&NSString::from_str("选择知识库目录")));
        if panel.runModal() == NSModalResponseOK
            && let Some(url) = panel.URLs().iter().next()
            && let Some(path) = url.path()
        {
            send_ui(UiCommand::OpenWorkspace(PathBuf::from(path.to_string())));
        }
    }

    with_state_mut_opt(|s| s.workspace_prompt_active = false);
}

pub(crate) fn open_page_or_confirm(id: i64, line: Option<u32>) {
    let dirty = with_state_opt(|s| s.current.as_ref().is_some_and(|c| c.dirty)).unwrap_or(false);
    if dirty {
        let Some(window) = with_state_opt(|s| s.window.clone()) else {
            return;
        };
        let response = ask_unsaved_ui(&window);
        if response == NSAlertFirstButtonReturn {
            save_current_ui();
            send_ui(UiCommand::OpenPageAt { id, line });
        } else if response == objc2_app_kit::NSAlertSecondButtonReturn {
            send_ui(UiCommand::OpenPageAt { id, line });
        } else {
            select_current_ui();
        }
    } else {
        send_ui(UiCommand::OpenPageAt { id, line });
    }
}

fn initiate_shutdown_ui() {
    let already = with_state_opt(|s| s.terminating).unwrap_or(true);
    if already {
        return;
    }
    with_state_mut_opt(|s| s.terminating = true);
    send_ui(UiCommand::Shutdown);
    set_status_ui("正在保存并退出…", false);
}

fn apply_event(event: UiEvent) {
    match event {
        UiEvent::WorkspaceRequired { reason } => {
            set_status_ui(
                reason
                    .as_deref()
                    .unwrap_or("未选择知识库，请在设置中选择目录"),
                true,
            );
            update_title_ui();
            prompt_for_workspace(reason);
        }
        UiEvent::WorkspaceReady { root, .. } => {
            with_state_mut_opt(|s| s.root = Some(root));
            update_title_ui();
            set_status_ui("知识库已打开", false);
        }
        UiEvent::TreeUpdated(tree) => {
            with_state_mut_opt(|s| s.ingest_tree(tree));
            let views = with_state_opt(|s| (s.outline.clone(), s.search_table.clone()));
            if let Some((outline, search_table)) = views {
                sidebar::reload(&outline, &search_table);
            }
            select_current_ui();
            update_title_ui();
        }
        UiEvent::PageLoaded { record, line } => {
            let content = record.content.clone();
            with_state_mut_opt(|s| {
                s.current = Some(CurrentPage {
                    id: record.id,
                    path: record.path.clone(),
                    dirty: false,
                });
                s.last_saved = Some((record.id, content.clone()));
            });
            let Some(editor) = with_state_opt(|s| s.editor.clone()) else {
                return;
            };
            with_state_mut_opt(|s| s.suppress_editor_change = true);
            editor.setString(&NSString::from_str(&content));
            with_state_mut_opt(|s| s.suppress_editor_change = false);
            if let Some(save_button) = with_state_opt(|s| s.save_button.clone()) {
                save_button.setEnabled(true);
            }
            update_title_ui();
            select_current_ui();
            let mode = with_state_opt(|s| s.mode).unwrap_or(ViewMode::Split);
            if mode != ViewMode::Edit {
                refresh_preview_ui();
            }
            if let Some(line) = line {
                with_state_mut_opt(|s| s.mode = ViewMode::Split);
                apply_mode_ui();
                jump_to_line_ui(line);
            }
            set_status_ui(&format!("已打开 {}", record.path), false);
        }
        UiEvent::PageSaved { id } => {
            let Some((editor, current_id, last_saved)) = with_state_opt(|s| {
                Some((
                    s.editor.clone(),
                    s.current.as_ref().map(|p| p.id)?,
                    s.last_saved.clone(),
                ))
            })
            .flatten() else {
                return;
            };
            if current_id == id {
                let content = editor.string().to_string();
                let unchanged = last_saved
                    .as_ref()
                    .is_some_and(|(saved_id, saved)| *saved_id == id && content == *saved);
                if unchanged {
                    with_state_mut_opt(|s| {
                        if let Some(page) = s.current.as_mut() {
                            page.dirty = false;
                        }
                    });
                    update_title_ui();
                }
                set_status_ui("已保存", false);
            }
        }
        UiEvent::SearchResults { query, hits } => {
            let matches = with_state_opt(|s| s.search_query == query).unwrap_or(false);
            if !matches {
                return;
            }
            with_state_mut_opt(|s| s.hits = hits);
            if let Some(table) = with_state_opt(|s| s.search_table.clone()) {
                table.reloadData();
            }
            let visible =
                with_state_opt(|s| !s.hits.is_empty() || !s.search_query.trim().is_empty())
                    .unwrap_or(false);
            show_search_results_ui(visible);
        }
        UiEvent::McpStatusChanged(status) => {
            with_state_mut_opt(|s| s.mcp = status);
            update_mcp_controls_ui();
            bot_window::handle_event(&UiEvent::McpStatusChanged(status));
        }
        UiEvent::IndexStatusChanged(status) => {
            with_state_mut_opt(|s| {
                s.mcp.indexed_files = status.indexed_files;
                s.mcp.indexed_chunks = status.indexed_chunks;
                s.index_status = Some(status);
            });
            update_mcp_controls_ui();
        }
        UiEvent::BotsLoaded(_) | UiEvent::BotDetailLoaded(_) | UiEvent::SecretKeyCreated { .. } => {
            bot_window::handle_event(&event);
        }
        UiEvent::OAuthConsentRequested(data) => {
            consent::show(data);
        }
        UiEvent::Toast { message, is_error } => {
            set_status_ui(&message, is_error);
        }
        UiEvent::UpdateCheckStarted { manual } => {
            with_state_mut_opt(|s| {
                s.update_phase = UpdateUiPhase::Checking;
                s.update_is_error = false;
                s.update_message = "正在检查更新…".to_string();
            });
            if manual {
                set_status_ui("正在检查更新…", false);
            }
            settings::sync_update();
        }
        UiEvent::UpdateAvailable { info, manual } => {
            with_state_mut_opt(|s| {
                s.update_phase = UpdateUiPhase::Idle;
                s.update_is_error = false;
                s.update_version = Some(info.version.clone());
                s.update_message = format!(
                    "发现新版本 v{}（当前 v{}）",
                    info.version, info.current_version
                );
            });
            settings::sync_update();
            show_update_available_ui(&info, manual);
        }
        UiEvent::UpdateUpToDate { current, manual } => {
            with_state_mut_opt(|s| {
                s.update_phase = UpdateUiPhase::Idle;
                s.update_is_error = false;
                s.update_message = format!("已是最新版本 v{current}");
            });
            settings::sync_update();
            if manual {
                show_update_info_ui(
                    "已是最新版本",
                    &format!("当前版本 v{current} 已是最新版本。"),
                );
            } else {
                set_status_ui(&format!("已是最新版本 v{current}"), false);
            }
        }
        UiEvent::UpdateCheckFailed { message, manual } => {
            with_state_mut_opt(|s| {
                s.update_phase = UpdateUiPhase::Idle;
                s.update_is_error = true;
                s.update_message = message.clone();
            });
            settings::sync_update();
            if manual {
                show_update_error_ui("检查更新失败", &message);
            } else {
                tracing::debug!(error = %message, "silent update check failed");
            }
        }
        UiEvent::UpdateDownloadProgress {
            version,
            downloaded,
            total,
        } => {
            let text = format_download_progress(&version, downloaded, total);
            with_state_mut_opt(|s| {
                s.update_phase = UpdateUiPhase::Downloading;
                s.update_is_error = false;
                s.update_version = Some(version.clone());
                s.update_message = text.clone();
            });
            set_status_ui(&text, false);
            settings::sync_update();
        }
        UiEvent::UpdateReadyToInstall { version, .. } => {
            with_state_mut_opt(|s| {
                s.update_phase = UpdateUiPhase::Ready;
                s.update_is_error = false;
                s.update_version = Some(version.clone());
                s.update_message =
                    format!("v{version} 已下载并通过 SHA-256 校验，重启即可完成更新");
            });
            settings::sync_update();
            show_update_ready_ui(&version);
        }
        UiEvent::UpdateDownloadCancelled => {
            with_state_mut_opt(|s| {
                s.update_phase = UpdateUiPhase::Idle;
                s.update_is_error = false;
                s.update_message = "已取消更新下载".to_string();
            });
            set_status_ui("已取消更新下载", false);
            settings::sync_update();
        }
        UiEvent::UpdateInstallFailed { message } => {
            with_state_mut_opt(|s| {
                s.update_is_error = true;
                s.update_message = message.clone();
            });
            settings::sync_update();
            show_update_error_ui("更新安装失败", &message);
        }
        UiEvent::ShutdownComplete => {
            if let Some(app) = with_state_opt(|s| s.app.clone()) {
                app.terminate(None);
            }
        }
    }
}

/// Shorten release notes for the native alert (Markdown is shown as plain text on purpose).
fn short_notes(notes: &str) -> String {
    let trimmed = notes.trim();
    if trimmed.is_empty() {
        return "该版本未提供更新说明。".to_string();
    }
    let mut out: String = trimmed.chars().take(600).collect();
    if trimmed.chars().count() > 600 {
        out.push('…');
    }
    out
}

/// Manual "check for updates" entry point. No `RefCell` borrow is live while AppKit runs.
pub(crate) fn check_for_updates_ui() {
    with_state_mut_opt(|s| {
        s.update_phase = UpdateUiPhase::Checking;
        s.update_is_error = false;
        s.update_message = "正在检查更新…".to_string();
    });
    set_status_ui("正在检查更新…", false);
    settings::sync_update();
    send_ui(UiCommand::CheckForUpdates { manual: true });
}

fn show_update_available_ui(info: &crate::updater::UpdateInfo, manual: bool) {
    let Some(mtm) = MainThreadMarker::new() else {
        return;
    };
    let alert = NSAlert::new(mtm);
    alert.setMessageText(&NSString::from_str(&format!(
        "发现新版本 v{}",
        info.version
    )));
    alert.setInformativeText(&NSString::from_str(&format!(
        "当前版本 v{} → 新版本 v{}（{}{}）\n\n{}",
        info.current_version,
        info.version,
        if manual {
            "手动检查"
        } else {
            "自动检查"
        },
        info.published_at
            .as_deref()
            .map(|at| format!(" · 发布于 {at}"))
            .unwrap_or_default(),
        short_notes(&info.notes)
    )));
    alert.addButtonWithTitle(&NSString::from_str("立即下载更新"));
    alert.addButtonWithTitle(&NSString::from_str("稍后提醒"));
    alert.addButtonWithTitle(&NSString::from_str("忽略此版本"));
    match alert.runModal() {
        response if response == NSAlertFirstButtonReturn => {
            send_ui(UiCommand::DownloadUpdate(info.clone()));
        }
        response if response == NSAlertThirdButtonReturn => {
            send_ui(UiCommand::IgnoreUpdateVersion(info.version.clone()));
        }
        _ => {}
    }
}

fn show_update_ready_ui(version: &str) {
    let Some(mtm) = MainThreadMarker::new() else {
        return;
    };
    let alert = NSAlert::new(mtm);
    alert.setMessageText(&NSString::from_str(&format!("v{version} 已下载并校验完成")));
    alert.setInformativeText(&NSString::from_str(
        "新版本已通过 SHA-256 完整性校验，重启应用即可完成更新。",
    ));
    alert.addButtonWithTitle(&NSString::from_str("立即重启并更新"));
    alert.addButtonWithTitle(&NSString::from_str("稍后重启"));
    if alert.runModal() == NSAlertFirstButtonReturn {
        send_ui(UiCommand::InstallDownloadedUpdate);
    }
}

fn show_update_info_ui(title: &str, text: &str) {
    let Some(mtm) = MainThreadMarker::new() else {
        return;
    };
    let alert = NSAlert::new(mtm);
    alert.setMessageText(&NSString::from_str(title));
    alert.setInformativeText(&NSString::from_str(text));
    alert.addButtonWithTitle(&NSString::from_str("好"));
    alert.runModal();
}

fn show_update_error_ui(title: &str, text: &str) {
    let Some(mtm) = MainThreadMarker::new() else {
        return;
    };
    let alert = NSAlert::new(mtm);
    alert.setMessageText(&NSString::from_str(title));
    alert.setInformativeText(&NSString::from_str(text));
    alert.addButtonWithTitle(&NSString::from_str("好"));
    alert.runModal();
}

fn jump_to_line_ui(line: u32) {
    let Some(editor) = with_state_opt(|s| s.editor.clone()) else {
        return;
    };
    let text = editor.string().to_string();
    let mut utf16_offset = 0usize;
    for (index, segment) in text.split('\n').enumerate() {
        if index + 1 >= line as usize {
            break;
        }
        utf16_offset += segment.encode_utf16().count() + 1;
    }
    let length = text.encode_utf16().count();
    let location = utf16_offset.min(length);
    editor.setSelectedRange(objc2_foundation::NSRange::new(location, 0));
    editor.scrollRangeToVisible(objc2_foundation::NSRange::new(location, 0));
    editor
        .window()
        .map(|window| window.makeFirstResponder(Some(&editor)));
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ViewMode {
    Edit,
    Split,
    Preview,
}

#[derive(Debug, Clone)]
struct NodeInfo {
    id: i64,
    kind: &'static str,
    name: String,
    /// File path for file nodes, directory path for group nodes.
    path: Option<String>,
    index_id: Option<i64>,
    parent: Option<i64>,
}

struct CurrentPage {
    id: i64,
    path: String,
    dirty: bool,
}

#[allow(dead_code)]
struct UiState {
    bg: Background,
    app: Retained<NSApplication>,
    window: Retained<NSWindow>,
    target: Retained<ActionTarget>,
    app_delegate: Retained<AppDelegate>,
    window_delegate: Retained<WindowDelegate>,
    editor_delegate: Retained<EditorDelegate>,

    main_split: Retained<NSSplitView>,
    content_split: Retained<NSSplitView>,
    split_delegate: Retained<SplitDelegate>,
    divider_ratio: f64,
    sidebar_container: Retained<NSView>,
    outline: Retained<objc2_app_kit::NSOutlineView>,
    outline_scroll: Retained<objc2_app_kit::NSScrollView>,
    outline_source: Retained<sidebar::OutlineSource>,
    search_table: Retained<objc2_app_kit::NSTableView>,
    search_source: Retained<sidebar::SearchSource>,
    search_scroll: Retained<objc2_app_kit::NSScrollView>,
    editor: Retained<objc2_app_kit::NSTextView>,
    editor_scroll: Retained<objc2_app_kit::NSScrollView>,
    preview: Retained<objc2_app_kit::NSTextView>,
    preview_scroll: Retained<objc2_app_kit::NSScrollView>,

    search_field: Retained<NSSearchField>,
    mode_control: Retained<NSSegmentedControl>,
    save_button: Retained<NSButton>,
    mcp_button: Retained<NSButton>,
    status_label: Retained<NSTextField>,

    root: Option<PathBuf>,
    nodes: HashMap<i64, NodeInfo>,
    /// Node IDs of groups whose same-named home page is open; used for selection restoration.
    home_to_group: HashMap<i64, i64>,
    trees: Vec<CatalogTreeNode>,
    roots: Vec<i64>,
    children: HashMap<Option<i64>, Vec<i64>>,
    hits: Vec<SearchHit>,

    current: Option<CurrentPage>,
    last_saved: Option<(i64, String)>,
    mode: ViewMode,
    suppress_selection: bool,
    suppress_editor_change: bool,
    search_query: String,
    mcp: McpRuntimeStatus,
    index_status: Option<IndexerStatus>,
    auto_start: bool,
    preferred_port: u16,
    terminating: bool,
    /// True while the "pick a knowledge base" modal is on screen (prevents re-entrant prompts).
    workspace_prompt_active: bool,
    auto_check_update: bool,
    update_phase: UpdateUiPhase,
    update_version: Option<String>,
    update_message: String,
    update_is_error: bool,
}

impl UiState {
    fn build(
        mtm: MainThreadMarker,
        app: Retained<NSApplication>,
        target: Retained<ActionTarget>,
        bg: Background,
        auto_start: bool,
        preferred_port: u16,
        auto_check_update: bool,
    ) -> Result<Self> {
        let window = unsafe {
            NSWindow::initWithContentRect_styleMask_backing_defer(
                NSWindow::alloc(mtm),
                NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(1200.0, 800.0)),
                NSWindowStyleMask::Titled
                    | NSWindowStyleMask::Closable
                    | NSWindowStyleMask::Miniaturizable
                    | NSWindowStyleMask::Resizable,
                NSBackingStoreType::Buffered,
                false,
            )
        };
        unsafe { window.setReleasedWhenClosed(false) };
        window.setMinSize(NSSize::new(900.0, 600.0));
        window.setTitle(&NSString::from_str("Yania"));
        window.center();

        let content = NSView::new(mtm);
        let size = NSSize::new(1200.0, 772.0);
        content.setFrame(NSRect::new(NSPoint::new(0.0, 0.0), size));
        window.setContentView(Some(&content));

        let toolbar = NSView::new(mtm);
        toolbar.setFrame(NSRect::new(
            NSPoint::new(0.0, size.height - 44.0),
            NSSize::new(size.width, 44.0),
        ));
        toolbar.setAutoresizingMask(
            NSAutoresizingMaskOptions::ViewWidthSizable | NSAutoresizingMaskOptions::ViewMinYMargin,
        );
        content.addSubview(&toolbar);

        let status_label = NSTextField::labelWithString(&NSString::from_str("就绪"), mtm);
        status_label.setFrame(NSRect::new(
            NSPoint::new(12.0, 2.0),
            NSSize::new(size.width - 24.0, 18.0),
        ));
        status_label.setAutoresizingMask(
            NSAutoresizingMaskOptions::ViewWidthSizable | NSAutoresizingMaskOptions::ViewMaxYMargin,
        );
        status_label.setFont(Some(&NSFont::systemFontOfSize(11.0)));
        status_label.setTextColor(Some(&NSColor::secondaryLabelColor()));
        content.addSubview(&status_label);

        let main_split =
            unsafe { Retained::cast_unchecked::<NSSplitView>(YaniaSplitView::new(mtm)) };
        main_split.setVertical(true);
        main_split.setDividerStyle(objc2_app_kit::NSSplitViewDividerStyle::Thin);
        main_split.setFrame(NSRect::new(
            NSPoint::new(0.0, 22.0),
            NSSize::new(size.width, size.height - 66.0),
        ));
        main_split.setAutoresizingMask(
            NSAutoresizingMaskOptions::ViewWidthSizable
                | NSAutoresizingMaskOptions::ViewHeightSizable,
        );
        content.addSubview(&main_split);

        let sidebar_container = NSView::new(mtm);
        sidebar_container.setFrame(NSRect::new(
            NSPoint::new(0.0, 0.0),
            NSSize::new(250.0, size.height - 66.0),
        ));
        main_split.addArrangedSubview(&sidebar_container);

        let sidebar = sidebar::build(mtm, &target);
        sidebar.outline_scroll.setFrame(NSRect::new(
            NSPoint::new(0.0, 0.0),
            NSSize::new(250.0, size.height - 66.0),
        ));
        sidebar.outline_scroll.setAutoresizingMask(
            NSAutoresizingMaskOptions::ViewWidthSizable
                | NSAutoresizingMaskOptions::ViewHeightSizable,
        );
        sidebar.search_scroll.setFrame(NSRect::new(
            NSPoint::new(0.0, 0.0),
            NSSize::new(250.0, size.height - 66.0),
        ));
        sidebar.search_scroll.setAutoresizingMask(
            NSAutoresizingMaskOptions::ViewWidthSizable
                | NSAutoresizingMaskOptions::ViewHeightSizable,
        );
        sidebar_container.addSubview(&sidebar.outline_scroll);
        sidebar_container.addSubview(&sidebar.search_scroll);

        let content_split =
            unsafe { Retained::cast_unchecked::<NSSplitView>(YaniaSplitView::new(mtm)) };
        content_split.setVertical(true);
        content_split.setDividerStyle(objc2_app_kit::NSSplitViewDividerStyle::Thin);
        main_split.addArrangedSubview(&content_split);

        let editor = editor::build(mtm);
        content_split.addArrangedSubview(&editor.editor_scroll);
        content_split.addArrangedSubview(&editor.preview_scroll);

        let editor_delegate = EditorDelegate::new(mtm);
        let delegate_ref: &ProtocolObject<dyn NSTextViewDelegate> =
            ProtocolObject::from_ref(&*editor_delegate);
        editor.editor.setDelegate(Some(delegate_ref));

        let split_delegate = SplitDelegate::new(mtm);
        let split_ref: &ProtocolObject<dyn NSSplitViewDelegate> =
            ProtocolObject::from_ref(&*split_delegate);
        main_split.setDelegate(Some(split_ref));
        content_split.setDelegate(Some(split_ref));

        main_split.adjustSubviews();
        main_split.setPosition_ofDividerAtIndex(250.0, 0);
        content_split.adjustSubviews();
        content_split.setPosition_ofDividerAtIndex((size.width - 250.0) / 2.0, 0);

        // Toolbar controls. The knowledge-base root is switched only from the settings window.
        let new = toolbar_button(mtm, "新建", 4, &target);
        new.setFrame(NSRect::new(
            NSPoint::new(10.0, 8.0),
            NSSize::new(48.0, 28.0),
        ));
        toolbar.addSubview(&new);

        let search_field = NSSearchField::new(mtm);
        search_field.setFrame(NSRect::new(
            NSPoint::new(64.0, 8.0),
            NSSize::new(180.0, 28.0),
        ));
        search_field.setPlaceholderString(Some(&NSString::from_str("搜索知识库…")));
        search_field.setSendsSearchStringImmediately(true);
        search_field.setSendsWholeSearchString(false);
        search_field.setTag(8);
        unsafe {
            search_field.setTarget(Some(&target));
            search_field.setAction(Some(sel!(performAction:)));
        }
        toolbar.addSubview(&search_field);

        let mode_control = NSSegmentedControl::new(mtm);
        mode_control.setFrame(NSRect::new(
            NSPoint::new(250.0, 8.0),
            NSSize::new(150.0, 28.0),
        ));
        mode_control.setSegmentCount(3);
        mode_control.setLabel_forSegment(&NSString::from_str("编辑"), 0);
        mode_control.setLabel_forSegment(&NSString::from_str("分栏"), 1);
        mode_control.setLabel_forSegment(&NSString::from_str("预览"), 2);
        mode_control.setSelectedSegment(1);
        mode_control.setSegmentStyle(objc2_app_kit::NSSegmentStyle::Rounded);
        mode_control.setTag(9);
        unsafe {
            mode_control.setTarget(Some(&target));
            mode_control.setAction(Some(sel!(performAction:)));
        }
        toolbar.addSubview(&mode_control);

        let save_button = toolbar_button(mtm, "保存", 5, &target);
        save_button.setFrame(NSRect::new(
            NSPoint::new(406.0, 8.0),
            NSSize::new(48.0, 28.0),
        ));
        save_button.setEnabled(false);
        toolbar.addSubview(&save_button);

        let mcp_button = toolbar_button(mtm, "MCP 已停止", 7, &target);
        mcp_button.setFrame(NSRect::new(
            NSPoint::new(460.0, 8.0),
            NSSize::new(150.0, 28.0),
        ));
        mcp_button.setToolTip(Some(&NSString::from_str("查看 MCP 状态并管理 Bot 与授权")));
        toolbar.addSubview(&mcp_button);

        let bots = toolbar_button(mtm, "Bot & MCP", 7, &target);
        bots.setFrame(NSRect::new(
            NSPoint::new(616.0, 8.0),
            NSSize::new(84.0, 28.0),
        ));
        toolbar.addSubview(&bots);

        let settings_button = toolbar_button(mtm, "设置", 2, &target);
        settings_button.setFrame(NSRect::new(
            NSPoint::new(706.0, 8.0),
            NSSize::new(48.0, 28.0),
        ));
        toolbar.addSubview(&settings_button);

        let window_delegate = WindowDelegate::new(mtm);
        let win_ref: &ProtocolObject<dyn NSWindowDelegate> =
            ProtocolObject::from_ref(&*window_delegate);
        window.setDelegate(Some(win_ref));
        let app_delegate = AppDelegate::new(mtm);
        let app_ref: &ProtocolObject<dyn NSApplicationDelegate> =
            ProtocolObject::from_ref(&*app_delegate);
        app.setDelegate(Some(app_ref));

        window.makeKeyAndOrderFront(None);

        // Avoid unused "unsafe" warning for later mutation helpers.
        let _ = &sidebar;
        let _ = &editor;

        let mut state = Self {
            bg,
            app,
            window,
            target,
            app_delegate,
            window_delegate,
            editor_delegate,
            main_split,
            content_split,
            split_delegate,
            divider_ratio: 0.5,
            sidebar_container,
            outline: sidebar.outline,
            outline_scroll: sidebar.outline_scroll,
            outline_source: sidebar.outline_source,
            search_table: sidebar.search_table,
            search_source: sidebar.search_source,
            search_scroll: sidebar.search_scroll,
            editor: editor.editor,
            editor_scroll: editor.editor_scroll,
            preview: editor.preview,
            preview_scroll: editor.preview_scroll,
            search_field,
            mode_control,
            save_button,
            mcp_button,
            status_label,
            root: None,
            nodes: HashMap::new(),
            home_to_group: HashMap::new(),
            trees: Vec::new(),
            roots: Vec::new(),
            children: HashMap::new(),
            hits: Vec::new(),
            current: None,
            last_saved: None,
            mode: ViewMode::Split,
            suppress_selection: false,
            suppress_editor_change: false,
            search_query: String::new(),
            mcp: McpRuntimeStatus::stopped(0, 0),
            index_status: None,
            auto_start,
            preferred_port,
            terminating: false,
            workspace_prompt_active: false,
            auto_check_update,
            update_phase: UpdateUiPhase::Idle,
            update_version: None,
            update_message: format!("当前版本：v{}", crate::updater::current_version_string()),
            update_is_error: false,
        };
        state.apply_mode();
        Ok(state)
    }

    // ------------------------------------------------------------------
    // Model helpers used by the sidebar
    // ------------------------------------------------------------------

    fn children_ids(&self, parent: Option<i64>) -> Vec<i64> {
        self.children.get(&parent).cloned().unwrap_or_default()
    }

    fn outline_label(&self, id: i64) -> String {
        match self.nodes.get(&id) {
            Some(node) => display_node_name(&node.name).to_string(),
            None => String::new(),
        }
    }

    fn ingest_tree(&mut self, tree: Vec<CatalogTreeNode>) {
        let mut nodes = HashMap::new();
        let mut children: HashMap<Option<i64>, Vec<i64>> = HashMap::new();
        let mut home_to_group = HashMap::new();
        fn walk(
            node: &CatalogTreeNode,
            parent: Option<i64>,
            parent_path: &str,
            nodes: &mut HashMap<i64, NodeInfo>,
            children: &mut HashMap<Option<i64>, Vec<i64>>,
            home_to_group: &mut HashMap<i64, i64>,
        ) {
            let group_path = if node.kind == "group" {
                Some(if parent_path.is_empty() {
                    node.name.clone()
                } else {
                    format!("{parent_path}/{}", node.name)
                })
            } else {
                None
            };
            let info = NodeInfo {
                id: node.id,
                kind: node.kind,
                name: node.name.clone(),
                path: if node.kind == "group" {
                    group_path.clone()
                } else {
                    node.path.clone()
                },
                index_id: node.index_id,
                parent,
            };
            if let Some(index) = node.index_id {
                home_to_group.insert(index, node.id);
            }
            nodes.insert(node.id, info);
            children.entry(parent).or_default().push(node.id);
            for child in &node.children {
                let next_parent_path = group_path.as_deref().unwrap_or(parent_path);
                walk(
                    child,
                    Some(node.id),
                    next_parent_path,
                    nodes,
                    children,
                    home_to_group,
                );
            }
        }
        for node in &tree {
            walk(
                node,
                None,
                "",
                &mut nodes,
                &mut children,
                &mut home_to_group,
            );
        }
        self.roots = children.get(&None).cloned().unwrap_or_default();
        self.nodes = nodes;
        self.children = children;
        self.home_to_group = home_to_group;
        self.trees = tree;
    }

    fn id_for_page_path(&self, path: &str) -> Option<i64> {
        if let Some(id) = self.home_to_group.get(&self.page_id_for_path(path)?) {
            return Some(*id);
        }
        self.nodes
            .values()
            .find(|n| n.kind == "file" && n.path.as_deref() == Some(path))
            .map(|n| n.id)
    }

    fn page_id_for_path(&self, path: &str) -> Option<i64> {
        self.nodes
            .values()
            .find(|n| n.kind == "file" && n.path.as_deref() == Some(path))
            .map(|n| n.id)
            .or_else(|| {
                self.nodes.values().find_map(|n| {
                    if n.kind == "group" && n.index_id.is_some() && n.path.as_deref() == Some(path)
                    {
                        n.index_id
                    } else {
                        None
                    }
                })
            })
    }

    fn outline_item_id(&self, id: i64) -> i64 {
        *self.home_to_group.get(&id).unwrap_or(&id)
    }

    // ------------------------------------------------------------------
    // Commands
    // ------------------------------------------------------------------

    /// Initial layout pass used while `UiState` is still local (before it is installed in STATE).
    /// Runtime mode changes go through the borrow-safe [`apply_mode_ui`].
    fn apply_mode(&mut self) {
        let (edit_visible, preview_visible) = match self.mode {
            ViewMode::Edit => (true, false),
            ViewMode::Split => (true, true),
            ViewMode::Preview => (false, true),
        };
        self.editor_scroll.setHidden(!edit_visible);
        self.preview_scroll.setHidden(!preview_visible);
        self.mode_control.setSelectedSegment(match self.mode {
            ViewMode::Edit => 0,
            ViewMode::Split => 1,
            ViewMode::Preview => 2,
        });
        self.content_split.adjustSubviews();
        if preview_visible {
            let text = self.editor.string().to_string();
            editor::update_preview(&self.preview, &text);
        }
    }
}

pub(super) fn send_ui(command: UiCommand) {
    let result = with_state_opt(|s| s.bg.commands.try_send(command));
    if let Some(Err(err)) = result {
        set_status_ui(&format!("后台繁忙，请稍后重试: {err}"), true);
    }
}

/// Node targeted by a context-menu action: the row actually right-clicked when AppKit reports it,
/// otherwise the current selection.
fn context_node_ui() -> Option<i64> {
    let Some(outline) = with_state_opt(|s| s.outline.clone()) else {
        return None;
    };
    let row = outline.clickedRow();
    let row = if row >= 0 { row } else { outline.selectedRow() };
    if row < 0 {
        return None;
    }
    outline
        .itemAtRow(row)
        .and_then(|obj| obj.downcast_ref::<NSNumber>().map(|number| number.as_i64()))
}

fn prompt_new_root_page_ui() {
    let Some(window) = with_state_opt(|s| s.window.clone()) else {
        return;
    };
    let mtm = MainThreadMarker::from(&*window);
    let Some(rel) = prompt_text(
        mtm,
        "新建根页面",
        "相对路径（如 notes/today.md）",
        "untitled.md",
    ) else {
        return;
    };
    let rel = normalize_md_path(&rel);
    if rel.is_empty() {
        return;
    }
    send_ui(UiCommand::CreatePage { rel_path: rel });
}

fn prompt_new_child_page_ui() {
    let selected = context_node_ui();
    let dir = with_state_opt(|s| match selected.and_then(|id| s.nodes.get(&id)) {
        Some(node) => child_page_dir(node.kind, node.path.as_deref().unwrap_or(&node.name)),
        None => String::new(),
    })
    .unwrap_or_default();
    let Some(window) = with_state_opt(|s| s.window.clone()) else {
        return;
    };
    let mtm = MainThreadMarker::from(&*window);
    let Some(name) = prompt_text(mtm, "添加子页面", "页面名称（自动补 .md）", "child")
    else {
        return;
    };
    let name = normalize_md_path(&name);
    if name.is_empty() {
        return;
    }
    send_ui(UiCommand::CreatePage {
        rel_path: join_rel(&dir, &name),
    });
}

fn prompt_same_name_home_ui() {
    let Some(id) = context_node_ui() else {
        set_status_ui("请先选择一个目录", true);
        return;
    };
    let node = with_state_opt(|s| s.nodes.get(&id).cloned()).flatten();
    let Some(node) = node else {
        return;
    };
    if node.kind != "group" {
        set_status_ui("同名首页只能为目录创建", true);
        return;
    }
    if let Some(index) = node.index_id {
        send_ui(UiCommand::OpenPageAt {
            id: index,
            line: None,
        });
        return;
    }
    let Some(dir) = node.path else {
        return;
    };
    send_ui(UiCommand::CreatePage {
        rel_path: group_home_page_path(&dir),
    });
}

fn delete_selected_ui() {
    let Some(id) = context_node_ui() else {
        return;
    };
    let Some(node) = with_state_opt(|s| s.nodes.get(&id).cloned()).flatten() else {
        return;
    };
    let target_id = if node.kind == "group" {
        match node.index_id {
            Some(index) => index,
            None => {
                set_status_ui("目录没有同名首页，无法通过应用删除目录", true);
                return;
            }
        }
    } else {
        node.id
    };
    let Some(window) = with_state_opt(|s| s.window.clone()) else {
        return;
    };
    let mtm = MainThreadMarker::from(&*window);
    let alert = NSAlert::new(mtm);
    alert.setMessageText(&NSString::from_str("确认删除"));
    alert.setInformativeText(&NSString::from_str(&format!(
        "将从磁盘删除页面：{}",
        node.path.as_deref().unwrap_or(&node.name)
    )));
    alert.addButtonWithTitle(&NSString::from_str("删除"));
    alert.addButtonWithTitle(&NSString::from_str("取消"));
    if alert.runModal() == NSAlertFirstButtonReturn {
        send_ui(UiCommand::DeletePage(target_id));
    }
}

fn move_selected_ui(delta: i64) {
    let Some(id) = context_node_ui() else {
        return;
    };
    let Some((parent, siblings)) = with_state_opt(|s| {
        let node = s.nodes.get(&id)?;
        Some((node.parent, s.children_ids(node.parent)))
    })
    .flatten() else {
        return;
    };
    let Some(index) = siblings.iter().position(|sibling| *sibling == id) else {
        return;
    };
    let target_index = index as i64 + delta;
    if target_index < 0 || target_index >= siblings.len() as i64 {
        return;
    }
    let target = siblings[target_index as usize];
    let position = if delta < 0 { "before" } else { "after" };
    send_ui(UiCommand::MoveNode(crate::dao::MoveRequest {
        from_id: id,
        to_dir_id: parent,
        target_id: Some(target),
        position: Some(position.to_string()),
    }));
}

fn search_changed_ui() {
    let Some(field) = with_state_opt(|s| s.search_field.clone()) else {
        return;
    };
    let query = field.stringValue().to_string();
    with_state_mut_opt(|s| s.search_query = query.clone());
    if query.trim().is_empty() {
        with_state_mut_opt(|s| s.hits.clear());
        if let Some(table) = with_state_opt(|s| s.search_table.clone()) {
            table.reloadData();
        }
        show_search_results_ui(false);
        return;
    }
    show_search_results_ui(true);
    send_ui(UiCommand::Search {
        query,
        mode: crate::config::SearchMode::Hybrid,
    });
}

fn mode_changed_ui() {
    let Some(control) = with_state_opt(|s| s.mode_control.clone()) else {
        return;
    };
    let mode = match control.selectedSegment() {
        0 => ViewMode::Edit,
        2 => ViewMode::Preview,
        _ => ViewMode::Split,
    };
    let previous = with_state_opt(|s| s.mode).unwrap_or(ViewMode::Split);
    if previous == ViewMode::Split && mode != ViewMode::Split {
        remember_divider_ratio_ui();
    }
    with_state_mut_opt(|s| s.mode = mode);
    apply_mode_ui();
}

fn open_search_hit_ui(sender: Option<&AnyObject>) {
    let row = sender
        .and_then(|object| object.downcast_ref::<objc2_app_kit::NSTableView>())
        .map(|table| table.clickedRow())
        .unwrap_or(-1);
    let row = if row < 0 {
        with_state_opt(|s| s.search_table.clone())
            .map(|table| table.selectedRow())
            .unwrap_or(-1)
    } else {
        row
    };
    if row < 0 {
        return;
    }
    let Some(hit) = with_state_opt(|s| s.hits.get(row as usize).cloned()).flatten() else {
        return;
    };
    let id = with_state_opt(|s| s.id_for_page_path(&hit.rel_path)).flatten();
    if let Some(id) = id {
        open_page_or_confirm(id, Some(hit.start_line.max(1) as u32));
    } else {
        set_status_ui("命中页面不在当前目录树中，请刷新目录", true);
    }
}

fn trigger_reindex_ui() {
    send_ui(UiCommand::TriggerReindex);
    set_status_ui("正在重建索引…", false);
}

fn update_mcp_port_ui(port: u16) {
    with_state_mut_opt(|s| s.preferred_port = port);
    send_ui(UiCommand::UpdateMcpPort(port));
}

fn set_auto_start_ui(auto_start: bool) {
    with_state_mut_opt(|s| s.auto_start = auto_start);
    send_ui(UiCommand::SetMcpAutoStart(auto_start));
}

fn perform_action(tag: isize, sender: Option<&AnyObject>) {
    match tag {
        2 => settings::show(),
        4 => prompt_new_root_page_ui(),
        5 => save_current_ui(),
        7 => bot_window::show(),
        8 => search_changed_ui(),
        9 => mode_changed_ui(),
        10 => trigger_reindex_ui(),
        30 => prompt_new_root_page_ui(),
        31 => prompt_new_child_page_ui(),
        32 => prompt_same_name_home_ui(),
        33 => delete_selected_ui(),
        34 => move_selected_ui(-1),
        35 => move_selected_ui(1),
        40 => open_search_hit_ui(sender),
        50 => initiate_shutdown_ui(),
        51 => check_for_updates_ui(),
        _ => {}
    }
}

// ---------------------------------------------------------------------------
// Shared actions
// ---------------------------------------------------------------------------

fn install_menu_bar(mtm: MainThreadMarker, app: &NSApplication, target: &ActionTarget) {
    let main_menu = NSMenu::initWithTitle(NSMenu::alloc(mtm), &NSString::from_str("Main"));

    // Application menu.
    let app_item = NSMenuItem::new(mtm);
    let app_menu = NSMenu::initWithTitle(NSMenu::alloc(mtm), &NSString::from_str("Yania"));
    add_menu_item(
        mtm,
        &app_menu,
        "关于 Yania",
        Some(sel!(orderFrontStandardAboutPanel:)),
        "",
        None,
    );
    add_tagged_item(mtm, &app_menu, "检查更新…", "", 51, target);
    app_menu.addItem(&NSMenuItem::separatorItem(mtm));
    add_menu_item(
        mtm,
        &app_menu,
        "设置…",
        Some(sel!(performAction:)),
        ",",
        Some(target),
    );
    let settings_item = app_menu.itemAtIndex(app_menu.numberOfItems() - 1);
    settings_item.map(|item| item.setTag(2));
    app_menu.addItem(&NSMenuItem::separatorItem(mtm));
    add_menu_item(mtm, &app_menu, "隐藏 Yania", Some(sel!(hide:)), "h", None);
    add_menu_item(
        mtm,
        &app_menu,
        "隐藏其他",
        Some(sel!(hideOtherApplications:)),
        "",
        None,
    );
    app_menu.addItem(&NSMenuItem::separatorItem(mtm));
    add_menu_item(
        mtm,
        &app_menu,
        "退出 Yania",
        Some(sel!(performAction:)),
        "q",
        Some(target),
    );
    let quit_item = app_menu.itemAtIndex(app_menu.numberOfItems() - 1);
    quit_item.map(|item| item.setTag(50));
    app_item.setSubmenu(Some(&app_menu));
    main_menu.addItem(&app_item);

    // File menu.
    let file_item = NSMenuItem::new(mtm);
    let file_menu = NSMenu::initWithTitle(NSMenu::alloc(mtm), &NSString::from_str("文件"));
    add_tagged_item(mtm, &file_menu, "新建页面…", "n", 4, target);
    add_tagged_item(mtm, &file_menu, "保存", "s", 5, target);
    file_item.setSubmenu(Some(&file_menu));
    main_menu.addItem(&file_item);

    // Edit menu — nil targets traverse the responder chain, so NSTextView fields get native
    // undo/redo/cut/copy/paste/select-all for free.
    let edit_item = NSMenuItem::new(mtm);
    let edit_menu = NSMenu::initWithTitle(NSMenu::alloc(mtm), &NSString::from_str("编辑"));
    add_menu_item(mtm, &edit_menu, "撤销", Some(sel!(undo:)), "z", None);
    add_menu_item(mtm, &edit_menu, "重做", Some(sel!(redo:)), "Z", None);
    edit_menu.addItem(&NSMenuItem::separatorItem(mtm));
    add_menu_item(mtm, &edit_menu, "剪切", Some(sel!(cut:)), "x", None);
    add_menu_item(mtm, &edit_menu, "复制", Some(sel!(copy:)), "c", None);
    add_menu_item(mtm, &edit_menu, "粘贴", Some(sel!(paste:)), "v", None);
    add_menu_item(mtm, &edit_menu, "全选", Some(sel!(selectAll:)), "a", None);
    edit_item.setSubmenu(Some(&edit_menu));
    main_menu.addItem(&edit_item);

    // Window menu.
    let window_item = NSMenuItem::new(mtm);
    let window_menu = NSMenu::initWithTitle(NSMenu::alloc(mtm), &NSString::from_str("窗口"));
    add_menu_item(
        mtm,
        &window_menu,
        "最小化",
        Some(sel!(performMiniaturize:)),
        "m",
        None,
    );
    add_menu_item(
        mtm,
        &window_menu,
        "缩放",
        Some(sel!(performZoom:)),
        "",
        None,
    );
    window_menu.addItem(&NSMenuItem::separatorItem(mtm));
    add_menu_item(
        mtm,
        &window_menu,
        "全部置于最前",
        Some(sel!(arrangeInFront:)),
        "",
        None,
    );
    window_item.setSubmenu(Some(&window_menu));
    main_menu.addItem(&window_item);
    app.setWindowsMenu(Some(&window_menu));

    app.setMainMenu(Some(&main_menu));
}

fn add_menu_item(
    mtm: MainThreadMarker,
    menu: &NSMenu,
    title: &str,
    action: Option<objc2::runtime::Sel>,
    key: &str,
    target: Option<&ActionTarget>,
) {
    let item = unsafe {
        NSMenuItem::initWithTitle_action_keyEquivalent(
            NSMenuItem::alloc(mtm),
            &NSString::from_str(title),
            action,
            &NSString::from_str(key),
        )
    };
    if let Some(target) = target {
        unsafe { item.setTarget(Some(target)) };
    }
    menu.addItem(&item);
}

fn add_tagged_item(
    mtm: MainThreadMarker,
    menu: &NSMenu,
    title: &str,
    key: &str,
    tag: isize,
    target: &ActionTarget,
) {
    let item = unsafe {
        NSMenuItem::initWithTitle_action_keyEquivalent(
            NSMenuItem::alloc(mtm),
            &NSString::from_str(title),
            Some(sel!(performAction:)),
            &NSString::from_str(key),
        )
    };
    item.setTag(tag);
    unsafe { item.setTarget(Some(target)) };
    menu.addItem(&item);
}

fn toolbar_button(
    mtm: MainThreadMarker,
    title: &str,
    tag: isize,
    target: &ActionTarget,
) -> Retained<NSButton> {
    let button = unsafe {
        NSButton::buttonWithTitle_target_action(
            &NSString::from_str(title),
            Some(target),
            Some(sel!(performAction:)),
            mtm,
        )
    };
    button.setTag(tag);
    button.setBezelStyle(objc2_app_kit::NSBezelStyle::Automatic);
    button.setControlSize(objc2_app_kit::NSControlSize::Regular);
    button
}

pub(super) fn prompt_text(
    mtm: MainThreadMarker,
    title: &str,
    info: &str,
    default: &str,
) -> Option<String> {
    let alert = NSAlert::new(mtm);
    alert.setMessageText(&NSString::from_str(title));
    alert.setInformativeText(&NSString::from_str(info));
    alert.addButtonWithTitle(&NSString::from_str("确定"));
    alert.addButtonWithTitle(&NSString::from_str("取消"));
    let field = NSTextField::textFieldWithString(&NSString::from_str(default), mtm);
    field.setFrame(NSRect::new(
        NSPoint::new(0.0, 0.0),
        NSSize::new(340.0, 24.0),
    ));
    alert.setAccessoryView(Some(&field));
    if alert.runModal() == NSAlertFirstButtonReturn {
        let value = field.stringValue().to_string();
        if value.trim().is_empty() {
            None
        } else {
            Some(value.trim().to_string())
        }
    } else {
        None
    }
}

fn normalize_md_path(input: &str) -> String {
    let trimmed = input.trim().trim_start_matches('/');
    if trimmed.is_empty() || trimmed.contains("..") || trimmed.contains('\\') {
        return String::new();
    }
    if trimmed.to_ascii_lowercase().ends_with(".md")
        || trimmed.to_ascii_lowercase().ends_with(".markdown")
    {
        trimmed.to_string()
    } else {
        format!("{trimmed}.md")
    }
}

fn join_rel(dir: &str, name: &str) -> String {
    if dir.is_empty() {
        name.to_string()
    } else {
        format!("{}/{}", dir.trim_end_matches('/'), name)
    }
}

/// Open a catalog node from a tree selection. Groups open their same-named home page.
pub(crate) fn open_outline_node(id: i64) {
    let (suppressed, node) = with_state_opt(|s| (s.suppress_selection, s.nodes.get(&id).cloned()))
        .unwrap_or((false, None));
    if suppressed {
        return;
    }
    let Some(node) = node else {
        return;
    };
    if node.kind == "group" && node.index_id.is_none() {
        let Some(outline) = with_state_opt(|s| s.outline.clone()) else {
            return;
        };
        let item: Retained<AnyObject> = unsafe { Retained::cast_unchecked(NSNumber::new_i64(id)) };
        unsafe { outline.expandItem(Some(&item)) };
        set_status_ui("该目录尚未创建同名首页", false);
        return;
    }
    let target = if node.kind == "group" {
        node.index_id
    } else {
        Some(node.id)
    };
    if let Some(target) = target {
        open_page_or_confirm(target, None);
    }
}

// ---------------------------------------------------------------------------
// Objective-C action target and delegates
// ---------------------------------------------------------------------------

#[derive(Debug)]
pub(crate) struct EmptyIvars;

define_class!(
    #[unsafe(super = objc2_foundation::NSObject)]
    #[thread_kind = objc2::MainThreadOnly]
    #[ivars = EmptyIvars]
    #[name = "YaniaActionTarget"]
    pub(crate) struct ActionTarget;

    unsafe impl NSObjectProtocol for ActionTarget {}

    impl ActionTarget {
        #[unsafe(method(performAction:))]
        fn perform_action(&self, sender: Option<&AnyObject>) {
            let tag = sender
                .and_then(|obj| obj.downcast_ref::<NSControl>())
                .map(|control| control.tag())
                .unwrap_or(-1);
            perform_action(tag, sender);
        }

        #[unsafe(method(menuAction:))]
        fn menu_action(&self, sender: Option<&AnyObject>) {
            let tag = sender
                .and_then(|obj| obj.downcast_ref::<NSMenuItem>())
                .map(|item| item.tag())
                .unwrap_or(-1);
            perform_action(tag, sender);
        }
    }
);

impl ActionTarget {
    fn new(mtm: MainThreadMarker) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(EmptyIvars);
        unsafe { msg_send![super(this), init] }
    }
}

define_class!(
    #[unsafe(super = objc2_foundation::NSObject)]
    #[thread_kind = objc2::MainThreadOnly]
    #[ivars = EmptyIvars]
    #[name = "YaniaAppDelegate"]
    struct AppDelegate;

    unsafe impl NSObjectProtocol for AppDelegate {}

    unsafe impl NSApplicationDelegate for AppDelegate {
        #[unsafe(method(applicationShouldTerminateAfterLastWindowClosed:))]
        fn should_terminate_after_last_window(&self, _app: &NSApplication) -> bool {
            false
        }

        #[unsafe(method(applicationShouldTerminate:))]
        fn should_terminate(&self, _app: &NSApplication) -> NSApplicationTerminateReply {
            let terminating = with_state_opt(|s| s.terminating).unwrap_or(true);
            if !terminating {
                initiate_shutdown_ui();
            }
            if terminating {
                NSApplicationTerminateReply::TerminateNow
            } else {
                NSApplicationTerminateReply::TerminateCancel
            }
        }
    }
);

impl AppDelegate {
    fn new(mtm: MainThreadMarker) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(EmptyIvars);
        unsafe { msg_send![super(this), init] }
    }
}

define_class!(
    #[unsafe(super = objc2_foundation::NSObject)]
    #[thread_kind = objc2::MainThreadOnly]
    #[ivars = EmptyIvars]
    #[name = "YaniaWindowDelegate"]
    struct WindowDelegate;

    unsafe impl NSObjectProtocol for WindowDelegate {}

    unsafe impl NSWindowDelegate for WindowDelegate {
        #[unsafe(method(windowShouldClose:))]
        fn window_should_close(&self, _sender: &NSWindow) -> bool {
            initiate_shutdown_ui();
            false
        }
    }
);

impl WindowDelegate {
    fn new(mtm: MainThreadMarker) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(EmptyIvars);
        unsafe { msg_send![super(this), init] }
    }
}

define_class!(
    #[unsafe(super = objc2_foundation::NSObject)]
    #[thread_kind = objc2::MainThreadOnly]
    #[ivars = EmptyIvars]
    #[name = "YaniaEditorDelegate"]
    struct EditorDelegate;

    unsafe impl NSObjectProtocol for EditorDelegate {}
    unsafe impl NSTextDelegate for EditorDelegate {
        // `textDidChange:` belongs to `NSTextDelegate`; objc2 validates protocol methods against
        // the impl block they are declared in, so it must live here rather than in the
        // `NSTextViewDelegate` block.
        #[unsafe(method(textDidChange:))]
        fn text_did_change(&self, _notification: &NSNotification) {
            mark_dirty_ui();
        }
    }

    unsafe impl NSTextViewDelegate for EditorDelegate {}
);

impl EditorDelegate {
    fn new(mtm: MainThreadMarker) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(EmptyIvars);
        unsafe { msg_send![super(this), init] }
    }
}

// ---------------------------------------------------------------------------
// Split view: a wider grab area with a hairline divider drawn inside it
// ---------------------------------------------------------------------------

define_class!(
    #[unsafe(super = NSSplitView)]
    #[thread_kind = objc2::MainThreadOnly]
    #[ivars = EmptyIvars]
    #[name = "YaniaSplitView"]
    struct YaniaSplitView;

    unsafe impl NSObjectProtocol for YaniaSplitView {}

    impl YaniaSplitView {
        /// A 6pt divider gives the mouse a comfortable target while the visible line stays 1pt.
        #[unsafe(method(dividerThickness))]
        fn divider_thickness(&self) -> f64 {
            6.0
        }

        #[unsafe(method(drawDividerInRect:))]
        fn draw_divider_in_rect(&self, rect: NSRect) {
            let line = if self.isVertical() {
                NSRect::new(
                    NSPoint::new(rect.origin.x + (rect.size.width - 1.0) / 2.0, rect.origin.y),
                    NSSize::new(1.0, rect.size.height),
                )
            } else {
                NSRect::new(
                    NSPoint::new(rect.origin.x, rect.origin.y + (rect.size.height - 1.0) / 2.0),
                    NSSize::new(rect.size.width, 1.0),
                )
            };
            NSColor::separatorColor().setFill();
            NSRectFill(line);
        }
    }
);

impl YaniaSplitView {
    fn new(mtm: MainThreadMarker) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(EmptyIvars);
        unsafe { msg_send![super(this), init] }
    }
}

define_class!(
    #[unsafe(super = objc2_foundation::NSObject)]
    #[thread_kind = objc2::MainThreadOnly]
    #[ivars = EmptyIvars]
    #[name = "YaniaSplitDelegate"]
    struct SplitDelegate;

    unsafe impl NSObjectProtocol for SplitDelegate {}

    unsafe impl NSSplitViewDelegate for SplitDelegate {
        #[unsafe(method(splitView:canCollapseSubview:))]
        fn split_view_can_collapse(&self, _split: &NSSplitView, _subview: &NSView) -> bool {
            false
        }

        #[unsafe(method(splitView:constrainMinCoordinate:ofSubviewAt:))]
        fn split_view_constrain_min(
            &self,
            _split: &NSSplitView,
            proposed: f64,
            _divider: NSInteger,
        ) -> f64 {
            180.0_f64.max(proposed)
        }

        #[unsafe(method(splitView:constrainMaxCoordinate:ofSubviewAt:))]
        fn split_view_constrain_max(
            &self,
            split: &NSSplitView,
            proposed: f64,
            _divider: NSInteger,
        ) -> f64 {
            let total = split.bounds().size.width;
            // Main sidebar may not exceed half the window; editor/preview each keep >= 180pt.
            let is_main = with_state_opt(|s| {
                std::ptr::eq(
                    &*s.main_split as *const NSSplitView,
                    split as *const NSSplitView,
                )
            })
            .unwrap_or(false);
            let limit = if is_main {
                (total * 0.5).max(180.0)
            } else {
                (total - 180.0 - split.dividerThickness()).max(180.0)
            };
            proposed.min(limit)
        }

        #[unsafe(method(splitView:effectiveRect:forDrawnRect:ofDividerAtIndex:))]
        fn split_view_effective_rect(
            &self,
            split: &NSSplitView,
            proposed: NSRect,
            drawn: NSRect,
            _divider: NSInteger,
        ) -> NSRect {
            let mut rect = proposed;
            if split.isVertical() {
                if rect.size.width < 12.0 {
                    rect.origin.x -= (12.0 - rect.size.width) / 2.0;
                    rect.size.width = 12.0;
                }
            } else if rect.size.height < 12.0 {
                rect.origin.y -= (12.0 - rect.size.height) / 2.0;
                rect.size.height = 12.0;
            }
            let _ = drawn;
            rect
        }

        #[unsafe(method(splitViewDidResizeSubviews:))]
        fn split_view_did_resize(&self, _notification: &NSNotification) {
            // Record the editor/preview ratio only while both panes are live, and only through a
            // short borrow; divider dragging can re-enter layout repeatedly.
            let Some((split, editor, mode)) =
                with_state_opt(|s| (s.content_split.clone(), s.editor_scroll.clone(), s.mode))
            else {
                return;
            };
            if mode != ViewMode::Split {
                return;
            }
            let views = split.arrangedSubviews();
            if views.count() < 2 {
                return;
            }
            let first = views.objectAtIndex(0);
            let editor_view: &NSView = &editor;
            if !std::ptr::eq(first.as_ref(), editor_view) {
                return;
            }
            let available = split.bounds().size.width - split.dividerThickness();
            if available > 1.0 {
                let ratio = (first.frame().size.width / available).clamp(0.05, 0.95);
                with_state_mut_opt(|s| s.divider_ratio = ratio);
            }
        }
    }
);

impl SplitDelegate {
    fn new(mtm: MainThreadMarker) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(EmptyIvars);
        unsafe { msg_send![super(this), init] }
    }
}

// Re-exported for settings/bot/consent modules, which share the same command channel.
pub(crate) fn send_command(command: UiCommand) {
    send_ui(command);
}

/// Paths shown in the ACL scope combo box (empty string means the entire knowledge base).
pub(crate) fn catalog_scope_options() -> Vec<String> {
    with_state(|s| {
        let mut values: Vec<String> = s
            .nodes
            .values()
            .filter_map(|node| node.path.clone())
            .collect();
        values.sort();
        values.dedup();
        values
    })
}

pub(crate) fn scope_for_text(text: &str) -> crate::auth::policy::ScopeType {
    use crate::auth::policy::ScopeType;
    let text = text.trim().trim_start_matches('/');
    if text.is_empty() || text == "全部" {
        return ScopeType::All;
    }
    let is_file = with_state(|s| {
        s.nodes
            .values()
            .any(|node| node.kind == "file" && node.path.as_deref() == Some(text))
    });
    if is_file || text.to_ascii_lowercase().ends_with(".md") {
        ScopeType::File(text.to_string())
    } else {
        ScopeType::Group(text.trim_end_matches('/').to_string())
    }
}

pub(crate) fn config_root() -> Option<PathBuf> {
    with_state(|s| s.root.clone())
}

pub(crate) fn current_port() -> Option<u16> {
    with_state(|s| s.mcp.bind.map(|b| b.port()).or(Some(s.preferred_port)))
}

pub(crate) fn auto_start_enabled() -> bool {
    with_state(|s| s.auto_start)
}

pub(crate) fn auto_check_update_enabled() -> bool {
    with_state_opt(|s| s.auto_check_update).unwrap_or(false)
}

pub(crate) fn set_auto_check_update(enabled: bool) {
    with_state_mut_opt(|s| s.auto_check_update = enabled);
    send_ui(UiCommand::SetAutoCheckUpdate(enabled));
}

pub(crate) fn update_phase_now() -> UpdateUiPhase {
    with_state_opt(|s| s.update_phase).unwrap_or_default()
}

pub(crate) fn update_status_text() -> String {
    with_state_opt(|s| s.update_message.clone()).unwrap_or_default()
}

pub(crate) fn update_status_is_error() -> bool {
    with_state_opt(|s| s.update_is_error).unwrap_or(false)
}

pub(crate) fn current_version_label() -> String {
    format!("当前版本：v{}", crate::updater::current_version_string())
}

pub(crate) fn cancel_update_download() {
    send_ui(UiCommand::CancelUpdateDownload);
}

pub(crate) fn install_downloaded_update() {
    send_ui(UiCommand::InstallDownloadedUpdate);
}

pub(crate) fn request_update_check() {
    check_for_updates_ui();
}

pub(crate) fn current_mcp_running() -> bool {
    with_state(|s| s.mcp.running)
}

pub(crate) fn set_auto_start(auto_start: bool) {
    set_auto_start_ui(auto_start);
}

pub(crate) fn set_mcp_port(port: u16) {
    update_mcp_port_ui(port);
}

pub(crate) fn reindex() {
    trigger_reindex_ui();
}

pub(crate) fn show_status(message: &str, is_error: bool) {
    set_status_ui(message, is_error);
}

pub(crate) fn root_label() -> String {
    config_root()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|| "未打开知识库".to_string())
}

pub(crate) fn resolve_consent(
    consent_id: String,
    approve: bool,
    choice: UiBotChoice,
    rules: Vec<crate::auth::policy::AclRule>,
) {
    send_command(UiCommand::ResolveOAuthConsent {
        consent_id,
        approve,
        bot_choice: choice,
        rules,
    });
}
