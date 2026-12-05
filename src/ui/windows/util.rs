//! Small Win32 helpers shared by the main window and the native dialogs.

use std::ffi::c_void;

use windows::Win32::Foundation::{
    COLORREF, HANDLE, HGLOBAL, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM,
};
use windows::Win32::Graphics::Gdi::{
    CLEARTYPE_QUALITY, CreateFontW, DEFAULT_CHARSET, DeleteObject, FF_DONTCARE,
    FONT_CLIP_PRECISION, FONT_OUTPUT_PRECISION, FW_BOLD, FW_NORMAL, GetSysColor, GetSysColorBrush,
    HBRUSH, HFONT, HGDIOBJ,
};
use windows::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData,
};
use windows::Win32::System::Memory::{GHND, GlobalAlloc, GlobalLock, GlobalUnlock};
use windows::Win32::UI::Controls::{
    BST_CHECKED, BST_UNCHECKED, LIST_VIEW_ITEM_FLAGS, LVCOLUMNW, LVCOLUMNW_MASK, LVITEMW,
    LVM_DELETEALLITEMS, LVM_INSERTCOLUMNW, LVM_INSERTITEMW, LVM_SETITEMTEXTW, LVNI_SELECTED,
    TCITEMHEADERA_MASK, TCITEMW, TCM_INSERTITEMW, WC_BUTTONW, WC_COMBOBOXW, WC_EDITW, WC_LISTVIEWW,
    WC_STATICW, WC_TABCONTROLW,
};
use windows::Win32::UI::Input::KeyboardAndMouse::EnableWindow;
use windows::Win32::UI::WindowsAndMessaging::{
    BM_GETCHECK, BM_SETCHECK, CB_ADDSTRING, CB_GETCURSEL, CB_GETLBTEXT, CB_SETCURSEL,
    CreateWindowExW, ES_AUTOHSCROLL, GetClientRect, GetDlgItem, GetWindowTextLengthW,
    GetWindowTextW, HMENU, IDYES, MB_ICONERROR, MB_ICONINFORMATION, MB_OK, MB_YESNO, MessageBoxW,
    MoveWindow, PostMessageW, SW_SHOW, SendMessageW, SetForegroundWindow, SetWindowTextW,
    ShowWindow, WINDOW_EX_STYLE, WINDOW_STYLE, WM_SETFONT, WS_BORDER, WS_CHILD, WS_EX_CLIENTEDGE,
    WS_VISIBLE, WS_VSCROLL,
};
use windows::core::PCWSTR;

use windows::Win32::UI::Controls::{
    LVS_REPORT, LVS_SINGLESEL, TVS_HASBUTTONS, TVS_HASLINES, TVS_LINESATROOT, TVS_SHOWSELALWAYS,
    WC_TREEVIEWW,
};
use windows::Win32::UI::WindowsAndMessaging::{BS_AUTOCHECKBOX, BS_PUSHBUTTON};

const CF_UNICODETEXT: u32 = 13;

pub fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

pub fn pwstr(text: &[u16]) -> PCWSTR {
    PCWSTR(text.as_ptr())
}

/// Read the full window text.
pub unsafe fn window_text(hwnd: HWND) -> String {
    if hwnd.0.is_null() {
        return String::new();
    }
    let len = unsafe { GetWindowTextLengthW(hwnd) }.max(0) as usize;
    let mut buf = vec![0u16; len + 1];
    let read = unsafe { GetWindowTextW(hwnd, &mut buf) }.max(0) as usize;
    String::from_utf16_lossy(&buf[..read.min(buf.len())])
}

pub unsafe fn set_window_text(hwnd: HWND, text: &str) {
    if hwnd.0.is_null() {
        return;
    }
    let text = wide(text);
    let _ = unsafe { SetWindowTextW(hwnd, pwstr(&text)) };
}

pub fn scale(dpi: u32, value: i32) -> i32 {
    ((value as i64 * dpi.max(96) as i64) / 96) as i32
}

pub unsafe fn client_rect(hwnd: HWND) -> RECT {
    let mut rect = RECT::default();
    let _ = unsafe { GetClientRect(hwnd, &mut rect) };
    rect
}

