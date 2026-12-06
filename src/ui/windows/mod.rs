//! Windows Win32 implementation (Milestone 4).
//!
//! The window graph lives in a thread-local [`UiState`] touched only by the OS main thread.
//! Background work is posted into the shared [`EventQueue`]; the notifier wakes the UI thread
//! with `PostMessageW(WM_APP_UI_WAKE)`, and the main window drains the queue and refreshes native
//! controls. No file, SQLite, LanceDB or ONNX work happens on this thread.

mod bot_dialog;
mod consent;
mod editor;
mod settings;
mod sidebar;
mod util;

use std::cell::RefCell;
use std::collections::HashMap;
use std::ffi::c_void;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicIsize, Ordering};

use windows::Win32::Foundation::HINSTANCE;
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{COLOR_WINDOW, GetSysColor, HFONT};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Controls::{
    EM_SETSEL, ICC_LISTVIEW_CLASSES, ICC_STANDARD_CLASSES, ICC_TAB_CLASSES, ICC_TREEVIEW_CLASSES,
    INITCOMMONCONTROLSEX, InitCommonControlsEx,
};
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, GetDpiForWindow, SetProcessDpiAwarenessContext,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{GetFocus, SetFocus};
use windows::Win32::UI::Shell::{
    FOS_FORCEFILESYSTEM, FOS_PICKFOLDERS, FileOpenDialog, IFileOpenDialog, SIGDN_FILESYSPATH,
};
use windows::Win32::UI::WindowsAndMessaging::{
    ACCEL, ACCEL_VIRT_FLAGS, AppendMenuW, CREATESTRUCTW, CW_USEDEFAULT, CreateAcceleratorTableW,
    CreateMenu, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyMenu, DestroyWindow,
    DispatchMessageW, FCONTROL, FVIRTKEY, GWLP_USERDATA, GetCursorPos, GetMessageW,
    GetWindowLongPtrW, HACCEL, HMENU, IDC_ARROW, IDCANCEL, IDI_APPLICATION, IDNO, IDYES,
    LoadCursorW, LoadIconW, MB_ICONINFORMATION, MB_YESNO, MB_YESNOCANCEL, MF_POPUP, MF_SEPARATOR,
    MF_STRING, MINMAXINFO, MSG, MessageBoxW, PostMessageW, PostQuitMessage, RegisterClassW,
    SW_HIDE, SW_SHOW, SW_SHOWNORMAL, SWP_NOZORDER, SendMessageW, SetForegroundWindow, SetMenu,
    SetWindowLongPtrW, SetWindowPos, ShowWindow, TranslateAcceleratorW, TranslateMessage, WM_APP,
    WM_CLOSE, WM_COMMAND, WM_DESTROY, WM_DPICHANGED, WM_GETMINMAXINFO, WM_LBUTTONUP, WM_MOUSEMOVE,
    WM_NOTIFY, WM_SIZE, WNDCLASSW, WS_CAPTION, WS_EX_DLGMODALFRAME, WS_OVERLAPPEDWINDOW, WS_POPUP,
    WS_SYSMENU,
};
use windows::Win32::UI::WindowsAndMessaging::{DestroyAcceleratorTable, WS_EX_APPWINDOW};
use windows::core::BOOL;

use crate::catalog::CatalogTreeNode;
use crate::config::YaniaConfig;
use crate::error::{Result, YaniaError};
use crate::indexer::worker::IndexerStatus;
use crate::store::repo::SearchHit;

use super::{
    Background, EventQueue, McpRuntimeStatus, UiBotChoice, UiCommand, UiEvent, UiNotifier,
    UpdateUiPhase, child_page_dir, display_node_name, format_download_progress,
    group_home_page_path,
};

// ---------------------------------------------------------------------------
// Control / menu identifiers
// ---------------------------------------------------------------------------

pub(super) const ID_NEW_ROOT: u16 = 101;
pub(super) const ID_SAVE: u16 = 102;
pub(super) const ID_SETTINGS: u16 = 103;
pub(super) const ID_SEARCH: u16 = 104;
pub(super) const ID_MODE_EDIT: u16 = 105;
pub(super) const ID_MODE_SPLIT: u16 = 106;
pub(super) const ID_MODE_PREVIEW: u16 = 107;
pub(super) const ID_BOTS: u16 = 108;
pub(super) const ID_REINDEX: u16 = 109;
pub(super) const ID_QUIT: u16 = 110;

pub(super) const ID_UNDO: u16 = 120;
pub(super) const ID_REDO: u16 = 121;
pub(super) const ID_CUT: u16 = 122;
pub(super) const ID_COPY: u16 = 123;
pub(super) const ID_PASTE: u16 = 124;
pub(super) const ID_SELECT_ALL: u16 = 125;
pub(super) const ID_ABOUT: u16 = 126;
pub(super) const ID_CHECK_UPDATE: u16 = 127;

pub(super) const ID_TREE: u16 = 200;
pub(super) const ID_LIST: u16 = 201;
pub(super) const ID_EDITOR: u16 = 202;
pub(super) const ID_PREVIEW: u16 = 203;
pub(super) const ID_STATUS: u16 = 204;

pub(super) const ID_CTX_NEW_ROOT: u16 = 300;
pub(super) const ID_CTX_NEW_CHILD: u16 = 301;
pub(super) const ID_CTX_HOME: u16 = 302;
pub(super) const ID_CTX_DELETE: u16 = 303;
pub(super) const ID_CTX_UP: u16 = 304;
pub(super) const ID_CTX_DOWN: u16 = 305;

pub(super) const WM_APP_UI_WAKE: u32 = WM_APP + 1;
const CLASS_NAME: windows::core::PCWSTR = windows::core::w!("YaniaMainWindow");

static UI_HWND: AtomicIsize = AtomicIsize::new(0);

// ---------------------------------------------------------------------------
// Entry point + wake primitive
// ---------------------------------------------------------------------------

pub fn make_notifier(queue: Arc<EventQueue>) -> UiNotifier {
    UiNotifier::new(
        queue,
        Arc::new(|| {
            let raw = UI_HWND.load(Ordering::SeqCst);
            if raw != 0 {
                let _ = unsafe {
                    PostMessageW(
                        Some(HWND(raw as *mut c_void)),
                        WM_APP_UI_WAKE,
                        WPARAM(0),
                        LPARAM(0),
                    )
                };
            }
        }),
    )
}

pub fn run_native_app(
    initial_config: YaniaConfig,
    config_path: PathBuf,
    initial_root_reason: Option<String>,
) -> Result<()> {
    let auto_start = initial_config.mcp.auto_start;
    let preferred_port = initial_config.mcp.bind.port();
    let auto_check_update = initial_config.update.auto_check;
    let bg = super::spawn_background(initial_config, config_path, initial_root_reason)?;

    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let controls = INITCOMMONCONTROLSEX {
            dwSize: std::mem::size_of::<INITCOMMONCONTROLSEX>() as u32,
            dwICC: windows::Win32::UI::Controls::INITCOMMONCONTROLSEX_ICC(
                ICC_TREEVIEW_CLASSES.0
                    | ICC_LISTVIEW_CLASSES.0
                    | ICC_TAB_CLASSES.0
                    | ICC_STANDARD_CLASSES.0,
            ),
        };
        let _ = InitCommonControlsEx(&controls);
        if !editor::init() {
            return Err(YaniaError::Internal(
                "Msftedit.dll (RichEdit 4.1) is unavailable on this Windows installation".into(),
            ));
        }
        let instance = GetModuleHandleW(None)
            .map_err(|e| YaniaError::Internal(format!("GetModuleHandleW failed: {e}")))?;
        let instance = HINSTANCE(instance.0);
        // Prefer the icon compiled from `build/yania.rc` (resource ID 1 by the executable's
        // module); fall back to the stock application icon when the resource is absent (e.g.
        // an `rc.exe`-less build).
        let app_icon = LoadIconW(Some(instance), windows::core::PCWSTR(1 as *const u16))
            .or_else(|_| LoadIconW(None, IDI_APPLICATION))
            .unwrap_or_default();
        let class = WNDCLASSW {
            style: windows::Win32::UI::WindowsAndMessaging::CS_HREDRAW
                | windows::Win32::UI::WindowsAndMessaging::CS_VREDRAW,
            lpfnWndProc: Some(main_wndproc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: instance,
            hIcon: app_icon,
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            hbrBackground: util::window_background(),
            lpszMenuName: windows::core::PCWSTR::null(),
            lpszClassName: CLASS_NAME,
        };
        RegisterClassW(&class);
        let title = util::wide("Yania");
        let hwnd = CreateWindowExW(
            WS_EX_APPWINDOW,
            CLASS_NAME,
            util::pwstr(&title),
            WS_OVERLAPPEDWINDOW,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            1200,
            800,
            None,
            None,
            Some(instance),
            None,
        )
        .map_err(|e| YaniaError::Internal(format!("failed to create the main window: {e}")))?;
        let state = UiState::build(
            hwnd,
            instance,
            bg,
            auto_start,
            preferred_port,
            auto_check_update,
        )?;
        let font = state.font;
        STATE.with(|cell| {
            *cell.borrow_mut() = Some(state);
        });
        let accel = with_state(|s| s.accel).flatten().unwrap_or_default();
        let _ = ShowWindow(hwnd, SW_SHOWNORMAL);
        let _ = font;
        // The background controller starts before the window exists; a wake posted during that
        // window is dropped by `make_notifier`. Drain once so startup events (initial workspace or
        // the "choose a directory" prompt) are never lost.
        drain_pending();
        let mut message = MSG::default();
        while GetMessageW(&mut message, None, 0, 0).0 > 0 {
            if TranslateAcceleratorW(hwnd, accel, &message) == 0 {
                let _ = TranslateMessage(&message);
                DispatchMessageW(&message);
            }
        }
    }
    Ok(())
}

