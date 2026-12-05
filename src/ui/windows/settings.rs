//! Native settings window: root picker (`IFileOpenDialog`), MCP auto-start/port, manual reindex.

use std::cell::RefCell;
use std::path::PathBuf;

use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::Graphics::Gdi::HFONT;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, HICON, IDC_ARROW, LoadCursorW, RegisterClassW,
    SW_SHOW, SetForegroundWindow, ShowWindow, WM_CLOSE, WM_COMMAND, WM_CREATE, WM_DESTROY,
    WNDCLASSW, WS_CAPTION, WS_EX_DLGMODALFRAME, WS_POPUP, WS_SYSMENU, WS_VISIBLE,
};

use super::util;
use super::{UiCommand, send_command};

const CLASS_NAME: windows::core::PCWSTR = windows::core::w!("YaniaSettingsWindow");

struct SettingsState {
    hwnd: HWND,
    root_label: HWND,
    port_edit: HWND,
    auto_check: HWND,
    status: HWND,
    font: HFONT,
}

thread_local! {
    static SETTINGS: RefCell<Option<SettingsState>> = const { RefCell::new(None) };
}

pub fn show() {
    if let Some(hwnd) = SETTINGS.with(|cell| cell.borrow().as_ref().map(|s| s.hwnd)) {
        unsafe {
            let _ = ShowWindow(hwnd, SW_SHOW);
            let _ = SetForegroundWindow(hwnd);
        }
        refresh();
        return;
    }
    unsafe { create() };
}

unsafe fn create() {
    let owner = super::main_window();
    let font = super::with_state(|s| s.font).unwrap_or(HFONT(std::ptr::null_mut()));
    let dpi = super::with_state(|s| s.dpi).unwrap_or(96);
    let instance = super::with_state(|s| s.instance).unwrap_or_else(|| unsafe {
        GetModuleHandleW(None)
            .map(|m| windows::Win32::Foundation::HINSTANCE(m.0))
            .unwrap_or_default()
    });
    let class = WNDCLASSW {
        style: Default::default(),
        lpfnWndProc: Some(settings_wndproc),
        cbClsExtra: 0,
        cbWndExtra: 0,
        hInstance: instance,
        hIcon: HICON::default(),
        hCursor: unsafe { LoadCursorW(None, IDC_ARROW).unwrap_or_default() },
        hbrBackground: unsafe { util::window_background() },
        lpszMenuName: windows::core::PCWSTR::null(),
        lpszClassName: CLASS_NAME,
    };
    unsafe { RegisterClassW(&class) };
    let width = util::scale(dpi, 680);
    let height = util::scale(dpi, 340);
    let title = util::wide("设置 — Yania");
    let hwnd = unsafe {
        CreateWindowExW(
            WS_EX_DLGMODALFRAME,
            CLASS_NAME,
            util::pwstr(&title),
            WS_POPUP | WS_CAPTION | WS_SYSMENU | WS_VISIBLE,
            120,
            120,
            width,
            height,
            Some(owner),
            None,
            Some(instance),
            None,
        )
    }
    .unwrap_or_default();
    if hwnd.0.is_null() {
        return;
    }
    let root_caption = unsafe { util::static_text(hwnd, "知识库目录", 1, font) };
    let root_label = unsafe { util::static_text(hwnd, &super::root_label(), 2, font) };
    let choose = unsafe { util::button(hwnd, "选择目录…", 10, font) };
    let auto_check = unsafe { util::checkbox(hwnd, "随应用启动 MCP 服务", 11, font) };
    unsafe { util::set_checked(auto_check, super::auto_start_enabled()) };
    let port_caption = unsafe { util::static_text(hwnd, "MCP 端口", 3, font) };
    let port_edit = unsafe { util::edit(hwnd, "", 12, font, false) };
    let port = super::current_port().unwrap_or_else(crate::ui::default_mcp_port);
    unsafe { util::set_window_text(port_edit, &port.to_string()) };
    let apply_port = unsafe { util::button(hwnd, "应用端口", 13, font) };
    let reindex = unsafe { util::button(hwnd, "立即重建索引", 14, font) };
    let close = unsafe { util::button(hwnd, "关闭", 15, font) };
    let status = unsafe { util::static_text(hwnd, "", 4, font) };
    let s = |v: i32| util::scale(dpi, v);
    unsafe {
        util::move_child(root_caption, s(20), s(24), s(120), s(22));
        util::move_child(root_label, s(148), s(24), width - s(168), s(22));
        util::move_child(choose, width - s(150), s(58), s(130), s(30));
        util::move_child(auto_check, s(20), s(68), s(320), s(24));
        util::move_child(port_caption, s(20), s(112), s(120), s(22));
        util::move_child(port_edit, s(148), s(108), s(90), s(28));
        util::move_child(apply_port, s(248), s(108), s(100), s(30));
        util::move_child(reindex, s(20), s(156), s(150), s(32));
        util::move_child(close, width - s(120), height - s(56), s(100), s(32));
        util::move_child(status, s(20), height - s(52), width - s(160), s(24));
    }
    SETTINGS.with(|cell| {
        *cell.borrow_mut() = Some(SettingsState {
            hwnd,
            root_label,
            port_edit,
            auto_check,
            status,
            font,
        });
    });
    unsafe {
        let _ = ShowWindow(hwnd, SW_SHOW);
        let _ = SetForegroundWindow(hwnd);
    }
    let _ = (root_caption, port_caption);
    let _ = PathBuf::new();
}