pub unsafe fn child_id(cmd: WPARAM) -> u16 {
    (cmd.0 & 0xffff) as u16
}

pub unsafe fn notify_code(cmd: WPARAM) -> u16 {
    ((cmd.0 >> 16) & 0xffff) as u16
}

pub fn menu_id(id: u16) -> HMENU {
    HMENU(id as usize as *mut c_void)
}

pub unsafe fn set_font(hwnd: HWND, font: HFONT) {
    if hwnd.0.is_null() || font.0.is_null() {
        return;
    }
    unsafe {
        SendMessageW(
            hwnd,
            WM_SETFONT,
            Some(WPARAM(font.0 as usize)),
            Some(LPARAM(1)),
        );
    }
}

pub unsafe fn make_font(dpi: u32, point_height: i32, bold: bool) -> HFONT {
    let height = -scale(dpi, point_height);
    unsafe {
        CreateFontW(
            height,
            0,
            0,
            0,
            if bold {
                FW_BOLD.0 as i32
            } else {
                FW_NORMAL.0 as i32
            },
            0,
            0,
            0,
            DEFAULT_CHARSET,
            FONT_OUTPUT_PRECISION(0),
            FONT_CLIP_PRECISION(0),
            CLEARTYPE_QUALITY,
            FF_DONTCARE.0 as u32,
            windows::core::w!("Segoe UI"),
        )
    }
}

pub unsafe fn destroy_font(font: &mut HFONT) {
    if !font.0.is_null() {
        unsafe {
            let _ = DeleteObject(HGDIOBJ(font.0));
        }
        font.0 = std::ptr::null_mut();
    }
}

pub unsafe fn create_control(
    parent: HWND,
    class: PCWSTR,
    text: &str,
    style: WINDOW_STYLE,
    ex_style: WINDOW_EX_STYLE,
    id: u16,
    font: HFONT,
) -> HWND {
    let text = wide(text);
    let hwnd = unsafe {
        CreateWindowExW(
            ex_style,
            class,
            pwstr(&text),
            style,
            0,
            0,
            10,
            10,
            Some(parent),
            Some(menu_id(id)),
            None,
            None,
        )
    }
    .unwrap_or_default();
    unsafe { set_font(hwnd, font) };
    hwnd
}

pub unsafe fn button(parent: HWND, text: &str, id: u16, font: HFONT) -> HWND {
    let style = WS_CHILD | WS_VISIBLE | WINDOW_STYLE(BS_PUSHBUTTON as u32);
    unsafe {
        create_control(
            parent,
            WC_BUTTONW,
            text,
            style,
            WINDOW_EX_STYLE(0),
            id,
            font,
        )
    }
}

pub unsafe fn static_text(parent: HWND, text: &str, id: u16, font: HFONT) -> HWND {
    unsafe {
        create_control(
            parent,
            WC_STATICW,
            text,
            WS_CHILD | WS_VISIBLE,
            WINDOW_EX_STYLE(0),
            id,
            font,
        )
    }
}

pub unsafe fn edit(parent: HWND, text: &str, id: u16, font: HFONT, multiline: bool) -> HWND {
    let mut style = WS_CHILD | WS_VISIBLE | WINDOW_STYLE(ES_AUTOHSCROLL as u32);
    if multiline {
        style |= WS_VSCROLL
            | WINDOW_STYLE(
                (windows::Win32::UI::WindowsAndMessaging::ES_MULTILINE
                    | windows::Win32::UI::WindowsAndMessaging::ES_WANTRETURN
                    | windows::Win32::UI::WindowsAndMessaging::ES_AUTOVSCROLL)
                    as u32,
            );
    }
    unsafe { create_control(parent, WC_EDITW, text, style, WS_EX_CLIENTEDGE, id, font) }
}

pub unsafe fn checkbox(parent: HWND, text: &str, id: u16, font: HFONT) -> HWND {
    let style = WS_CHILD | WS_VISIBLE | WINDOW_STYLE(BS_AUTOCHECKBOX as u32);
    unsafe {
        create_control(
            parent,
            WC_BUTTONW,
            text,
            style,
            WINDOW_EX_STYLE(0),
            id,
            font,
        )
    }
}