pub fn drain_pending() {
    let events = with_state_mut(|s| s.bg.queue.drain()).unwrap_or_default();
    for event in events {
        match event {
            UiEvent::OAuthConsentRequested(data) => {
                consent::show(data);
            }
            UiEvent::BotsLoaded(_)
            | UiEvent::BotDetailLoaded(_)
            | UiEvent::SecretKeyCreated { .. } => {
                bot_dialog::handle_event(&event);
            }
            UiEvent::McpStatusChanged(status) => {
                with_state_mut(|s| s.mcp = status);
                update_mcp_controls_now();
                bot_dialog::handle_event(&UiEvent::McpStatusChanged(status));
            }
            UiEvent::ShutdownComplete => {
                let hwnd = with_state(|s| s.hwnd).unwrap_or_default();
                if !hwnd.0.is_null() {
                    let _ = unsafe { DestroyWindow(hwnd) };
                }
            }
            other => {
                apply_event(other);
                apply_pending_views();
            }
        }
    }
}

thread_local! {
    static STATE: RefCell<Option<UiState>> = const { RefCell::new(None) };
}

pub(super) fn with_state<R>(f: impl FnOnce(&UiState) -> R) -> Option<R> {
    STATE.with(|cell| cell.borrow().as_ref().map(f))
}

pub(super) fn with_state_mut<R>(f: impl FnOnce(&mut UiState) -> R) -> Option<R> {
    STATE.with(|cell| cell.borrow_mut().as_mut().map(f))
}

/// Copyable snapshot of the native handles needed for layout and chrome updates. Taking this
/// snapshot releases the `RefCell` borrow before any `SetWindowPos` / `SendMessageW` can re-enter a
/// window procedure (WM_SIZE, EN_CHANGE, list notifications, ...).
#[derive(Clone, Copy)]
struct Chrome {
    hwnd: HWND,
    tree: HWND,
    list: HWND,
    edit: HWND,
    preview: HWND,
    search_field: HWND,
    status: HWND,
    new_button: HWND,
    edit_mode_button: HWND,
    split_mode_button: HWND,
    preview_mode_button: HWND,
    save_button: HWND,
    mcp_button: HWND,
    bots_button: HWND,
    settings_button: HWND,
    mode: ViewMode,
    dpi: u32,
}

fn chrome_now() -> Option<Chrome> {
    with_state(|s| Chrome {
        hwnd: s.hwnd,
        tree: s.tree,
        list: s.list,
        edit: s.edit,
        preview: s.preview,
        search_field: s.search_field,
        status: s.status,
        new_button: s.new_button,
        edit_mode_button: s.edit_mode_button,
        split_mode_button: s.split_mode_button,
        preview_mode_button: s.preview_mode_button,
        save_button: s.save_button,
        mcp_button: s.mcp_button,
        bots_button: s.bots_button,
        settings_button: s.settings_button,
        mode: s.mode,
        dpi: s.dpi,
    })
}

fn layout_ui(c: Chrome) {
    let rect = unsafe { util::client_rect(c.hwnd) };
    let s = |v: i32| util::scale(c.dpi, v);
    let top = s(44);
    let status_height = s(22);
    let width = (rect.right - rect.left).max(s(900));
    let height = (rect.bottom - rect.top).max(s(600));
    let content_height = (height - top - status_height).max(1);
    let sidebar_width = s(250);
    unsafe {
        util::move_child(c.new_button, s(10), s(8), s(48), s(28));
        util::move_child(c.search_field, s(64), s(8), s(180), s(28));
        util::move_child(c.edit_mode_button, s(250), s(8), s(46), s(28));
        util::move_child(c.split_mode_button, s(300), s(8), s(46), s(28));
        util::move_child(c.preview_mode_button, s(350), s(8), s(46), s(28));
        util::move_child(c.save_button, s(402), s(8), s(48), s(28));
        util::move_child(c.mcp_button, s(456), s(8), s(150), s(28));
        util::move_child(c.bots_button, s(614), s(8), s(84), s(28));
        util::move_child(c.settings_button, s(704), s(8), s(48), s(28));
        util::move_child(
            c.status,
            s(8),
            height - status_height + s(2),
            width - s(16),
            status_height - s(2),
        );
        util::move_child(
            c.tree,
            s(4),
            top + s(4),
            sidebar_width - s(8),
            content_height - s(8),
        );
        util::move_child(
            c.list,
            s(4),
            top + s(4),
            sidebar_width - s(8),
            content_height - s(8),
        );
    }
    layout_content_ui(c, width, top, content_height, sidebar_width);
}

fn layout_content_ui(c: Chrome, width: i32, top: i32, height: i32, sidebar: i32) {
    let s = |v: i32| util::scale(c.dpi, v);
    let x = sidebar + s(4);
    let total = (width - x - s(4)).max(1);
    // Keep this in sync with `UiState::layout_content`: the 8px DPI-scaled gap is the splitter
    // grab area, and single-pane modes move the hidden pane to a 0x0 rect so no line remains.
    let gap = s(8);
    match c.mode {
        ViewMode::Edit => unsafe {
            util::move_child(c.edit, x, top + s(4), total, height - s(8));
            util::move_child(c.preview, 0, 0, 0, 0);
        },
        ViewMode::Preview => unsafe {
            util::move_child(c.preview, x, top + s(4), total, height - s(8));
            util::move_child(c.edit, 0, 0, 0, 0);
        },
        ViewMode::Split => {
            let available = (total - gap).max(1);
            let min_panel = s(180).min((available / 2).max(1));
            let editor = (available / 2).max(min_panel).min(available - min_panel);
            unsafe {
                util::move_child(c.edit, x, top + s(4), editor, height - s(8));
                util::move_child(
                    c.preview,
                    x + editor + gap,
                    top + s(4),
                    total - editor - gap,
                    height - s(8),
                );
            }
        }
    }
}

fn refresh_preview_ui(c: Chrome) {
    let content = unsafe { editor::text(c.edit) };
    unsafe { editor::set_preview(c.preview, &content) };
}

fn apply_mode_ui(c: Chrome) {
    let (edit_visible, preview_visible) = match c.mode {
        ViewMode::Edit => (true, false),
        ViewMode::Split => (true, true),
        ViewMode::Preview => (false, true),
    };
    unsafe {
        let _ = ShowWindow(c.edit, if edit_visible { SW_SHOW } else { SW_HIDE });
        let _ = ShowWindow(c.preview, if preview_visible { SW_SHOW } else { SW_HIDE });
    }
    let rect = unsafe { util::client_rect(c.hwnd) };
    let width = (rect.right - rect.left).max(1);
    let height = (rect.bottom - rect.top).max(1);
    layout_content_ui(
        c,
        width,
        util::scale(c.dpi, 44),
        (height - util::scale(c.dpi, 66)).max(1),
        util::scale(c.dpi, 250),
    );
    if preview_visible {
        refresh_preview_ui(c);
    }
}

fn title_now() -> String {
    with_state(|s| {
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
    })
    .unwrap_or_else(|| "Yania".to_string())
}

fn update_title_now() {
    let Some(hwnd) = with_state(|s| s.hwnd) else {
        return;
    };
    let title = title_now();
    unsafe { util::set_window_text(hwnd, &title) };
}

fn set_status_now(message: &str, is_error: bool) {
    let _ = is_error;
    let Some(status) = with_state(|s| s.status) else {
        return;
    };
    unsafe { util::set_window_text(status, message) };
}

fn update_mcp_controls_now() {
    let Some((button, mcp, terminating)) = with_state(|s| (s.mcp_button, s.mcp, s.terminating))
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
    unsafe { util::set_window_text(button, &title) };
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
        set_status_now(&counts, false);
    }
}

fn show_search_results_now(show: bool) {
    let Some((tree, list)) = with_state(|s| (s.tree, s.list)) else {
        return;
    };
    unsafe {
        let _ = ShowWindow(tree, if show { SW_HIDE } else { SW_SHOW });
        let _ = ShowWindow(list, if show { SW_SHOW } else { SW_HIDE });
    }
}

pub(super) fn send_command(command: UiCommand) {
    let result = with_state(|s| s.bg.commands.try_send(command));
    if let Some(Err(err)) = result {
        set_status_now(&format!("后台繁忙，请稍后重试: {err}"), true);
    }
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
    path: Option<String>,
    index_id: Option<i64>,
    parent: Option<i64>,
}

struct CurrentPage {
    id: i64,
    path: String,
    dirty: bool,
}

