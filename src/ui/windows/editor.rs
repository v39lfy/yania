//! RichEdit editor and read-only Markdown preview.
//!
//! `Msftedit.dll` provides the `RICHEDIT50W` class. Editing uses a plain-text RichEdit (native
//! IME, undo, selection and clipboard); the preview loads RTF produced by
//! [`crate::ui::markdown::render_rtf`] through `EM_STREAMIN`, so only safe, parsed Markdown reaches
//! the control.

use std::sync::OnceLock;

use windows::Win32::Foundation::{COLORREF, HANDLE, HWND, LPARAM, WPARAM};
use windows::Win32::Graphics::Gdi::{COLOR_WINDOW, GetSysColor};
use windows::Win32::System::LibraryLoader::LoadLibraryW;
use windows::Win32::UI::Controls::RichEdit::{EDITSTREAM, EM_SETBKGNDCOLOR, EM_STREAMIN, SF_RTF};
use windows::Win32::UI::Controls::{EM_LINEFROMCHAR, EM_SCROLLCARET, EM_SETREADONLY, EM_SETSEL};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, ES_AUTOVSCROLL, ES_MULTILINE, ES_NOHIDESEL, ES_READONLY, ES_WANTRETURN, HMENU,
    SendMessageW, WINDOW_STYLE, WM_SETFONT, WS_CHILD, WS_EX_CLIENTEDGE, WS_VISIBLE, WS_VSCROLL,
};
use windows::core::w;

use super::util;

static MTM_LOADED: OnceLock<bool> = OnceLock::new();

pub struct EditorViews {
    pub edit: HWND,
    pub preview: HWND,
}

/// Load `Msftedit.dll` once. Returns whether RichEdit is available.
pub fn init() -> bool {
    *MTM_LOADED.get_or_init(|| unsafe { LoadLibraryW(w!("Msftedit.dll")).is_ok() })
}

unsafe fn rich_edit(
    parent: HWND,
    id: u16,
    font: windows::Win32::Graphics::Gdi::HFONT,
    read_only: bool,
) -> HWND {
    let mut style = WS_CHILD
        | WS_VISIBLE
        | WS_VSCROLL
        | WINDOW_STYLE((ES_MULTILINE | ES_WANTRETURN | ES_AUTOVSCROLL | ES_NOHIDESEL) as u32);
    if read_only {
        style |= WINDOW_STYLE(ES_READONLY as u32);
    }
    let hwnd = unsafe {
        CreateWindowExW(
            WS_EX_CLIENTEDGE,
            w!("RICHEDIT50W"),
            w!(""),
            style,
            0,
            0,
            100,
            100,
            Some(parent),
            Some(HMENU(id as usize as *mut _)),
            None,
            None,
        )
    }
    .unwrap_or_default();
    unsafe {
        SendMessageW(
            hwnd,
            WM_SETFONT,
            Some(WPARAM(font.0 as usize)),
            Some(LPARAM(1)),
        );
        let background = COLORREF(GetSysColor(COLOR_WINDOW));
        SendMessageW(
            hwnd,
            EM_SETBKGNDCOLOR,
            Some(WPARAM(0)),
            Some(LPARAM(background.0 as isize)),
        );
    }
    hwnd
}

pub unsafe fn build(parent: HWND, font: windows::Win32::Graphics::Gdi::HFONT) -> EditorViews {
    EditorViews {
        edit: unsafe { rich_edit(parent, super::ID_EDITOR, font, false) },
        preview: unsafe { rich_edit(parent, super::ID_PREVIEW, font, true) },
    }
}

pub unsafe fn set_font(edit: HWND, preview: HWND, font: windows::Win32::Graphics::Gdi::HFONT) {
    for hwnd in [edit, preview] {
        unsafe {
            SendMessageW(
                hwnd,
                WM_SETFONT,
                Some(WPARAM(font.0 as usize)),
                Some(LPARAM(1)),
            );
        }
    }
}

pub unsafe fn text(edit: HWND) -> String {
    unsafe { util::window_text(edit) }
}

pub unsafe fn set_text(edit: HWND, value: &str) {
    unsafe { util::set_window_text(edit, value) };
}

pub unsafe fn set_read_only(edit: HWND, read_only: bool) {
    unsafe {
        SendMessageW(
            edit,
            EM_SETREADONLY,
            Some(WPARAM(if read_only { 1 } else { 0 })),
            Some(LPARAM(0)),
        );
    }
}

struct StreamContext {
    bytes: Vec<u8>,
    offset: usize,
}

unsafe extern "system" fn stream_callback(
    cookie: usize,
    buffer: *mut u8,
    capacity: i32,
    written: *mut i32,
) -> u32 {
    if cookie == 0 || buffer.is_null() || written.is_null() {
        return 1;
    }
    let context = unsafe { &mut *(cookie as *mut StreamContext) };
    let capacity = capacity.max(0) as usize;
    let remaining = context.bytes.len().saturating_sub(context.offset);
    let count = remaining.min(capacity);
    if count > 0 {
        unsafe {
            std::ptr::copy_nonoverlapping(
                context.bytes.as_ptr().add(context.offset),
                buffer,
                count,
            );
            *written = count as i32;
        }
        context.offset += count;
    } else {
        unsafe { *written = 0 };
    }
    // 0 = continue/EOF (the caller distinguishes by cb == 0).
    0
}

/// Parse Markdown and stream the safe RTF rendering into the read-only preview.
pub unsafe fn set_preview(preview: HWND, markdown: &str) {
    let doc = crate::ui::markdown::parse_markdown(markdown);
    let rtf = crate::ui::markdown::render_rtf(&doc);
    let mut context = Box::new(StreamContext {
        bytes: rtf.into_bytes(),
        offset: 0,
    });
    let cookie = (&mut *context) as *mut StreamContext as usize;
    let stream = EDITSTREAM {
        dwCookie: cookie,
        dwError: 0,
        pfnCallback: Some(stream_callback),
    };
    unsafe {
        SendMessageW(
            preview,
            EM_STREAMIN,
            Some(WPARAM(SF_RTF as usize)),
            Some(LPARAM(&stream as *const _ as isize)),
        );
    }
    // The callback runs synchronously inside EM_STREAMIN.
    drop(context);
}

/// Move the caret to a 1-based line and scroll it into view.
pub unsafe fn jump_to_line(edit: HWND, line: u32) {
    let content = unsafe { text(edit) };
    let mut offset = 0usize;
    for (index, segment) in content.split_inclusive('\n').enumerate() {
        if index + 1 >= line.max(1) as usize {
            break;
        }
        offset += segment.encode_utf16().count();
    }
    let total = content.encode_utf16().count();
    let start = offset.min(total);
    unsafe {
        SendMessageW(
            edit,
            EM_SETSEL,
            Some(WPARAM(start)),
            Some(LPARAM(start as isize)),
        );
        SendMessageW(edit, EM_SCROLLCARET, None, None);
    }
}

/// The RichEdit line index of the caret (used only by diagnostics/tests).
pub unsafe fn caret_line(edit: HWND) -> i32 {
    let result = unsafe { SendMessageW(edit, EM_LINEFROMCHAR, Some(WPARAM(usize::MAX)), None) };
    result.0 as i32
}

#[allow(dead_code)]
fn _keep_handle_type(_handle: HANDLE) {}