pub unsafe fn combo(parent: HWND, id: u16, font: HFONT, editable: bool) -> HWND {
    let base = if editable {
        windows::Win32::UI::WindowsAndMessaging::CBS_DROPDOWN
    } else {
        windows::Win32::UI::WindowsAndMessaging::CBS_DROPDOWNLIST
    };
    let style = WS_CHILD | WS_VISIBLE | WS_VSCROLL | WINDOW_STYLE(base as u32);
    unsafe {
        create_control(
            parent,
            WC_COMBOBOXW,
            "",
            style,
            WINDOW_EX_STYLE(0),
            id,
            font,
        )
    }
}

pub unsafe fn list_view(parent: HWND, id: u16, font: HFONT) -> HWND {
    let style =
        WS_CHILD | WS_VISIBLE | WS_BORDER | WINDOW_STYLE((LVS_REPORT | LVS_SINGLESEL) as u32);
    unsafe { create_control(parent, WC_LISTVIEWW, "", style, WS_EX_CLIENTEDGE, id, font) }
}

pub unsafe fn tree_view(parent: HWND, id: u16, font: HFONT) -> HWND {
    let style = WS_CHILD
        | WS_VISIBLE
        | WS_BORDER
        | WINDOW_STYLE(
            (TVS_HASBUTTONS | TVS_HASLINES | TVS_LINESATROOT | TVS_SHOWSELALWAYS) as u32,
        );
    unsafe { create_control(parent, WC_TREEVIEWW, "", style, WS_EX_CLIENTEDGE, id, font) }
}

pub unsafe fn tab_control(parent: HWND, id: u16, font: HFONT) -> HWND {
    unsafe {
        create_control(
            parent,
            WC_TABCONTROLW,
            "",
            WS_CHILD | WS_VISIBLE,
            WINDOW_EX_STYLE(0),
            id,
            font,
        )
    }
}

pub unsafe fn set_checked(hwnd: HWND, checked: bool) {
    let value = if checked {
        WPARAM(BST_CHECKED.0 as usize)
    } else {
        WPARAM(BST_UNCHECKED.0 as usize)
    };
    unsafe {
        SendMessageW(hwnd, BM_SETCHECK, Some(value), Some(LPARAM(0)));
    }
}

pub unsafe fn is_checked(hwnd: HWND) -> bool {
    let value = unsafe { SendMessageW(hwnd, BM_GETCHECK, None, None) };
    value.0 as u32 == BST_CHECKED.0
}

pub unsafe fn combo_add(hwnd: HWND, value: &str) {
    let value = wide(value);
    unsafe {
        SendMessageW(
            hwnd,
            CB_ADDSTRING,
            None,
            Some(LPARAM(value.as_ptr() as isize)),
        );
    }
}

pub unsafe fn combo_select(hwnd: HWND, index: i32) {
    unsafe {
        SendMessageW(
            hwnd,
            CB_SETCURSEL,
            Some(WPARAM(index.max(0) as usize)),
            None,
        );
    }
}

pub unsafe fn combo_index(hwnd: HWND) -> i32 {
    unsafe { SendMessageW(hwnd, CB_GETCURSEL, None, None).0 as i32 }
}

pub unsafe fn combo_text(hwnd: HWND) -> String {
    let index = unsafe { combo_index(hwnd) };
    if index < 0 {
        return unsafe { window_text(hwnd) };
    }
    let mut buf = vec![0u16; 512];
    let copied = unsafe {
        SendMessageW(
            hwnd,
            CB_GETLBTEXT,
            Some(WPARAM(index as usize)),
            Some(LPARAM(buf.as_mut_ptr() as isize)),
        )
    };
    let copied = copied.0.max(0) as usize;
    let end = buf
        .iter()
        .position(|c| *c == 0)
        .unwrap_or(copied.min(buf.len()));
    String::from_utf16_lossy(&buf[..end])
}