pub(super) struct UiState {
    bg: Background,
    hwnd: HWND,
    instance: HINSTANCE,
    font: HFONT,
    dpi: u32,
    accel: Option<HACCEL>,
    menu: HMENU,

    tree: HWND,
    list: HWND,
    context_menu: HMENU,
    edit: HWND,
    preview: HWND,
    search_field: HWND,
    status: HWND,
    new_button: HWND,
    edit_mode_button: HWND,
    split_mode_button: HWND,
    preview_mode_button: HWND,
    save_button: HWND,
    mcp_button: HWND,
    bots_button: HWND,
    settings_button: HWND,

    root: Option<PathBuf>,
    nodes: HashMap<i64, NodeInfo>,
    home_to_group: HashMap<i64, i64>,
    trees: Vec<CatalogTreeNode>,
    roots: Vec<i64>,
    children: HashMap<Option<i64>, Vec<i64>>,
    hits: Vec<SearchHit>,
    tree_items: HashMap<i64, windows::Win32::UI::Controls::HTREEITEM>,

    current: Option<CurrentPage>,
    last_saved: Option<(i64, String)>,
    mode: ViewMode,
    suppress_selection: bool,
    suppress_editor_change: bool,
    search_query: String,
    pending_tree_reload: bool,
    pending_search_reload: bool,
    pending_select: bool,
    mcp: McpRuntimeStatus,
    index_status: Option<IndexerStatus>,
    auto_start: bool,
    preferred_port: u16,
    terminating: bool,
    /// True while the "pick a knowledge base" prompt is on screen (prevents re-entrant prompts).
    workspace_prompt_active: bool,
    auto_check_update: bool,
    update_phase: UpdateUiPhase,
    update_version: Option<String>,
    update_message: String,
    update_is_error: bool,
    drag_source: Option<i64>,
    drag_image: Option<windows::Win32::UI::Controls::HIMAGELIST>,
}

impl UiState {
    fn build(
        hwnd: HWND,
        instance: HINSTANCE,
        bg: Background,
        auto_start: bool,
        preferred_port: u16,
        auto_check_update: bool,
    ) -> Result<Self> {
        let dpi = unsafe { GetDpiForWindow(hwnd) }.max(96);
        let font = unsafe { util::make_font(dpi, 14, false) };
        let view = unsafe { sidebar::build(hwnd, font) };
        let edit_views = unsafe { editor::build(hwnd, font) };
        let search_field = unsafe { util::edit(hwnd, "", ID_SEARCH, font, false) };
        let placeholder = util::wide("搜索知识库…");
        unsafe {
            // EM_SETCUEBANNER: grey prompt text inside an empty edit control.
            SendMessageW(
                search_field,
                0x1501,
                Some(WPARAM(1)),
                Some(LPARAM(placeholder.as_ptr() as isize)),
            );
        }
        let status = unsafe { util::static_text(hwnd, "就绪", ID_STATUS, font) };
        let buttons = unsafe {
            (
                util::button(hwnd, "新建", ID_NEW_ROOT, font),
                util::button(hwnd, "编辑", ID_MODE_EDIT, font),
                util::button(hwnd, "分栏", ID_MODE_SPLIT, font),
                util::button(hwnd, "预览", ID_MODE_PREVIEW, font),
                util::button(hwnd, "保存", ID_SAVE, font),
                util::button(hwnd, "MCP 已停止", ID_BOTS, font),
                util::button(hwnd, "Bot & MCP", ID_BOTS, font),
                util::button(hwnd, "设置", ID_SETTINGS, font),
            )
        };
        unsafe { util::enable(buttons.4, false) };
        let (menu, accel) = unsafe { install_menu(hwnd) };
        unsafe { apply_dark_mode(hwnd) };

        UI_HWND.store(hwnd.0 as isize, Ordering::SeqCst);
        let mut state = Self {
            bg,
            hwnd,
            instance,
            font,
            dpi,
            accel: Some(accel),
            menu,
            tree: view.tree,
            list: view.list,
            context_menu: view.context_menu,
            edit: edit_views.edit,
            preview: edit_views.preview,
            search_field,
            status,
            new_button: buttons.0,
            edit_mode_button: buttons.1,
            split_mode_button: buttons.2,
            preview_mode_button: buttons.3,
            save_button: buttons.4,
            mcp_button: buttons.5,
            bots_button: buttons.6,
            settings_button: buttons.7,
            root: None,
            nodes: HashMap::new(),
            home_to_group: HashMap::new(),
            trees: Vec::new(),
            roots: Vec::new(),
            children: HashMap::new(),
            hits: Vec::new(),
            tree_items: HashMap::new(),
            current: None,
            last_saved: None,
            mode: ViewMode::Split,
            suppress_selection: false,
            suppress_editor_change: false,
            search_query: String::new(),
            pending_tree_reload: false,
            pending_search_reload: false,
            pending_select: false,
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
            drag_source: None,
            drag_image: None,
        };
        unsafe { state.layout() };
        state.apply_mode();
        Ok(state)
    }

    // ------------------------------------------------------------------
    // Model helpers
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
    // Layout and chrome
    // ------------------------------------------------------------------

    unsafe fn layout(&mut self) {
        let rect = unsafe { util::client_rect(self.hwnd) };
        let dpi = self.dpi;
        let s = |v: i32| util::scale(dpi, v);
        let top = s(44);
        let status_height = s(22);
        let width = (rect.right - rect.left).max(s(900));
        let height = (rect.bottom - rect.top).max(s(600));
        let content_height = (height - top - status_height).max(1);
        let sidebar_width = s(250);
        unsafe {
            util::move_child(self.new_button, s(10), s(8), s(48), s(28));
            util::move_child(self.search_field, s(64), s(8), s(180), s(28));
            util::move_child(self.edit_mode_button, s(250), s(8), s(46), s(28));
            util::move_child(self.split_mode_button, s(300), s(8), s(46), s(28));
            util::move_child(self.preview_mode_button, s(350), s(8), s(46), s(28));
            util::move_child(self.save_button, s(402), s(8), s(48), s(28));
            util::move_child(self.mcp_button, s(456), s(8), s(150), s(28));
            util::move_child(self.bots_button, s(614), s(8), s(84), s(28));
            util::move_child(self.settings_button, s(704), s(8), s(48), s(28));
            util::move_child(
                self.status,
                s(8),
                height - status_height + s(2),
                width - s(16),
                status_height - s(2),
            );
            util::move_child(
                self.tree,
                s(4),
                top + s(4),
                sidebar_width - s(8),
                content_height - s(8),
            );
            util::move_child(
                self.list,
                s(4),
                top + s(4),
                sidebar_width - s(8),
                content_height - s(8),
            );
        }
        self.layout_content(width, top, content_height, sidebar_width);
    }

    fn layout_content(&self, width: i32, top: i32, height: i32, sidebar: i32) {
        let dpi = self.dpi;
        let s = |v: i32| util::scale(dpi, v);
        let x = sidebar + s(4);
        let total = (width - x - s(4)).max(1);
        // The splitter gap is the grab area; keep it DPI-scaled and never leave a zero-width
        // divider in single-pane modes (the hidden pane is moved to a 0x0 rect).
        let gap = s(8);
        match self.mode {
            ViewMode::Edit => unsafe {
                util::move_child(self.edit, x, top + s(4), total, height - s(8));
                util::move_child(self.preview, 0, 0, 0, 0);
            },
            ViewMode::Preview => unsafe {
                util::move_child(self.preview, x, top + s(4), total, height - s(8));
                util::move_child(self.edit, 0, 0, 0, 0);
            },
            ViewMode::Split => {
                let available = (total - gap).max(1);
                let min_panel = s(180).min((available / 2).max(1));
                let editor = (available / 2).max(min_panel).min(available - min_panel);
                unsafe {
                    util::move_child(self.edit, x, top + s(4), editor, height - s(8));
                    util::move_child(
                        self.preview,
                        x + editor + gap,
                        top + s(4),
                        total - editor - gap,
                        height - s(8),
                    );
                }
            }
        }
    }

    fn apply_mode(&mut self) {
        let (edit_visible, preview_visible) = match self.mode {
            ViewMode::Edit => (true, false),
            ViewMode::Split => (true, true),
            ViewMode::Preview => (false, true),
        };
        unsafe {
            let _ = ShowWindow(self.edit, if edit_visible { SW_SHOW } else { SW_HIDE });
            let _ = ShowWindow(
                self.preview,
                if preview_visible { SW_SHOW } else { SW_HIDE },
            );
        }
        let rect = unsafe { util::client_rect(self.hwnd) };
        let width = (rect.right - rect.left).max(1);
        let height = (rect.bottom - rect.top).max(1);
        self.layout_content(
            width,
            util::scale(self.dpi, 44),
            (height - util::scale(self.dpi, 66)).max(1),
            util::scale(self.dpi, 250),
        );
        if preview_visible {
            self.refresh_preview();
        }
    }

    fn refresh_preview(&self) {
        let content = unsafe { editor::text(self.edit) };
        unsafe { editor::set_preview(self.preview, &content) };
    }

