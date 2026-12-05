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
    NSAlert, NSAlertFirstButtonReturn, NSApplication, NSApplicationActivationPolicy,
    NSApplicationDelegate, NSApplicationTerminateReply, NSAutoresizingMaskOptions,
    NSBackingStoreType, NSButton, NSColor, NSControl, NSFont, NSMenu, NSMenuItem, NSModalResponse,
    NSModalResponseOK, NSOpenPanel, NSSearchField, NSSegmentedControl, NSSplitView, NSTextDelegate,
    NSTextField, NSTextViewDelegate, NSView, NSWindow, NSWindowDelegate, NSWindowStyleMask,
};
use objc2_foundation::{MainThreadMarker, NSOperationQueue};
use objc2_foundation::{NSNotification, NSNumber, NSPoint, NSRect, NSSize, NSString};

use crate::catalog::CatalogTreeNode;
use crate::config::YaniaConfig;
use crate::error::{Result, YaniaError};
use crate::indexer::worker::IndexerStatus;
use crate::store::repo::SearchHit;

use super::Background;
use super::{EventQueue, McpRuntimeStatus, UiBotChoice, UiCommand, UiEvent, UiNotifier};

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

pub fn run_native_app(initial_config: YaniaConfig) -> Result<()> {
    let mtm = MainThreadMarker::new().ok_or_else(|| {
        YaniaError::Internal("the native UI must be started from the main thread".into())
    })?;

    let auto_start = initial_config.mcp.auto_start;
    let preferred_port = initial_config.mcp.bind.port();
    let bg = super::spawn_background(initial_config)?;
    let app = NSApplication::sharedApplication(mtm);
    app.setActivationPolicy(NSApplicationActivationPolicy::Regular);

    let target = ActionTarget::new(mtm);
    install_menu_bar(mtm, &app, &target);

    let state = UiState::build(mtm, app.clone(), target, bg, auto_start, preferred_port)?;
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
    let has_state = STATE.with(|cell| cell.borrow().is_some());
    if !has_state {
        return;
    }
    let events = with_state_mut(|s| s.bg.queue.drain());
    for event in events {
        with_state_mut(|s| s.handle_event(event));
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
}

impl UiState {
    fn build(
        mtm: MainThreadMarker,
        app: Retained<NSApplication>,
        target: Retained<ActionTarget>,
        bg: Background,
        auto_start: bool,
        preferred_port: u16,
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

        let main_split = NSSplitView::new(mtm);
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

        let content_split = NSSplitView::new(mtm);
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

        main_split.adjustSubviews();
        main_split.setPosition_ofDividerAtIndex(250.0, 0);
        content_split.adjustSubviews();
        content_split.setPosition_ofDividerAtIndex((size.width - 250.0) / 2.0, 0);

        // Toolbar controls.
        let open = toolbar_button(mtm, "打开", 1, &target);
        open.setFrame(NSRect::new(
            NSPoint::new(10.0, 8.0),
            NSSize::new(48.0, 28.0),
        ));
        toolbar.addSubview(&open);
        let new = toolbar_button(mtm, "新建", 4, &target);
        new.setFrame(NSRect::new(
            NSPoint::new(64.0, 8.0),
            NSSize::new(48.0, 28.0),
        ));
        toolbar.addSubview(&new);

        let search_field = NSSearchField::new(mtm);
        search_field.setFrame(NSRect::new(
            NSPoint::new(118.0, 8.0),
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
            NSPoint::new(304.0, 8.0),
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
            NSPoint::new(460.0, 8.0),
            NSSize::new(48.0, 28.0),
        ));
        save_button.setEnabled(false);
        toolbar.addSubview(&save_button);

        let mcp_button = toolbar_button(mtm, "MCP 已停止", 7, &target);
        mcp_button.setFrame(NSRect::new(
            NSPoint::new(514.0, 8.0),
            NSSize::new(150.0, 28.0),
        ));
        mcp_button.setToolTip(Some(&NSString::from_str("查看 MCP 状态并管理 Bot 与授权")));
        toolbar.addSubview(&mcp_button);

        let bots = toolbar_button(mtm, "Bot & MCP", 7, &target);
        bots.setFrame(NSRect::new(
            NSPoint::new(670.0, 8.0),
            NSSize::new(84.0, 28.0),
        ));
        toolbar.addSubview(&bots);

        let settings_button = toolbar_button(mtm, "设置", 2, &target);
        settings_button.setFrame(NSRect::new(
            NSPoint::new(760.0, 8.0),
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
            Some(node) if node.kind == "group" => {
                if node.index_id.is_some() {
                    format!("▸ {}  ·  首页", node.name)
                } else {
                    format!("▸ {}", node.name)
                }
            }
            Some(node) => node.name.clone(),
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

    fn select_current(&mut self) {
        let Some(page) = self.current.as_ref() else {
            return;
        };
        let id = self.outline_item_id(page.id);
        let item = unsafe { Retained::cast_unchecked::<AnyObject>(NSNumber::new_i64(id)) };
        let row = unsafe { self.outline.rowForItem(Some(&item)) };
        self.suppress_selection = true;
        if row >= 0 {
            let indexes = objc2_foundation::NSIndexSet::indexSetWithIndex(row as usize);
            self.outline
                .selectRowIndexes_byExtendingSelection(&indexes, false);
            self.outline.scrollRowToVisible(row);
        } else {
            unsafe { self.outline.deselectAll(None) };
        }
        self.suppress_selection = false;
    }

    // ------------------------------------------------------------------
    // Commands
    // ------------------------------------------------------------------

    fn send(&self, command: UiCommand) {
        if let Err(err) = self.bg.commands.try_send(command) {
            self.set_status(&format!("后台繁忙，请稍后重试: {err}"), true);
        }
    }

    fn open_page_or_confirm(&mut self, id: i64, line: Option<u32>) {
        if self.current.as_ref().is_some_and(|c| c.dirty) {
            let response = self.ask_unsaved();
            if response == NSAlertFirstButtonReturn {
                self.save_current();
                self.send(UiCommand::OpenPageAt { id, line });
            } else if response == objc2_app_kit::NSAlertSecondButtonReturn {
                self.send(UiCommand::OpenPageAt { id, line });
            } else {
                self.select_current();
                return;
            }
        } else {
            self.send(UiCommand::OpenPageAt { id, line });
        }
    }

    fn ask_unsaved(&self) -> NSModalResponse {
        let mtm = MainThreadMarker::from(&*self.window);
        let alert = NSAlert::new(mtm);
        alert.setMessageText(&NSString::from_str("当前页面尚未保存"));
        alert.setInformativeText(&NSString::from_str("是否保存修改后再打开其他页面？"));
        alert.addButtonWithTitle(&NSString::from_str("保存并打开"));
        alert.addButtonWithTitle(&NSString::from_str("不保存"));
        alert.addButtonWithTitle(&NSString::from_str("取消"));
        alert.runModal()
    }

    fn save_current(&mut self) {
        let Some(page) = self.current.as_ref() else {
            return;
        };
        let content = self.editor.string().to_string();
        self.last_saved = Some((page.id, content.clone()));
        self.send(UiCommand::SavePage {
            id: page.id,
            content,
        });
        self.set_status("正在保存…", false);
    }

    fn mark_dirty(&mut self) {
        if self.suppress_editor_change {
            return;
        }
        if let Some(page) = self.current.as_mut() {
            if !page.dirty {
                page.dirty = true;
                self.update_title();
            }
        }
        if self.mode != ViewMode::Edit {
            self.refresh_preview();
        }
        self.save_button.setEnabled(self.current.is_some());
    }

    fn refresh_preview(&self) {
        let text = self.editor.string().to_string();
        editor::update_preview(&self.preview, &text);
    }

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
            self.refresh_preview();
        }
    }

    fn update_title(&self) {
        let dir = self
            .root
            .as_ref()
            .and_then(|p| p.file_name())
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_else(|| "Yania".to_string());
        let page = self
            .current
            .as_ref()
            .map(|p| p.path.clone())
            .unwrap_or_default();
        let dirty = if self.current.as_ref().is_some_and(|p| p.dirty) {
            " — 未保存"
        } else {
            ""
        };
        let title = if page.is_empty() {
            format!("Yania — {dir}{dirty}")
        } else {
            format!("Yania — {dir} — {page}{dirty}")
        };
        let _ = page;
        self.window.setTitle(&NSString::from_str(&title));
    }

    fn set_status(&self, message: &str, is_error: bool) {
        self.status_label
            .setStringValue(&NSString::from_str(message));
        let color = if is_error {
            NSColor::systemRedColor()
        } else {
            NSColor::secondaryLabelColor()
        };
        self.status_label.setTextColor(Some(&color));
    }

    fn update_mcp_controls(&mut self) {
        let title = if self.mcp.running {
            match self.mcp.bind {
                Some(bind) => format!("MCP {}:{}", bind.ip(), bind.port()),
                None => "MCP 运行中".to_string(),
            }
        } else {
            "MCP 已停止".to_string()
        };
        self.mcp_button.setTitle(&NSString::from_str(&title));
        let counts = format!(
            "MCP {} · 已索引 {} 文件 / {} 分块",
            if self.mcp.running {
                "运行中"
            } else {
                "已停止"
            },
            self.mcp.indexed_files,
            self.mcp.indexed_chunks
        );
        if !self.terminating {
            self.set_status(&counts, false);
        }
    }

    // ------------------------------------------------------------------
    // Event application
    // ------------------------------------------------------------------

    fn handle_event(&mut self, event: UiEvent) {
        match event {
            UiEvent::WorkspaceReady { root, .. } => {
                self.root = Some(root);
                self.update_title();
                self.set_status("知识库已打开", false);
            }
            UiEvent::TreeUpdated(tree) => {
                self.ingest_tree(tree);
                sidebar::reload(&self.outline, &self.search_table);
                self.select_current();
                self.update_title();
            }
            UiEvent::PageLoaded { record, line } => {
                let content = record.content.clone();
                self.current = Some(CurrentPage {
                    id: record.id,
                    path: record.path.clone(),
                    dirty: false,
                });
                self.last_saved = Some((record.id, content.clone()));
                self.suppress_editor_change = true;
                self.editor.setString(&NSString::from_str(&content));
                self.suppress_editor_change = false;
                self.save_button.setEnabled(true);
                self.update_title();
                self.select_current();
                if self.mode != ViewMode::Edit {
                    self.refresh_preview();
                }
                if let Some(line) = line {
                    self.mode = ViewMode::Split;
                    self.apply_mode();
                    self.jump_to_line(line);
                }
                self.set_status(&format!("已打开 {}", record.path), false);
            }
            UiEvent::PageSaved { id } => {
                let matches = self.current.as_ref().is_some_and(|p| p.id == id);
                if matches {
                    let unchanged = self.last_saved.as_ref().is_some_and(|(saved_id, content)| {
                        *saved_id == id && self.editor.string().to_string() == *content
                    });
                    if unchanged {
                        if let Some(page) = self.current.as_mut() {
                            page.dirty = false;
                        }
                        self.update_title();
                    }
                    self.set_status("已保存", false);
                }
            }
            UiEvent::SearchResults { query, hits } => {
                if query != self.search_query {
                    return;
                }
                self.hits = hits;
                self.search_table.reloadData();
                self.show_search_results(!self.hits.is_empty() || !query.trim().is_empty());
            }
            UiEvent::McpStatusChanged(status) => {
                self.mcp = status;
                self.update_mcp_controls();
                bot_window::handle_event(&UiEvent::McpStatusChanged(status));
            }
            UiEvent::IndexStatusChanged(status) => {
                self.mcp.indexed_files = status.indexed_files;
                self.mcp.indexed_chunks = status.indexed_chunks;
                self.index_status = Some(status);
                self.update_mcp_controls();
            }
            UiEvent::BotsLoaded(_)
            | UiEvent::BotDetailLoaded(_)
            | UiEvent::SecretKeyCreated { .. } => {
                bot_window::handle_event(&event);
            }
            UiEvent::OAuthConsentRequested(data) => {
                consent::show(data);
            }
            UiEvent::Toast { message, is_error } => {
                self.set_status(&message, is_error);
            }
            UiEvent::ShutdownComplete => {
                self.app.terminate(None);
            }
        }
    }

    fn jump_to_line(&self, line: u32) {
        let text = self.editor.string().to_string();
        let mut utf16_offset = 0usize;
        for (index, segment) in text.split('\n').enumerate() {
            if index + 1 >= line as usize {
                break;
            }
            utf16_offset += segment.encode_utf16().count() + 1;
        }
        let length = text.encode_utf16().count();
        let location = utf16_offset.min(length);
        self.editor
            .setSelectedRange(objc2_foundation::NSRange::new(location, 0));
        self.editor
            .scrollRangeToVisible(objc2_foundation::NSRange::new(location, 0));
        self.editor
            .window()
            .map(|w| w.makeFirstResponder(Some(&self.editor)));
    }

    fn show_search_results(&mut self, show: bool) {
        self.outline_scroll.setHidden(show);
        self.search_scroll.setHidden(!show);
    }

    fn initiate_shutdown(&mut self) {
        if self.terminating {
            return;
        }
        self.terminating = true;
        self.set_status("正在保存并退出…", false);
        self.send(UiCommand::Shutdown);
    }

    // ------------------------------------------------------------------
    // Actions
    // ------------------------------------------------------------------

    fn action(&mut self, tag: isize, sender: Option<&AnyObject>) {
        match tag {
            1 => self.choose_root(),
            2 => settings::show(),
            4 => self.prompt_new_root_page(),
            5 => self.save_current(),
            7 => bot_window::show(),
            8 => self.search_changed(),
            9 => self.mode_changed(),
            10 => self.trigger_reindex(),
            30 => self.prompt_new_root_page(),
            31 => self.prompt_new_child_page(),
            32 => self.prompt_same_name_home(),
            33 => self.delete_selected(),
            34 => self.move_selected(-1),
            35 => self.move_selected(1),
            40 => self.open_search_hit(sender),
            50 => self.initiate_shutdown(),
            _ => {}
        }
    }

    fn choose_root(&mut self) {
        let mtm = MainThreadMarker::from(&*self.window);
        let panel = NSOpenPanel::openPanel(mtm);
        panel.setCanChooseDirectories(true);
        panel.setCanChooseFiles(false);
        panel.setAllowsMultipleSelection(false);
        panel.setMessage(Some(&NSString::from_str("选择知识库目录")));
        if panel.runModal() == NSModalResponseOK {
            if let Some(url) = panel.URLs().iter().next() {
                if let Some(path) = url.path() {
                    self.send(UiCommand::OpenWorkspace(PathBuf::from(path.to_string())));
                }
            }
        }
    }

    fn prompt_new_root_page(&mut self) {
        let mtm = MainThreadMarker::from(&*self.window);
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
        self.send(UiCommand::CreatePage { rel_path: rel });
    }

    fn prompt_new_child_page(&mut self) {
        let selected = self.selected_node();
        let (dir, suggestion) = match selected.and_then(|id| self.nodes.get(&id)) {
            Some(node) if node.kind == "group" => (
                node.path.clone().unwrap_or_default(),
                "child.md".to_string(),
            ),
            Some(node) => {
                let parent = node
                    .path
                    .as_deref()
                    .and_then(|p| p.rsplit_once('/'))
                    .map(|(dir, _)| dir.to_string())
                    .unwrap_or_default();
                (parent, "child.md".to_string())
            }
            None => (String::new(), "untitled.md".to_string()),
        };
        let mtm = MainThreadMarker::from(&*self.window);
        let Some(name) = prompt_text(mtm, "添加子页面", "文件名", &suggestion) else {
            return;
        };
        let name = normalize_md_path(&name);
        if name.is_empty() {
            return;
        }
        let rel = join_rel(&dir, &name);
        self.send(UiCommand::CreatePage { rel_path: rel });
    }

    fn prompt_same_name_home(&mut self) {
        let Some(id) = self.selected_node() else {
            self.set_status("请先选择一个目录", true);
            return;
        };
        let Some(node) = self.nodes.get(&id) else {
            return;
        };
        if node.kind != "group" {
            self.set_status("同名首页只能为目录创建", true);
            return;
        }
        if node.index_id.is_some() {
            self.send(UiCommand::OpenPageAt {
                id: node.index_id.unwrap(),
                line: None,
            });
            return;
        }
        let Some(dir) = node.path.clone() else {
            return;
        };
        let leaf = dir.rsplit('/').next().unwrap_or(&dir);
        let rel = format!("{dir}/{leaf}.md");
        self.send(UiCommand::CreatePage { rel_path: rel });
    }

    fn delete_selected(&mut self) {
        let Some(id) = self.selected_node() else {
            return;
        };
        let Some(node) = self.nodes.get(&id).cloned() else {
            return;
        };
        let target_id = if node.kind == "group" {
            match node.index_id {
                Some(index) => index,
                None => {
                    self.set_status("目录没有同名首页，无法通过应用删除目录", true);
                    return;
                }
            }
        } else {
            node.id
        };
        let mtm = MainThreadMarker::from(&*self.window);
        let alert = NSAlert::new(mtm);
        alert.setMessageText(&NSString::from_str("确认删除"));
        alert.setInformativeText(&NSString::from_str(&format!(
            "将从磁盘删除页面：{}",
            node.path.as_deref().unwrap_or(&node.name)
        )));
        alert.addButtonWithTitle(&NSString::from_str("删除"));
        alert.addButtonWithTitle(&NSString::from_str("取消"));
        if alert.runModal() == NSAlertFirstButtonReturn {
            self.send(UiCommand::DeletePage(target_id));
        }
    }

    fn move_selected(&mut self, delta: i64) {
        let Some(id) = self.selected_node() else {
            return;
        };
        let Some(node) = self.nodes.get(&id) else {
            return;
        };
        let parent = node.parent;
        let siblings = self.children_ids(parent);
        let Some(index) = siblings.iter().position(|s| *s == id) else {
            return;
        };
        let target_index = index as i64 + delta;
        if target_index < 0 || target_index >= siblings.len() as i64 {
            return;
        }
        let target = siblings[target_index as usize];
        let position = if delta < 0 { "before" } else { "after" };
        self.send(UiCommand::MoveNode(crate::dao::MoveRequest {
            from_id: id,
            to_dir_id: parent,
            target_id: Some(target),
            position: Some(position.to_string()),
        }));
    }

    fn selected_node(&self) -> Option<i64> {
        let row = self.outline.selectedRow();
        if row < 0 {
            return None;
        }
        self.outline
            .itemAtRow(row)
            .and_then(|obj| obj.downcast_ref::<NSNumber>().map(|n| n.as_i64()))
    }

    fn search_changed(&mut self) {
        self.search_query = self.search_field.stringValue().to_string();
        if self.search_query.trim().is_empty() {
            self.hits.clear();
            self.search_table.reloadData();
            self.show_search_results(false);
            return;
        }
        self.show_search_results(true);
        self.send(UiCommand::Search {
            query: self.search_query.clone(),
            mode: crate::config::SearchMode::Hybrid,
        });
    }

    fn mode_changed(&mut self) {
        self.mode = match self.mode_control.selectedSegment() {
            0 => ViewMode::Edit,
            2 => ViewMode::Preview,
            _ => ViewMode::Split,
        };
        self.apply_mode();
    }

    fn open_search_hit(&mut self, sender: Option<&AnyObject>) {
        let row = sender
            .and_then(|s| s.downcast_ref::<objc2_app_kit::NSTableView>())
            .map(|table| table.clickedRow())
            .unwrap_or(-1);
        let row = if row < 0 {
            self.search_table.selectedRow()
        } else {
            row
        };
        if row < 0 {
            return;
        }
        let Some(hit) = self.hits.get(row as usize).cloned() else {
            return;
        };
        if let Some(id) = self.id_for_page_path(&hit.rel_path) {
            self.open_page_or_confirm(id, Some(hit.start_line.max(1) as u32));
        } else {
            self.set_status("命中页面不在当前目录树中，请刷新目录", true);
        }
    }

    fn trigger_reindex(&mut self) {
        self.send(UiCommand::TriggerReindex);
        self.set_status("正在重建索引…", false);
    }

    fn update_mcp_port(&mut self, port: u16) {
        self.preferred_port = port;
        self.send(UiCommand::UpdateMcpPort(port));
    }

    fn set_auto_start(&mut self, auto_start: bool) {
        self.auto_start = auto_start;
        self.send(UiCommand::SetMcpAutoStart(auto_start));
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
    add_tagged_item(mtm, &file_menu, "打开目录…", "o", 1, target);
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
    with_state_mut(|s| {
        if s.suppress_selection {
            return;
        }
        let Some(node) = s.nodes.get(&id).cloned() else {
            return;
        };
        let target = if node.kind == "group" {
            match node.index_id {
                Some(index) => Some(index),
                None => {
                    let item =
                        unsafe { Retained::cast_unchecked::<AnyObject>(NSNumber::new_i64(id)) };
                    unsafe { s.outline.expandItem(Some(&item)) };
                    s.set_status("该目录尚未创建同名首页", false);
                    None
                }
            }
        } else {
            Some(node.id)
        };
        if let Some(target) = target {
            s.open_page_or_confirm(target, None);
        }
    });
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
            with_state_mut(|s| s.action(tag, sender));
        }

        #[unsafe(method(menuAction:))]
        fn menu_action(&self, sender: Option<&AnyObject>) {
            let tag = sender
                .and_then(|obj| obj.downcast_ref::<NSMenuItem>())
                .map(|item| item.tag())
                .unwrap_or(-1);
            with_state_mut(|s| s.action(tag, sender));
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
            let terminating = with_state_mut(|s| {
                if s.terminating {
                    true
                } else {
                    s.initiate_shutdown();
                    false
                }
            });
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
            with_state_mut(|s| s.initiate_shutdown());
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
    unsafe impl NSTextDelegate for EditorDelegate {}

    unsafe impl NSTextViewDelegate for EditorDelegate {
        #[unsafe(method(textDidChange:))]
        fn text_did_change(&self, _notification: &NSNotification) {
            with_state_mut(|s| s.mark_dirty());
        }
    }
);

impl EditorDelegate {
    fn new(mtm: MainThreadMarker) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(EmptyIvars);
        unsafe { msg_send![super(this), init] }
    }
}

// Re-exported for settings/bot/consent modules, which share the same command channel.
pub(crate) fn send_command(command: UiCommand) {
    with_state(|s| s.send(command));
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

pub(crate) fn current_mcp_running() -> bool {
    with_state(|s| s.mcp.running)
}

pub(crate) fn set_auto_start(auto_start: bool) {
    with_state_mut(|s| s.set_auto_start(auto_start));
}

pub(crate) fn set_mcp_port(port: u16) {
    with_state_mut(|s| s.update_mcp_port(port));
}

pub(crate) fn reindex() {
    with_state_mut(|s| s.trigger_reindex());
}

pub(crate) fn show_status(message: &str, is_error: bool) {
    with_state(|s| s.set_status(message, is_error));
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