pub unsafe fn set_list_columns(hwnd: HWND, columns: &[(&str, i32)]) {
    for (index, (title, width)) in columns.iter().enumerate() {
        let mut text = wide(title);
        let column = LVCOLUMNW {
            mask: LVCOLUMNW_MASK(0x1 | 0x2 | 0x4),
            fmt: Default::default(),
            cx: *width,
            pszText: windows::core::PWSTR(text.as_mut_ptr()),
            cchTextMax: 0,
            iSubItem: index as i32,
            iImage: 0,
            iOrder: 0,
            cxMin: 0,
            cxDefault: 0,
            cxIdeal: 0,
        };
        unsafe {
            SendMessageW(
                hwnd,
                LVM_INSERTCOLUMNW,
                Some(WPARAM(index)),
                Some(LPARAM(&column as *const _ as isize)),
            );
        }
    }
}

pub unsafe fn clear_list(hwnd: HWND) {
    unsafe {
        SendMessageW(hwnd, LVM_DELETEALLITEMS, None, None);
    }
}

pub unsafe fn add_list_row(hwnd: HWND, values: &[String]) {
    let first = values.first().map(|v| wide(v)).unwrap_or_else(|| wide(""));
    let mut item = LVITEMW {
        mask: LIST_VIEW_ITEM_FLAGS(0x1 | 0x2),
        iItem: 0,
        iSubItem: 0,
        pszText: windows::core::PWSTR(first.as_ptr() as *mut u16),
        cchTextMax: 0,
        ..Default::default()
    };
    let row = unsafe {
        SendMessageW(
            hwnd,
            LVM_INSERTITEMW,
            None,
            Some(LPARAM(&mut item as *mut _ as isize)),
        )
    }
    .0 as i32;
    for (sub, value) in values.iter().enumerate().skip(1) {
        let mut text = wide(value);
        let mut item = LVITEMW {
            mask: LIST_VIEW_ITEM_FLAGS(0x1),
            iItem: row,
            iSubItem: sub as i32,
            pszText: windows::core::PWSTR(text.as_mut_ptr()),
            cchTextMax: 0,
            ..Default::default()
        };
        unsafe {
            SendMessageW(
                hwnd,
                LVM_SETITEMTEXTW,
                Some(WPARAM(row as usize)),
                Some(LPARAM(&mut item as *mut _ as isize)),
            );
        }
    }
}

pub unsafe fn selected_list_row(hwnd: HWND) -> Option<usize> {
    let index = unsafe {
        SendMessageW(
            hwnd,
            windows::Win32::UI::Controls::LVM_GETNEXTITEM,
            Some(WPARAM(usize::MAX)),
            Some(LPARAM(LVNI_SELECTED as isize)),
        )
    }
    .0;
    if index < 0 {
        None
    } else {
        Some(index as usize)
    }
}

pub unsafe fn select_list_row(hwnd: HWND, row: usize) {
    let state = windows::Win32::UI::Controls::LIST_VIEW_ITEM_STATE_FLAGS(
        windows::Win32::UI::Controls::LVIS_SELECTED.0
            | windows::Win32::UI::Controls::LVIS_FOCUSED.0,
    );
    let mut item = LVITEMW {
        mask: windows::Win32::UI::Controls::LVIF_STATE,
        state,
        stateMask: state,
        ..Default::default()
    };
    unsafe {
        SendMessageW(
            hwnd,
            windows::Win32::UI::Controls::LVM_SETITEMSTATE,
            Some(WPARAM(row)),
            Some(LPARAM(&mut item as *mut _ as isize)),
        );
    }
}

pub unsafe fn add_tab(hwnd: HWND, index: usize, title: &str) {
    let mut text = wide(title);
    let item = TCITEMW {
        mask: TCITEMHEADERA_MASK(0x1),
        dwState: Default::default(),
        dwStateMask: Default::default(),
        pszText: windows::core::PWSTR(text.as_mut_ptr()),
        cchTextMax: 0,
        iImage: 0,
        lParam: LPARAM(0),
    };
    unsafe {
        SendMessageW(
            hwnd,
            TCM_INSERTITEMW,
            Some(WPARAM(index)),
            Some(LPARAM(&item as *const _ as isize)),
        );
    }
}

pub unsafe fn tab_rect(hwnd: HWND) -> RECT {
    let mut rect = unsafe { client_rect(hwnd) };
    unsafe {
        SendMessageW(
            hwnd,
            windows::Win32::UI::Controls::TCM_ADJUSTRECT,
            Some(WPARAM(0)),
            Some(LPARAM(&mut rect as *mut _ as isize)),
        );
    }
    rect
}