    // ------------------------------------------------------------------
    // Commands / events
    // ------------------------------------------------------------------

    fn all_controls(&self) -> Vec<HWND> {
        let mut controls = vec![
            self.tree,
            self.list,
            self.search_field,
            self.status,
            self.new_button,
            self.edit_mode_button,
            self.split_mode_button,
            self.preview_mode_button,
            self.save_button,
            self.mcp_button,
            self.bots_button,
            self.settings_button,
        ];
        controls.push(self.edit);
        controls.push(self.preview);
        controls
    }

    unsafe fn cleanup(&mut self) {
        UI_HWND.store(0, Ordering::SeqCst);
        if let Some(accel) = self.accel.take() {
            unsafe {
                let _ = DestroyAcceleratorTable(accel);
            }
        }
        unsafe {
            sidebar::destroy(&sidebar::Views {
                tree: self.tree,
                list: self.list,
                context_menu: self.context_menu,
            });
            if !self.menu.0.is_null() {
                let _ = DestroyMenu(self.menu);
            }
            let mut font = self.font;
            util::destroy_font(&mut font);
        }
    }
}

// ---------------------------------------------------------------------------
// Event application (all native calls happen after the RefCell borrow is released)
// ---------------------------------------------------------------------------

fn apply_event(event: UiEvent) {
    match event {
        UiEvent::WorkspaceRequired { reason } => {
            let text =
                reason.unwrap_or_else(|| "首次使用，请选择本地 Markdown 知识库目录".to_string());
            set_status_now(&text, true);
            update_title_now();
            prompt_for_workspace(&text);
        }
        UiEvent::WorkspaceReady { root, .. } => {
            with_state_mut(|s| s.root = Some(root));
            update_title_now();
            set_status_now("知识库已打开", false);
        }
        UiEvent::TreeUpdated(tree) => {
            with_state_mut(|s| {
                s.ingest_tree(tree);
                s.pending_tree_reload = true;
                s.pending_search_reload = true;
            });
            update_title_now();
        }
        UiEvent::PageLoaded { record, line } => {
            let content = record.content.clone();
            with_state_mut(|s| {
                s.current = Some(CurrentPage {
                    id: record.id,
                    path: record.path.clone(),
                    dirty: false,
                });
                s.last_saved = Some((record.id, content.clone()));
                s.suppress_editor_change = true;
                s.pending_select = true;
                if line.is_some() {
                    s.mode = ViewMode::Split;
                }
            });
            let edit = with_state(|s| s.edit).unwrap_or_default();
            unsafe { editor::set_text(edit, &content) };
            with_state_mut(|s| s.suppress_editor_change = false);
            let save_button = with_state(|s| s.save_button).unwrap_or_default();
            unsafe { util::enable(save_button, true) };
            update_title_now();
            if with_state(|s| s.mode != ViewMode::Edit).unwrap_or(false) {
                if let Some(chrome) = chrome_now() {
                    refresh_preview_ui(chrome);
                }
            }
            if let Some(line) = line {
                if let Some(chrome) = chrome_now() {
                    apply_mode_ui(chrome);
                }
                unsafe {
                    editor::jump_to_line(edit, line);
                    let _ = SetFocus(Some(edit));
                }
            }
            set_status_now(&format!("已打开 {}", record.path), false);
        }
        UiEvent::PageSaved { id } => {
            let Some(edit) = with_state(|s| s.edit) else {
                return;
            };
            let content = unsafe { editor::text(edit) };
            let matches =
                with_state(|s| s.current.as_ref().is_some_and(|p| p.id == id)).unwrap_or(false);
            if matches {
                let unchanged = with_state(|s| {
                    s.last_saved
                        .as_ref()
                        .is_some_and(|(saved_id, saved)| *saved_id == id && content == *saved)
                })
                .unwrap_or(false);
                if unchanged {
                    with_state_mut(|s| {
                        if let Some(page) = s.current.as_mut() {
                            page.dirty = false;
                        }
                    });
                    update_title_now();
                }
                set_status_now("已保存", false);
            }
        }
        UiEvent::SearchResults { query, hits } => {
            let matches = with_state(|s| s.search_query == query).unwrap_or(false);
            if !matches {
                return;
            }
            with_state_mut(|s| {
                s.hits = hits;
                s.pending_search_reload = true;
            });
            let visible = with_state(|s| !s.hits.is_empty() || !s.search_query.trim().is_empty())
                .unwrap_or(false);
            show_search_results_now(visible);
        }
        UiEvent::McpStatusChanged(status) => {
            with_state_mut(|s| s.mcp = status);
            update_mcp_controls_now();
        }
        UiEvent::IndexStatusChanged(status) => {
            with_state_mut(|s| {
                s.mcp.indexed_files = status.indexed_files;
                s.mcp.indexed_chunks = status.indexed_chunks;
                s.index_status = Some(status);
            });
            update_mcp_controls_now();
        }
        UiEvent::Toast { message, is_error } => {
            set_status_now(&message, is_error);
        }
        UiEvent::UpdateCheckStarted { manual } => {
            with_state_mut(|s| {
                s.update_phase = UpdateUiPhase::Checking;
                s.update_is_error = false;
                s.update_message = "正在检查更新…".to_string();
            });
            if manual {
                set_status_now("正在检查更新…", false);
            }
            settings::sync_update();
        }
        UiEvent::UpdateAvailable { info, manual } => {
            with_state_mut(|s| {
                s.update_phase = UpdateUiPhase::Idle;
                s.update_is_error = false;
                s.update_version = Some(info.version.clone());
                s.update_message = format!(
                    "发现新版本 v{}（当前 v{}）",
                    info.version, info.current_version
                );
            });
            settings::sync_update();
            let _ = manual;
            show_update_available_windows(&info);
        }
        UiEvent::UpdateUpToDate { current, manual } => {
            with_state_mut(|s| {
                s.update_phase = UpdateUiPhase::Idle;
                s.update_is_error = false;
                s.update_message = format!("已是最新版本 v{current}");
            });
            settings::sync_update();
            if manual {
                let hwnd = main_window();
                unsafe {
                    util::info_box(
                        hwnd,
                        "已是最新版本",
                        &format!("当前版本 v{current} 已是最新版本。"),
                    )
                };
            } else {
                set_status_now(&format!("已是最新版本 v{current}"), false);
            }
        }
        UiEvent::UpdateCheckFailed { message, manual } => {
            with_state_mut(|s| {
                s.update_phase = UpdateUiPhase::Idle;
                s.update_is_error = true;
                s.update_message = message.clone();
            });
            settings::sync_update();
            if manual {
                let hwnd = main_window();
                unsafe { util::error_box(hwnd, "检查更新失败", &message) };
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
            with_state_mut(|s| {
                s.update_phase = UpdateUiPhase::Downloading;
                s.update_is_error = false;
                s.update_version = Some(version.clone());
                s.update_message = text.clone();
            });
            set_status_now(&text, false);
            settings::sync_update();
        }
        UiEvent::UpdateReadyToInstall { version, .. } => {
            with_state_mut(|s| {
                s.update_phase = UpdateUiPhase::Ready;
                s.update_is_error = false;
                s.update_version = Some(version.clone());
                s.update_message =
                    format!("v{version} 已下载并通过 SHA-256 校验，重启即可完成更新");
            });
            settings::sync_update();
            show_update_ready_windows(&version);
        }
        UiEvent::UpdateDownloadCancelled => {
            with_state_mut(|s| {
                s.update_phase = UpdateUiPhase::Idle;
                s.update_is_error = false;
                s.update_message = "已取消更新下载".to_string();
            });
            set_status_now("已取消更新下载", false);
            settings::sync_update();
        }
        UiEvent::UpdateInstallFailed { message } => {
            with_state_mut(|s| {
                s.update_is_error = true;
                s.update_message = message.clone();
            });
            settings::sync_update();
            let hwnd = main_window();
            unsafe { util::error_box(hwnd, "更新安装失败", &message) };
        }
        UiEvent::BotsLoaded(_)
        | UiEvent::BotDetailLoaded(_)
        | UiEvent::SecretKeyCreated { .. }
        | UiEvent::OAuthConsentRequested(_)
        | UiEvent::ShutdownComplete => {}
    }
}

/// Native 3-way prompt: 是 = download, 否 = remind later, 取消 = ignore this version.
fn show_update_available_windows(info: &crate::updater::UpdateInfo) {
    let hwnd = main_window();
    let text = format!(
        "发现新版本 v{}（当前 v{}）。\n\n{}\n\n点击“是”立即下载更新，点击“否”稍后提醒，点击“取消”忽略此版本。",
        info.version,
        info.current_version,
        short_notes(&info.notes)
    );
    let title = util::wide("发现新版本");
    let text = util::wide(&text);
    let result = unsafe {
        MessageBoxW(
            Some(hwnd),
            util::pwstr(&text),
            util::pwstr(&title),
            MB_YESNOCANCEL | MB_ICONINFORMATION,
        )
    };
    if result == IDYES {
        send_command(UiCommand::DownloadUpdate(info.clone()));
    } else if result == IDCANCEL {
        send_command(UiCommand::IgnoreUpdateVersion(info.version.clone()));
    }
}

fn show_update_ready_windows(version: &str) {
    let hwnd = main_window();
    let text = format!(
        "新版本 v{version} 已下载并通过 SHA-256 完整性校验。\n\n点击“是”立即重启并更新，点击“否”稍后重启。"
    );
    let title = util::wide("更新已就绪");
    let text = util::wide(&text);
    let result = unsafe {
        MessageBoxW(
            Some(hwnd),
            util::pwstr(&text),
            util::pwstr(&title),
            windows::Win32::UI::WindowsAndMessaging::MB_YESNO | MB_ICONINFORMATION,
        )
    };
    if result == IDYES {
        send_command(UiCommand::InstallDownloadedUpdate);
    }
}

fn short_notes(notes: &str) -> String {
    let trimmed = notes.trim();
    if trimmed.is_empty() {
        return "该版本未提供更新说明。".to_string();
    }
    let mut out: String = trimmed.chars().take(400).collect();
    if trimmed.chars().count() > 400 {
        out.push('…');
    }
    out
}

fn check_for_updates_now() {
    with_state_mut(|s| {
        s.update_phase = UpdateUiPhase::Checking;
        s.update_is_error = false;
        s.update_message = "正在检查更新…".to_string();
    });
    set_status_now("正在检查更新…", false);
    settings::sync_update();
    send_command(UiCommand::CheckForUpdates { manual: true });
}

fn mark_dirty_now() {
    let Some((suppressed, enabled)) =
        with_state(|s| (s.suppress_editor_change, s.current.is_some()))
    else {
        return;
    };
    if suppressed {
        return;
    }
    let changed = with_state_mut(|s| {
        if let Some(page) = s.current.as_mut() {
            if !page.dirty {
                page.dirty = true;
                true
            } else {
                false
            }
        } else {
            false
        }
    })
    .unwrap_or(false);
    if changed {
        update_title_now();
    }
    let save_button = with_state(|s| s.save_button).unwrap_or_default();
    unsafe { util::enable(save_button, enabled) };
    if with_state(|s| s.mode != ViewMode::Edit).unwrap_or(false) {
        if let Some(chrome) = chrome_now() {
            refresh_preview_ui(chrome);
        }
    }
}

fn save_current_now() {
    let Some((edit, id)) = with_state(|s| s.current.as_ref().map(|p| (s.edit, p.id))).flatten()
    else {
        return;
    };
    let content = unsafe { editor::text(edit) };
    with_state_mut(|s| s.last_saved = Some((id, content.clone())));
    send_command(UiCommand::SavePage { id, content });
    set_status_now("正在保存…", false);
}

fn initiate_shutdown_now() {
    let already = with_state(|s| s.terminating).unwrap_or(true);
    if already {
        return;
    }
    with_state_mut(|s| s.terminating = true);
    send_command(UiCommand::Shutdown);
    set_status_now("正在保存并退出…", false);
}

fn set_mode_now(mode: ViewMode) {
    with_state_mut(|s| s.mode = mode);
    if let Some(chrome) = chrome_now() {
        apply_mode_ui(chrome);
    }
}

fn trigger_reindex_now() {
    send_command(UiCommand::TriggerReindex);
    set_status_now("正在重建索引…", false);
}

// ---------------------------------------------------------------------------
// Deferred view refresh (sidebar helpers borrow the state themselves)
// ---------------------------------------------------------------------------

fn apply_pending_views() {
    let Some((tree, list, reload_tree, reload_search, select)) = with_state(|s| {
        (
            s.tree,
            s.list,
            s.pending_tree_reload,
            s.pending_search_reload,
            s.pending_select,
        )
    }) else {
        return;
    };
    with_state_mut(|s| {
        s.pending_tree_reload = false;
        s.pending_search_reload = false;
        s.pending_select = false;
    });
    unsafe {
        if reload_tree {
            sidebar::reload(tree, list);
        } else {
            if reload_search {
                sidebar::reload_search(list);
            }
            if select {
                sidebar::select_current(tree);
            }
        }
    }
}

fn search_changed() {
    let Some(field) = with_state(|s| s.search_field) else {
        return;
    };
    let query = unsafe { util::window_text(field) };
    with_state_mut(|s| s.search_query = query.clone());
    if query.trim().is_empty() {
        with_state_mut(|s| s.hits.clear());
        if let Some(list) = with_state(|s| s.list) {
            unsafe { sidebar::reload_search(list) };
        }
        show_search_results_now(false);
        return;
    }
    show_search_results_now(true);
    send_command(UiCommand::Search {
        query,
        mode: crate::config::SearchMode::Hybrid,
    });
}

// ---------------------------------------------------------------------------
// Menu + accelerators
// ---------------------------------------------------------------------------

unsafe fn append_item(menu: HMENU, id: u16, text: &str) {
    let text = util::wide(text);
    let _ = unsafe {
        AppendMenuW(
            menu,
            MF_STRING,
            id as usize,
            windows::core::PCWSTR(text.as_ptr()),
        )
    };
}

unsafe fn append_popup(menu: HMENU, submenu: HMENU, text: &str) {
    let text = util::wide(text);
    let _ = unsafe {
        AppendMenuW(
            menu,
            MF_POPUP,
            submenu.0 as usize,
            windows::core::PCWSTR(text.as_ptr()),
        )
    };
}

unsafe fn install_menu(hwnd: HWND) -> (HMENU, HACCEL) {
    let menu = unsafe { CreateMenu() }.unwrap_or_default();
    let file = unsafe { CreatePopupMenu() }.unwrap_or_default();
    unsafe {
        append_item(file, ID_NEW_ROOT, "新建页面…\tCtrl+N");
        append_item(file, ID_SAVE, "保存\tCtrl+S");
        let _ = AppendMenuW(file, MF_SEPARATOR, 0, windows::core::PCWSTR::null());
        append_item(file, ID_SETTINGS, "设置…");
        let _ = AppendMenuW(file, MF_SEPARATOR, 0, windows::core::PCWSTR::null());
        append_item(file, ID_QUIT, "退出");
        append_popup(menu, file, "文件");
    }
    let edit = unsafe { CreatePopupMenu() }.unwrap_or_default();
    unsafe {
        append_item(edit, ID_UNDO, "撤销\tCtrl+Z");
        append_item(edit, ID_REDO, "重做\tCtrl+Y");
        let _ = AppendMenuW(edit, MF_SEPARATOR, 0, windows::core::PCWSTR::null());
        append_item(edit, ID_CUT, "剪切\tCtrl+X");
        append_item(edit, ID_COPY, "复制\tCtrl+C");
        append_item(edit, ID_PASTE, "粘贴\tCtrl+V");
        append_item(edit, ID_SELECT_ALL, "全选\tCtrl+A");
        append_popup(menu, edit, "编辑");
    }
    let view = unsafe { CreatePopupMenu() }.unwrap_or_default();
    unsafe {
        append_item(view, ID_MODE_EDIT, "编辑\tCtrl+1");
        append_item(view, ID_MODE_SPLIT, "分栏\tCtrl+2");
        append_item(view, ID_MODE_PREVIEW, "预览\tCtrl+3");
        append_popup(menu, view, "视图");
    }
    let tools = unsafe { CreatePopupMenu() }.unwrap_or_default();
    unsafe {
        append_item(tools, ID_BOTS, "Bot & MCP…");
        append_item(tools, ID_REINDEX, "重建索引");
        append_item(tools, ID_SETTINGS, "设置…");
        append_popup(menu, tools, "工具");
    }
    let help = unsafe { CreatePopupMenu() }.unwrap_or_default();
    unsafe {
        append_item(help, ID_CHECK_UPDATE, "检查更新…");
        append_item(help, ID_ABOUT, "关于 Yania");
        append_popup(menu, help, "帮助");
    }
    let _ = unsafe { SetMenu(hwnd, Some(menu)) };

    let mods = ACCEL_VIRT_FLAGS(FVIRTKEY.0 | FCONTROL.0);
    let accelerators = [
        ACCEL {
            fVirt: mods,
            key: b'N' as u16,
            cmd: ID_NEW_ROOT,
        },
        ACCEL {
            fVirt: mods,
            key: b'S' as u16,
            cmd: ID_SAVE,
        },
        ACCEL {
            fVirt: mods,
            key: b'Z' as u16,
            cmd: ID_UNDO,
        },
        ACCEL {
            fVirt: mods,
            key: b'Y' as u16,
            cmd: ID_REDO,
        },
        ACCEL {
            fVirt: mods,
            key: b'X' as u16,
            cmd: ID_CUT,
        },
        ACCEL {
            fVirt: mods,
            key: b'C' as u16,
            cmd: ID_COPY,
        },
        ACCEL {
            fVirt: mods,
            key: b'V' as u16,
            cmd: ID_PASTE,
        },
        ACCEL {
            fVirt: mods,
            key: b'A' as u16,
            cmd: ID_SELECT_ALL,
        },
        ACCEL {
            fVirt: mods,
            key: b'1' as u16,
            cmd: ID_MODE_EDIT,
        },
        ACCEL {
            fVirt: mods,
            key: b'2' as u16,
            cmd: ID_MODE_SPLIT,
        },
        ACCEL {
            fVirt: mods,
            key: b'3' as u16,
            cmd: ID_MODE_PREVIEW,
        },
    ];
    let accel = unsafe { CreateAcceleratorTableW(&accelerators) }.unwrap_or_default();
    (menu, accel)
}

unsafe fn apply_dark_mode(hwnd: HWND) {
    let background = unsafe { GetSysColor(COLOR_WINDOW) };
    let dark = BOOL(if (background & 0xff) < 128 { 1 } else { 0 });
    let _ = unsafe {
        windows::Win32::Graphics::Dwm::DwmSetWindowAttribute(
            hwnd,
            windows::Win32::Graphics::Dwm::DWMWA_USE_IMMERSIVE_DARK_MODE,
            &dark as *const _ as *const c_void,
            std::mem::size_of::<BOOL>() as u32,
        )
    };
}

pub(super) fn dwm_dark_control(_hwnd: HWND) {
    // DWM dark mode is a top-level window attribute; child controls follow the system theme.
}

// ---------------------------------------------------------------------------
// Window procedure
// ---------------------------------------------------------------------------

unsafe extern "system" fn main_wndproc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match message {
        WM_APP_UI_WAKE => {
            drain_pending();
            LRESULT(0)
        }
        WM_SIZE => {
            if let Some(chrome) = chrome_now() {
                layout_ui(chrome);
            }
            LRESULT(0)
        }
        WM_GETMINMAXINFO => {
            let info = unsafe { &mut *(lparam.0 as *mut MINMAXINFO) };
            let dpi = with_state(|s| s.dpi).unwrap_or(96);
            info.ptMinTrackSize.x = util::scale(dpi, 900);
            info.ptMinTrackSize.y = util::scale(dpi, 600);
            LRESULT(0)
        }
        WM_DPICHANGED => {
            let dpi = (wparam.0 & 0xffff) as u32;
            let suggested = unsafe { &*(lparam.0 as *const RECT) };
            with_state_mut(|s| s.dpi = dpi.max(96));
            recreate_font_now(dpi.max(96));
            if let Some(chrome) = chrome_now() {
                layout_ui(chrome);
            }
            let _ = unsafe {
                SetWindowPos(
                    hwnd,
                    None,
                    suggested.left,
                    suggested.top,
                    suggested.right - suggested.left,
                    suggested.bottom - suggested.top,
                    SWP_NOZORDER,
                )
            };
            LRESULT(0)
        }
        WM_COMMAND => {
            let id = unsafe { util::child_id(wparam) };
            let code = unsafe { util::notify_code(wparam) };
            handle_command(hwnd, id, code);
            LRESULT(0)
        }
        WM_NOTIFY => {
            let consumed = unsafe { sidebar::handle_notify(lparam) };
            if consumed {
                return LRESULT(0);
            }
            unsafe { DefWindowProcW(hwnd, message, wparam, lparam) }
        }
        WM_MOUSEMOVE => {
            let dragging = with_state(|s| s.drag_source.is_some()).unwrap_or(false);
            if dragging {
                let screen = cursor_screen_point();
                unsafe { sidebar::drag_move(screen) };
                return LRESULT(0);
            }
            unsafe { DefWindowProcW(hwnd, message, wparam, lparam) }
        }
        WM_LBUTTONUP => {
            let dragging = with_state(|s| s.drag_source.is_some()).unwrap_or(false);
            if dragging {
                let tree = with_state(|s| s.tree).unwrap_or_default();
                let screen = cursor_screen_point();
                unsafe { sidebar::drag_finish(tree, screen) };
                return LRESULT(0);
            }
            unsafe { DefWindowProcW(hwnd, message, wparam, lparam) }
        }
        WM_CLOSE => {
            initiate_shutdown_now();
            LRESULT(0)
        }
        WM_DESTROY => {
            STATE.with(|cell| {
                if let Some(mut state) = cell.borrow_mut().take() {
                    unsafe { state.cleanup() };
                }
            });
            unsafe { PostQuitMessage(0) };
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, message, wparam, lparam) },
    }
}