fn refresh() {
    let handles = SETTINGS.with(|cell| {
        let borrow = cell.borrow();
        let state = borrow.as_ref()?;
        Some((state.root_label, state.port_edit, state.auto_check))
    });
    let Some((root_label, port_edit, auto_check)) = handles else {
        return;
    };
    let root = super::root_label();
    let port = super::current_port();
    let auto = super::auto_start_enabled();
    unsafe {
        util::set_window_text(root_label, &root);
        if let Some(port) = port {
            util::set_window_text(port_edit, &port.to_string());
        }
        util::set_checked(auto_check, auto);
    }
}

unsafe extern "system" fn settings_wndproc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match message {
        WM_CREATE => LRESULT(0),
        WM_COMMAND => {
            let id = unsafe { util::child_id(wparam) };
            match id {
                10 => unsafe {
                    if let Some(path) = super::choose_folder(hwnd) {
                        send_command(UiCommand::OpenWorkspace(path));
                        update_status(hwnd, "正在切换知识库…", false);
                    }
                },
                11 => {
                    let check =
                        SETTINGS.with(|cell| cell.borrow().as_ref().map(|state| state.auto_check));
                    let checked = check
                        .map(|check| unsafe { util::is_checked(check) })
                        .unwrap_or(false);
                    super::set_auto_start(checked);
                    update_status(hwnd, "已更新自动启动设置", false);
                }
                13 => {
                    let field =
                        SETTINGS.with(|cell| cell.borrow().as_ref().map(|state| state.port_edit));
                    let port = field.and_then(|field| unsafe { util::port_from_field(field) });
                    match port {
                        Some(port) => {
                            super::set_mcp_port(port);
                            update_status(hwnd, &format!("MCP 端口已设置为 {port}"), false);
                        }
                        None => update_status(hwnd, "端口必须是 1-65535 的整数", true),
                    }
                }
                14 => {
                    super::reindex();
                    update_status(hwnd, "正在重建索引…", false);
                }
                15 => {
                    let _ = unsafe { DestroyWindow(hwnd) };
                }
                _ => {}
            }
            LRESULT(0)
        }
        WM_CLOSE => {
            let _ = unsafe { DestroyWindow(hwnd) };
            LRESULT(0)
        }
        WM_DESTROY => {
            SETTINGS.with(|cell| {
                let mut borrow = cell.borrow_mut();
                if let Some(state) = borrow.take() {
                    drop(state);
                }
            });
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, message, wparam, lparam) },
    }
}

fn update_status(hwnd: HWND, message: &str, is_error: bool) {
    let status = SETTINGS.with(|cell| cell.borrow().as_ref().map(|state| state.status));
    if let Some(status) = status {
        unsafe {
            util::set_window_text(status, message);
        }
    }
    let _ = (hwnd, is_error);
}