pub unsafe fn info_box(parent: HWND, title: &str, text: &str) {
    let text = wide(text);
    let title = wide(title);
    unsafe {
        MessageBoxW(
            Some(parent),
            pwstr(&text),
            pwstr(&title),
            MB_OK | MB_ICONINFORMATION,
        );
    }
}

pub unsafe fn error_box(parent: HWND, title: &str, text: &str) {
    let text = wide(text);
    let title = wide(title);
    unsafe {
        MessageBoxW(
            Some(parent),
            pwstr(&text),
            pwstr(&title),
            MB_OK | MB_ICONERROR,
        );
    }
}

pub unsafe fn confirm(parent: HWND, title: &str, text: &str) -> bool {
    let text = wide(text);
    let title = wide(title);
    let result = unsafe {
        MessageBoxW(
            Some(parent),
            pwstr(&text),
            pwstr(&title),
            MB_YESNO | MB_ICONINFORMATION,
        )
    };
    result == IDYES
}

/// Copy UTF-16 text to the Windows clipboard. Returns whether the copy succeeded.
pub unsafe fn copy_text(owner: HWND, text: &str) -> bool {
    let data = wide(text);
    let bytes = data.len() * std::mem::size_of::<u16>();
    unsafe {
        if OpenClipboard(Some(owner)).is_err() {
            return false;
        }
        let _ = EmptyClipboard();
        let Ok(handle) = GlobalAlloc(GHND, bytes) else {
            let _ = CloseClipboard();
            return false;
        };
        let ptr = GlobalLock(handle) as *mut u16;
        if ptr.is_null() {
            let _ = CloseClipboard();
            return false;
        }
        std::ptr::copy_nonoverlapping(data.as_ptr(), ptr, data.len());
        let _ = GlobalUnlock(handle);
        let result = SetClipboardData(CF_UNICODETEXT, Some(HANDLE(handle.0)));
        let _ = CloseClipboard();
        result.is_ok()
    }
}

pub unsafe fn bring_to_front(hwnd: HWND) {
    unsafe {
        let _ = ShowWindow(hwnd, SW_SHOW);
        let _ = SetForegroundWindow(hwnd);
    }
}

pub unsafe fn enable(hwnd: HWND, enabled: bool) {
    unsafe {
        let _ = EnableWindow(hwnd, enabled);
    }
}

pub unsafe fn move_child(hwnd: HWND, x: i32, y: i32, width: i32, height: i32) {
    let _ = unsafe { MoveWindow(hwnd, x, y, width.max(0), height.max(0), true) };
}

pub unsafe fn system_color(index: i32) -> COLORREF {
    unsafe {
        COLORREF(GetSysColor(windows::Win32::Graphics::Gdi::SYS_COLOR_INDEX(
            index,
        )))
    }
}

pub unsafe fn window_background() -> HBRUSH {
    unsafe { GetSysColorBrush(windows::Win32::Graphics::Gdi::COLOR_WINDOW) }
}

pub fn point_to_isize(point: POINT) -> (isize, isize) {
    (point.x as isize, point.y as isize)
}

pub fn lresult(value: isize) -> LRESULT {
    LRESULT(value)
}

#[allow(dead_code)]
pub type RawHandle = *mut c_void;

#[allow(dead_code)]
pub type RawHglobal = HGLOBAL;

/// Read the port from a text field; `None` when the value is not a valid TCP port.
pub unsafe fn port_from_field(hwnd: HWND) -> Option<u16> {
    unsafe { window_text(hwnd) }
        .trim()
        .parse::<u16>()
        .ok()
        .filter(|p| *p > 0)
}

pub unsafe fn post(hwnd: HWND, message: u32, wparam: WPARAM, lparam: LPARAM) {
    let _ = unsafe { PostMessageW(Some(hwnd), message, wparam, lparam) };
}

pub unsafe fn item_text(hwnd: HWND, id: i32) -> String {
    match unsafe { GetDlgItem(Some(hwnd), id) } {
        Ok(control) => unsafe { window_text(control) },
        Err(_) => String::new(),
    }
}