fn cursor_screen_point() -> POINT {
    let mut point = POINT::default();
    let _ = unsafe { GetCursorPos(&mut point) };
    point
}

fn handle_command(hwnd: HWND, id: u16, code: u16) {
    const EN_CHANGE: u16 = 0x0300;
    if code == EN_CHANGE {
        match id {
            ID_SEARCH => search_changed(),
            ID_EDITOR => {
                mark_dirty_now();
            }
            _ => {}
        }
        return;
    }
    if code == 0 {
        // Menu command / accelerator.
        action_from_menu(id);
        return;
    }
    match id {
        ID_NEW_ROOT => unsafe { prompt_new_root(hwnd) },
        ID_SAVE => {
            save_current_now();
        }
        ID_SETTINGS => settings::show(),
        ID_BOTS => bot_dialog::show(),
        ID_REINDEX => trigger_reindex(),
        ID_CHECK_UPDATE => check_for_updates_now(),
        ID_QUIT => {
            let _ = initiate_shutdown_now();
        }
        ID_MODE_EDIT => set_mode(ViewMode::Edit),
        ID_MODE_SPLIT => set_mode(ViewMode::Split),
        ID_MODE_PREVIEW => set_mode(ViewMode::Preview),
        ID_UNDO => send_to_focus(windows::Win32::UI::WindowsAndMessaging::WM_UNDO, 0, 0),
        ID_REDO => send_to_focus(0x00B6, 0, 0), // WM_REDO for RichEdit/Edit.
        ID_CUT => send_to_focus(windows::Win32::UI::WindowsAndMessaging::WM_CUT, 0, 0),
        ID_COPY => send_to_focus(windows::Win32::UI::WindowsAndMessaging::WM_COPY, 0, 0),
        ID_PASTE => send_to_focus(windows::Win32::UI::WindowsAndMessaging::WM_PASTE, 0, 0),
        ID_SELECT_ALL => send_to_focus(EM_SETSEL, 0, -1),
        ID_CTX_NEW_ROOT | ID_CTX_NEW_CHILD | ID_CTX_HOME | ID_CTX_DELETE | ID_CTX_UP
        | ID_CTX_DOWN => action_from_menu(id),
        _ => {}
    }
}

fn send_to_focus(message: u32, wparam: usize, lparam: isize) {
    let focus = unsafe { GetFocus() };
    if focus.0.is_null() {
        return;
    }
    let _ = unsafe { SendMessageW(focus, message, Some(WPARAM(wparam)), Some(LPARAM(lparam))) };
}

fn set_mode(mode: ViewMode) {
    set_mode_now(mode);
}

fn trigger_reindex() {
    trigger_reindex_now();
}

fn recreate_font_now(dpi: u32) {
    let controls = with_state(|s| s.all_controls()).unwrap_or_default();
    let old = with_state_mut(|s| s.font).unwrap_or_default();
    let new = unsafe { util::make_font(dpi, 14, false) };
    for hwnd in controls {
        unsafe { util::set_font(hwnd, new) };
    }
    let mut old = old;
    unsafe { util::destroy_font(&mut old) };
    with_state_mut(|s| s.font = new);
}

/// Menu / context-menu action dispatcher. Runs outside any state borrow for dialog work.
pub(super) fn action_from_menu(id: u16) {
    match id {
        ID_NEW_ROOT => {
            let hwnd = with_state(|s| s.hwnd).unwrap_or_default();
            unsafe { prompt_new_root(hwnd) };
        }
        ID_SAVE => {
            save_current_now();
        }
        ID_SETTINGS => settings::show(),
        ID_BOTS => bot_dialog::show(),
        ID_REINDEX => trigger_reindex(),
        ID_CHECK_UPDATE => check_for_updates_now(),
        ID_QUIT => {
            let _ = initiate_shutdown_now();
        }
        ID_MODE_EDIT => set_mode(ViewMode::Edit),
        ID_MODE_SPLIT => set_mode(ViewMode::Split),
        ID_MODE_PREVIEW => set_mode(ViewMode::Preview),
        ID_ABOUT => {
            let hwnd = with_state(|s| s.hwnd).unwrap_or_default();
            unsafe {
                crate::ui::windows::util::info_box(
                    hwnd,
                    "关于 Yania",
                    "Yania\n\\n原生 macOS/Windows Markdown 知识库 · 本地索引 · 回环 MCP",
                )
            };
        }
        ID_CTX_NEW_ROOT => {
            let hwnd = with_state(|s| s.hwnd).unwrap_or_default();
            unsafe { prompt_new_root(hwnd) };
        }
        ID_CTX_NEW_CHILD => {
            let hwnd = with_state(|s| s.hwnd).unwrap_or_default();
            unsafe { prompt_new_child(hwnd) };
        }
        ID_CTX_HOME => unsafe { prompt_same_name_home() },
        ID_CTX_DELETE => unsafe { delete_selected() },
        ID_CTX_UP => move_selected(-1),
        ID_CTX_DOWN => move_selected(1),
        _ => {}
    }
}

fn selected_node() -> Option<i64> {
    let tree = with_state(|s| s.tree)?;
    let handle = unsafe {
        SendMessageW(
            tree,
            windows::Win32::UI::Controls::TVM_GETNEXTITEM,
            Some(WPARAM(windows::Win32::UI::Controls::TVGN_CARET as usize)),
            Some(LPARAM(0)),
        )
    };
    if handle.0 == 0 {
        return None;
    }
    let mut item = windows::Win32::UI::Controls::TVITEMW {
        mask: windows::Win32::UI::Controls::TVITEM_MASK(windows::Win32::UI::Controls::TVIF_PARAM.0),
        hItem: windows::Win32::UI::Controls::HTREEITEM(handle.0),
        ..Default::default()
    };
    let ok = unsafe {
        SendMessageW(
            tree,
            windows::Win32::UI::Controls::TVM_GETITEMW,
            Some(WPARAM(0)),
            Some(LPARAM(&mut item as *mut _ as isize)),
        )
    };
    (ok.0 != 0).then_some(item.lParam.0 as i64)
}

fn open_outline_node(id: i64) {
    if with_state(|s| s.suppress_selection).unwrap_or(false) {
        return;
    }
    let (dirty, target, missing_home) = with_state(|s| {
        let node = s.nodes.get(&id)?;
        let target = if node.kind == "group" {
            node.index_id
        } else {
            Some(node.id)
        };
        Some((
            s.current.as_ref().is_some_and(|c| c.dirty),
            target,
            node.kind == "group" && node.index_id.is_none(),
        ))
    })
    .flatten()
    .unwrap_or((false, None, false));
    if missing_home {
        show_status("该目录尚未创建同名首页", false);
        return;
    }
    let Some(target) = target else {
        return;
    };
    open_page_or_confirm(target, None);
    let _ = dirty;
}

pub(super) fn open_page_or_confirm(id: i64, line: Option<u32>) {
    let dirty = with_state(|s| s.current.as_ref().is_some_and(|c| c.dirty)).unwrap_or(false);
    if dirty {
        let hwnd = with_state(|s| s.hwnd).unwrap_or_default();
        let response = ask_unsaved(hwnd);
        if response == IDYES {
            save_current_now();
            send_command(UiCommand::OpenPageAt { id, line });
        } else if response == IDNO {
            send_command(UiCommand::OpenPageAt { id, line });
        } else {
            // Cancel: leave the selection on the current page.
            if let Some((tree, list)) = with_state(|s| (s.tree, s.list)) {
                unsafe { sidebar::reload(tree, list) };
            }
        }
    } else {
        send_command(UiCommand::OpenPageAt { id, line });
    }
}

fn ask_unsaved(owner: HWND) -> windows::Win32::UI::WindowsAndMessaging::MESSAGEBOX_RESULT {
    let text = util::wide("当前页面尚未保存。\n是否保存修改后再打开其他页面？");
    let title = util::wide("Yania");
    unsafe {
        MessageBoxW(
            Some(owner),
            util::pwstr(&text),
            util::pwstr(&title),
            windows::Win32::UI::WindowsAndMessaging::MB_YESNOCANCEL
                | windows::Win32::UI::WindowsAndMessaging::MB_ICONINFORMATION,
        )
    }
}

/// Explain why no workspace is open and offer the native folder picker.
///
/// Every state borrow is released before `MessageBoxW` / `IFileOpenDialog::Show`, which run their
/// own modal message loops and can re-enter this window procedure.
fn prompt_for_workspace(reason: &str) {
    let already_active =
        with_state_mut(|s| std::mem::replace(&mut s.workspace_prompt_active, true)).unwrap_or(true);
    if already_active {
        return;
    }
    let owner = main_window();
    if owner.0.is_null() {
        with_state_mut(|s| s.workspace_prompt_active = false);
        return;
    }

    let message = format!("{reason}\n\n是否现在选择知识库目录？");
    let wide_message = util::wide(&message);
    let wide_title = util::wide("Yania");
    let response = unsafe {
        MessageBoxW(
            Some(owner),
            util::pwstr(&wide_message),
            util::pwstr(&wide_title),
            MB_YESNO | MB_ICONINFORMATION,
        )
    };
    if response == IDYES
        && let Some(path) = unsafe { choose_folder(owner) }
    {
        send_command(UiCommand::OpenWorkspace(path));
    }

    with_state_mut(|s| s.workspace_prompt_active = false);
}

pub(super) unsafe fn choose_folder(owner: HWND) -> Option<PathBuf> {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let dialog: IFileOpenDialog =
            CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER).ok()?;
        let options = dialog.GetOptions().ok()?;
        dialog
            .SetOptions(options | FOS_PICKFOLDERS | FOS_FORCEFILESYSTEM)
            .ok()?;
        dialog.Show(Some(owner)).ok()?;
        let item = dialog.GetResult().ok()?;
        let name = item.GetDisplayName(SIGDN_FILESYSPATH).ok()?;
        let path = name.to_string().ok()?;
        CoTaskMemFree(Some(name.0 as *const c_void));
        Some(PathBuf::from(path))
    }
}

unsafe fn prompt_new_root(owner: HWND) {
    let Some(rel) = (unsafe {
        prompt_text(
            owner,
            "新建根页面",
            "相对路径（如 notes/today.md）",
            "untitled.md",
        )
    }) else {
        return;
    };
    let rel = normalize_md_path(&rel);
    if rel.is_empty() {
        return;
    }
    send_command(UiCommand::CreatePage { rel_path: rel });
}

unsafe fn prompt_new_child(owner: HWND) {
    let selected = selected_node();
    let dir = with_state(|s| {
        let node = selected.and_then(|id| s.nodes.get(&id))?;
        Some(child_page_dir(
            node.kind,
            node.path.as_deref().unwrap_or(&node.name),
        ))
    })
    .flatten()
    .unwrap_or_default();
    let Some(name) = (unsafe {
        prompt_text(owner, "添加子页面", "页面名称（自动补 .md）", "child")
    }) else {
        return;
    };
    let name = normalize_md_path(&name);
    if name.is_empty() {
        return;
    }
    let rel = join_rel(&dir, &name);
    send_command(UiCommand::CreatePage { rel_path: rel });
}

unsafe fn prompt_same_name_home() {
    let selected = selected_node();
    let action = with_state(|s| {
        let node = s.nodes.get(&selected?)?;
        if node.kind != "group" {
            return Some(Err("同名首页只能为目录创建"));
        }
        if let Some(index) = node.index_id {
            return Some(Ok(UiCommand::OpenPageAt {
                id: index,
                line: None,
            }));
        }
        let dir = node.path.clone()?;
        Some(Ok(UiCommand::CreatePage {
            rel_path: group_home_page_path(&dir),
        }))
    })
    .flatten();
    match action {
        Some(Ok(command)) => send_command(command),
        Some(Err(message)) => show_status(message, true),
        None => show_status("请先在目录树中选择一个目录", true),
    }
}

unsafe fn delete_selected() {
    let selected = selected_node();
    let (target, path, message) = with_state(|s| {
        let node = s.nodes.get(&selected?)?;
        let target = if node.kind == "group" {
            match node.index_id {
                Some(index) => index,
                None => {
                    return Some((
                        None,
                        String::new(),
                        "目录没有同名首页，无法通过应用删除目录",
                    ));
                }
            }
        } else {
            node.id
        };
        Some((
            Some(target),
            node.path.clone().unwrap_or_else(|| node.name.clone()),
            "",
        ))
    })
    .flatten()
    .unwrap_or((None, String::new(), "请先选择一个节点"));
    if let Some(message) = (!message.is_empty()).then_some(message) {
        show_status(message, true);
        return;
    }
    let Some(target) = target else {
        return;
    };
    let owner = with_state(|s| s.hwnd).unwrap_or_default();
    let prompt = format!("将从磁盘删除页面：{path}");
    let confirmed = unsafe { util::confirm(owner, "确认删除", &prompt) };
    if confirmed {
        send_command(UiCommand::DeletePage(target));
    }
}

fn move_selected(delta: i64) {
    let selected = selected_node();
    let request = with_state(|s| {
        let id = selected?;
        let node = s.nodes.get(&id)?;
        let parent = node.parent;
        let siblings = s.children_ids(parent);
        let index = siblings.iter().position(|s| *s == id)?;
        let target_index = index as i64 + delta;
        if target_index < 0 || target_index >= siblings.len() as i64 {
            return None;
        }
        let target = siblings[target_index as usize];
        Some(crate::dao::MoveRequest {
            from_id: id,
            to_dir_id: parent,
            target_id: Some(target),
            position: Some(if delta < 0 { "before" } else { "after" }.to_string()),
        })
    })
    .flatten();
    if let Some(request) = request {
        send_command(UiCommand::MoveNode(request));
    }
}

fn show_status(message: &str, is_error: bool) {
    set_status_now(message, is_error);
}

// ---------------------------------------------------------------------------
// Text prompt (modal native window)
// ---------------------------------------------------------------------------

struct PromptContext {
    edit: HWND,
    result: Option<String>,
    done: bool,
    owner: HWND,
}

const PROMPT_CLASS: windows::core::PCWSTR = windows::core::w!("YaniaPromptWindow");

unsafe extern "system" fn prompt_wndproc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let ctx_ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *mut PromptContext;
    match message {
        windows::Win32::UI::WindowsAndMessaging::WM_CREATE => {
            let create = unsafe { &*(lparam.0 as *const CREATESTRUCTW) };
            unsafe { SetWindowLongPtrW(hwnd, GWLP_USERDATA, create.lpCreateParams as isize) };
            LRESULT(0)
        }
        WM_COMMAND => {
            let id = unsafe { util::child_id(wparam) };
            if !ctx_ptr.is_null() {
                let ctx = unsafe { &mut *ctx_ptr };
                if id == 1 {
                    let value = unsafe { util::window_text(ctx.edit) };
                    if !value.trim().is_empty() {
                        ctx.result = Some(value.trim().to_string());
                    }
                    ctx.done = true;
                    let _ = unsafe { DestroyWindow(hwnd) };
                } else if id == 2 {
                    ctx.done = true;
                    let _ = unsafe { DestroyWindow(hwnd) };
                }
            }
            LRESULT(0)
        }
        WM_CLOSE => {
            if !ctx_ptr.is_null() {
                unsafe { (*ctx_ptr).done = true };
            }
            let _ = unsafe { DestroyWindow(hwnd) };
            LRESULT(0)
        }
        WM_DESTROY => {
            if !ctx_ptr.is_null() {
                let ctx = unsafe { &*ctx_ptr };
                unsafe {
                    util::enable(ctx.owner, true);
                    let _ = SetForegroundWindow(ctx.owner);
                }
            }
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, message, wparam, lparam) },
    }
}

pub(super) unsafe fn prompt_text(
    owner: HWND,
    title: &str,
    label: &str,
    default: &str,
) -> Option<String> {
    let instance = with_state(|s| s.instance).unwrap_or_else(|| unsafe {
        GetModuleHandleW(None)
            .map(|m| HINSTANCE(m.0))
            .unwrap_or_default()
    });
    let font = with_state(|s| s.font).unwrap_or_default();
    let dpi = with_state(|s| s.dpi).unwrap_or(96);
    unsafe {
        let class = WNDCLASSW {
            style: windows::Win32::UI::WindowsAndMessaging::CS_HREDRAW
                | windows::Win32::UI::WindowsAndMessaging::CS_VREDRAW,
            lpfnWndProc: Some(prompt_wndproc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: instance,
            hIcon: windows::Win32::UI::WindowsAndMessaging::HICON::default(),
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            hbrBackground: util::window_background(),
            lpszMenuName: windows::core::PCWSTR::null(),
            lpszClassName: PROMPT_CLASS,
        };
        RegisterClassW(&class);
    }
    let mut context = Box::new(PromptContext {
        edit: HWND::default(),
        result: None,
        done: false,
        owner,
    });
    let context_ptr = (&mut *context) as *mut PromptContext;
    let owner_rect = unsafe { util::client_rect(owner) };
    let width = util::scale(dpi, 460);
    let height = util::scale(dpi, 190);
    let x = (owner_rect.right - owner_rect.left - width).max(0) / 2;
    let y = (owner_rect.bottom - owner_rect.top - height).max(0) / 2;
    let title_wide = util::wide(title);
    let window = unsafe {
        CreateWindowExW(
            WS_EX_DLGMODALFRAME,
            PROMPT_CLASS,
            util::pwstr(&title_wide),
            WS_POPUP | WS_CAPTION | WS_SYSMENU,
            x,
            y,
            width,
            height,
            Some(owner),
            None,
            Some(instance),
            Some(context_ptr as *const c_void),
        )
    }
    .unwrap_or_default();
    if window.0.is_null() {
        return None;
    }
    let label = unsafe { util::static_text(window, label, 10, font) };
    let edit = unsafe { util::edit(window, default, 11, font, false) };
    let ok = unsafe { util::button(window, "确定", 1, font) };
    let cancel = unsafe { util::button(window, "取消", 2, font) };
    unsafe {
        util::move_child(
            label,
            util::scale(dpi, 16),
            util::scale(dpi, 18),
            width - util::scale(dpi, 32),
            util::scale(dpi, 22),
        );
        util::move_child(
            edit,
            util::scale(dpi, 16),
            util::scale(dpi, 46),
            width - util::scale(dpi, 32),
            util::scale(dpi, 28),
        );
        util::move_child(
            ok,
            width - util::scale(dpi, 196),
            height - util::scale(dpi, 46),
            util::scale(dpi, 84),
            util::scale(dpi, 30),
        );
        util::move_child(
            cancel,
            width - util::scale(dpi, 104),
            height - util::scale(dpi, 46),
            util::scale(dpi, 84),
            util::scale(dpi, 30),
        );
        context.edit = edit;
        util::enable(owner, false);
        let _ = ShowWindow(window, SW_SHOW);
        let _ = SetForegroundWindow(window);
        let _ = SetFocus(Some(edit));
        SendMessageW(edit, EM_SETSEL, Some(WPARAM(0)), Some(LPARAM(-1)));
        let mut message = MSG::default();
        while !context.done && GetMessageW(&mut message, None, 0, 0).0 > 0 {
            let _ = TranslateMessage(&message);
            DispatchMessageW(&message);
        }
        if !window.0.is_null() {
            let _ = DestroyWindow(window);
        }
    }
    context.result.take()
}

// ---------------------------------------------------------------------------
// Small shared helpers for child windows
// ---------------------------------------------------------------------------

pub(super) fn catalog_scope_options() -> Vec<String> {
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
    .unwrap_or_default()
}

pub(super) fn scope_for_text(text: &str) -> crate::auth::policy::ScopeType {
    use crate::auth::policy::ScopeType;
    let text = text.trim().trim_start_matches('/');
    if text.is_empty() || text == "全部" {
        return ScopeType::All;
    }
    let is_file = with_state(|s| {
        s.nodes
            .values()
            .any(|node| node.kind == "file" && node.path.as_deref() == Some(text))
    })
    .unwrap_or(false);
    if is_file || text.to_ascii_lowercase().ends_with(".md") {
        ScopeType::File(text.to_string())
    } else {
        ScopeType::Group(text.trim_end_matches('/').to_string())
    }
}

pub(super) fn config_root() -> Option<PathBuf> {
    with_state(|s| s.root.clone()).flatten()
}

pub(super) fn current_port() -> Option<u16> {
    with_state(|s| s.mcp.bind.map(|b| b.port()).or(Some(s.preferred_port))).flatten()
}

pub(super) fn auto_start_enabled() -> bool {
    with_state(|s| s.auto_start).unwrap_or(false)
}

pub(super) fn auto_check_update_enabled() -> bool {
    with_state(|s| s.auto_check_update).unwrap_or(false)
}

pub(super) fn set_auto_check_update(enabled: bool) {
    with_state_mut(|s| s.auto_check_update = enabled);
    send_command(UiCommand::SetAutoCheckUpdate(enabled));
}

pub(super) fn update_phase_now() -> UpdateUiPhase {
    with_state(|s| s.update_phase).unwrap_or_default()
}

pub(super) fn update_status_text() -> String {
    with_state(|s| s.update_message.clone()).unwrap_or_default()
}

pub(super) fn update_status_is_error() -> bool {
    with_state(|s| s.update_is_error).unwrap_or(false)
}

pub(super) fn current_version_label() -> String {
    format!("当前版本：v{}", crate::updater::current_version_string())
}

pub(super) fn cancel_update_download() {
    send_command(UiCommand::CancelUpdateDownload);
}

pub(super) fn install_downloaded_update() {
    send_command(UiCommand::InstallDownloadedUpdate);
}

pub(super) fn request_update_check() {
    check_for_updates_now();
}

pub(super) fn current_mcp_running() -> bool {
    with_state(|s| s.mcp.running).unwrap_or(false)
}

pub(super) fn set_auto_start(auto_start: bool) {
    with_state_mut(|s| s.auto_start = auto_start);
    send_command(UiCommand::SetMcpAutoStart(auto_start));
}

pub(super) fn set_mcp_port(port: u16) {
    with_state_mut(|s| s.preferred_port = port);
    send_command(UiCommand::UpdateMcpPort(port));
}

pub(super) fn reindex() {
    trigger_reindex();
}

pub(super) fn root_label() -> String {
    config_root()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|| "未打开知识库".to_string())
}

pub(super) fn mcp_address() -> String {
    with_state(|s| {
        s.mcp
            .bind
            .map(|bind| format!("http://{}:{}/mcp", bind.ip(), bind.port()))
            .unwrap_or_else(|| format!("http://127.0.0.1:{}/mcp", s.preferred_port))
    })
    .unwrap_or_default()
}

pub(super) fn mcp_counts() -> (usize, usize) {
    with_state(|s| (s.mcp.indexed_files, s.mcp.indexed_chunks)).unwrap_or((0, 0))
}

pub(super) fn resolve_consent(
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

pub(super) fn main_window() -> HWND {
    with_state(|s| s.hwnd).unwrap_or_default()
}

pub(super) fn set_status(message: &str, is_error: bool) {
    show_status(message, is_error);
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

#[allow(dead_code)]
fn _unused_imports() {
    let _ = COLORREF(0);
}
