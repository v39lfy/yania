//! OAuth consent dialog.
//!
//! Triggered by `UiEvent::OAuthConsentRequested`. Shows the requesting client, lets the user
//! create a new Bot or bind an existing one, and echoes (never silently clears) that Bot's current
//! ACL before approval. Deny rules default to Read+Write+Delete; Allow defaults to Read.

use std::cell::RefCell;

use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::Graphics::Gdi::HFONT;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Controls::LVN_ITEMCHANGED;
use windows::Win32::UI::WindowsAndMessaging::{
    CBN_SELCHANGE, CreateWindowExW, DefWindowProcW, DestroyWindow, HICON, HWND_TOPMOST, IDC_ARROW,
    LoadCursorW, RegisterClassW, SW_SHOW, SWP_NOMOVE, SWP_NOSIZE, SWP_SHOWWINDOW,
    SetForegroundWindow, SetWindowPos, ShowWindow, WM_CLOSE, WM_COMMAND, WM_CREATE, WM_DESTROY,
    WM_NOTIFY, WNDCLASSW, WS_CAPTION, WS_EX_DLGMODALFRAME, WS_EX_TOPMOST, WS_POPUP, WS_SYSMENU,
    WS_VISIBLE,
};

use crate::auth::policy::{AclRule, Effect, ScopeType};
use crate::ui::{ConsentPromptData, UiBotChoice};

use super::util;
use super::{resolve_consent, scope_for_text, with_state};

const CLASS_NAME: windows::core::PCWSTR = windows::core::w!("YaniaConsentWindow");

const ID_MODE: u16 = 1;
const ID_BOT: u16 = 2;
const ID_NAME: u16 = 3;
const ID_RULES: u16 = 4;
const ID_EFFECT: u16 = 5;
const ID_SCOPE: u16 = 6;
const ID_READ: u16 = 7;
const ID_WRITE: u16 = 8;
const ID_DELETE: u16 = 9;
const ID_ADD: u16 = 10;
const ID_REMOVE: u16 = 11;
const ID_APPROVE: u16 = 12;
const ID_REJECT: u16 = 13;
const ID_STATUS: u16 = 14;
const ID_CLIENT: u16 = 20;
const ID_DETAIL: u16 = 21;

struct ConsentState {
    hwnd: HWND,
    data: ConsentPromptData,
    mode: HWND,
    bot: HWND,
    name: HWND,
    rules: HWND,
    effect: HWND,
    scope: HWND,
    read: HWND,
    write: HWND,
    delete: HWND,
    approve: HWND,
    reject: HWND,
    status: HWND,
    pending: Vec<AclRule>,
    font: HFONT,
    dpi: u32,
}

thread_local! {
    static CONSENT: RefCell<Option<ConsentState>> = const { RefCell::new(None) };
}

pub fn show(data: ConsentPromptData) {
    // A newer request supersedes a stale sheet.
    let old = CONSENT.with(|cell| cell.borrow().as_ref().map(|s| s.hwnd));
    if let Some(hwnd) = old {
        unsafe {
            let _ = DestroyWindow(hwnd);
        }
    }
    unsafe { create(data) };
}

unsafe fn create(data: ConsentPromptData) {
    let owner = super::main_window();
    let font = with_state(|s| s.font).unwrap_or(HFONT(std::ptr::null_mut()));
    let dpi = with_state(|s| s.dpi).unwrap_or(96);
    let instance = with_state(|s| s.instance).unwrap_or_else(|| unsafe {
        GetModuleHandleW(None)
            .map(|m| windows::Win32::Foundation::HINSTANCE(m.0))
            .unwrap_or_default()
    });
    let class = WNDCLASSW {
        style: Default::default(),
        lpfnWndProc: Some(consent_wndproc),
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
    let width = util::scale(dpi, 860);
    let height = util::scale(dpi, 700);
    let title = util::wide(&format!("OAuth 授权请求 — {}", data.client_name));
    let hwnd = unsafe {
        CreateWindowExW(
            WS_EX_DLGMODALFRAME | WS_EX_TOPMOST,
            CLASS_NAME,
            util::pwstr(&title),
            WS_POPUP | WS_CAPTION | WS_SYSMENU | WS_VISIBLE,
            80,
            80,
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
    let s = |v: i32| util::scale(dpi, v);
    let client = unsafe { util::static_text(hwnd, "", ID_CLIENT, font) };
    let detail = unsafe { util::static_text(hwnd, "", ID_DETAIL, font) };
    let mode = unsafe { util::combo(hwnd, ID_MODE, font, false) };
    unsafe {
        util::combo_add(mode, "新建 Bot");
        util::combo_add(mode, "使用现有 Bot");
        util::combo_select(mode, 0);
    }
    let bot = unsafe { util::combo(hwnd, ID_BOT, font, false) };
    for entry in &data.bots {
        unsafe { util::combo_add(bot, &entry.bot.name) };
    }
    if !data.bots.is_empty() {
        unsafe { util::combo_select(bot, 0) };
    }
    unsafe { util::enable(bot, false) };
    let name = unsafe { util::edit(hwnd, &data.client_name, ID_NAME, font, false) };
    let rules = unsafe { util::list_view(hwnd, ID_RULES, font) };
    unsafe {
        util::set_list_columns(
            rules,
            &[
                ("效果", 80),
                ("范围", 300),
                ("读", 46),
                ("写", 46),
                ("删", 46),
            ],
        );
    }
    let effect = unsafe { util::combo(hwnd, ID_EFFECT, font, false) };
    unsafe {
        util::combo_add(effect, "Allow");
        util::combo_add(effect, "Deny");
        util::combo_select(effect, 0);
    }
    let scope = unsafe { util::combo(hwnd, ID_SCOPE, font, true) };
    unsafe {
        util::combo_add(scope, "全部");
        for option in super::catalog_scope_options() {
            util::combo_add(scope, &option);
        }
        util::combo_select(scope, 0);
    }
    let read = unsafe { util::checkbox(hwnd, "读取", ID_READ, font) };
    let write = unsafe { util::checkbox(hwnd, "写入", ID_WRITE, font) };
    let delete = unsafe { util::checkbox(hwnd, "删除", ID_DELETE, font) };
    unsafe { util::set_checked(read, true) };
    let add = unsafe { util::button(hwnd, "添加规则", ID_ADD, font) };
    let remove = unsafe { util::button(hwnd, "移除所选", ID_REMOVE, font) };
    let approve = unsafe { util::button(hwnd, "批准授权", ID_APPROVE, font) };
    let reject = unsafe { util::button(hwnd, "拒绝", ID_REJECT, font) };
    let status = unsafe { util::static_text(hwnd, "请确认授权范围", ID_STATUS, font) };

    let client_text = format!("客户端：{}  ({})", data.client_name, data.client_id);
    let scope_text = if data.suggested_scopes.is_empty() {
        String::new()
    } else {
        format!("  ·  请求范围：{}", data.suggested_scopes.join(", "))
    };
    let detail_text = format!("回调地址：{}{}", data.redirect_uri, scope_text);
    unsafe {
        util::set_window_text(client, &client_text);
        util::set_window_text(detail, &detail_text);
        util::move_child(client, s(20), s(16), width - s(40), s(24));
        util::move_child(detail, s(20), s(42), width - s(40), s(38));
        util::move_child(mode, s(20), s(88), s(180), s(28));
        util::move_child(bot, s(210), s(88), s(240), s(300));
        util::move_child(name, s(460), s(88), s(240), s(28));
        util::move_child(rules, s(20), s(130), width - s(40), s(250));
        util::move_child(effect, s(20), s(396), s(100), s(200));
        util::move_child(scope, s(130), s(396), s(360), s(200));
        util::move_child(read, s(504), s(398), s(70), s(24));
        util::move_child(write, s(574), s(398), s(70), s(24));
        util::move_child(delete, s(644), s(398), s(70), s(24));
        util::move_child(add, s(20), s(434), s(100), s(30));
        util::move_child(remove, s(130), s(434), s(100), s(30));
        util::move_child(status, s(20), s(480), width - s(40), s(24));
        util::move_child(reject, width - s(250), height - s(56), s(100), s(32));
        util::move_child(approve, width - s(140), height - s(56), s(120), s(32));
    }

    let state = ConsentState {
        hwnd,
        data,
        mode,
        bot,
        name,
        rules,
        effect,
        scope,
        read,
        write,
        delete,
        approve,
        reject,
        status,
        pending: Vec::new(),
        font,
        dpi,
    };
    CONSENT.with(|cell| {
        *cell.borrow_mut() = Some(state);
    });
    refresh_rules();
    unsafe {
        let _ = ShowWindow(hwnd, SW_SHOW);
        let _ = SetWindowPos(
            hwnd,
            Some(HWND_TOPMOST),
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_SHOWWINDOW,
        );
        let _ = SetForegroundWindow(hwnd);
        let _ = windows::Win32::UI::Input::KeyboardAndMouse::SetActiveWindow(hwnd);
    }
    let _ = (font, dpi);
}

fn refresh_rules() {
    let Some((list, status, pending)) = CONSENT.with(|cell| {
        let borrow = cell.borrow();
        let state = borrow.as_ref()?;
        Some((state.rules, state.status, state.pending.clone()))
    }) else {
        return;
    };
    unsafe { util::clear_list(list) };
    for rule in &pending {
        let effect = match &rule.effect {
            Effect::Allow => "Allow",
            Effect::Deny => "Deny",
        };
        let scope = match &rule.scope {
            ScopeType::All => "全部".to_string(),
            ScopeType::Group(path) | ScopeType::File(path) => path.clone(),
        };
        let row = [
            effect.to_string(),
            scope,
            yes(rule.can_read),
            yes(rule.can_write),
            yes(rule.can_delete),
        ];
        unsafe { util::add_list_row(list, &row) };
    }
    unsafe {
        util::set_window_text(
            status,
            if pending.is_empty() {
                "尚未添加规则"
            } else {
                "规则将在批准后生效；Deny 始终优先"
            },
        );
    }
}

fn yes(value: bool) -> String {
    if value { "✓" } else { "—" }.to_string()
}

fn set_effect_defaults() {
    let Some((effect, read, write, delete)) = CONSENT.with(|cell| {
        let borrow = cell.borrow();
        let state = borrow.as_ref()?;
        Some((state.effect, state.read, state.write, state.delete))
    }) else {
        return;
    };
    let deny = unsafe { util::combo_index(effect) } == 1;
    unsafe {
        util::set_checked(read, true);
        util::set_checked(write, deny);
        util::set_checked(delete, deny);
    }
}

fn current_mode() -> i32 {
    let combo = CONSENT.with(|cell| cell.borrow().as_ref().map(|s| s.mode));
    match combo {
        Some(combo) => unsafe { util::combo_index(combo) },
        None => 0,
    }
}

fn selected_bot() -> Option<(i64, Vec<AclRule>)> {
    let combo = CONSENT.with(|cell| cell.borrow().as_ref().map(|s| s.bot))?;
    let index = unsafe { util::combo_index(combo) };
    if index < 0 {
        return None;
    }
    CONSENT.with(|cell| {
        let borrow = cell.borrow();
        let state = borrow.as_ref()?;
        let entry = state.data.bots.get(index as usize)?;
        Some((entry.bot.id, entry.rules.clone()))
    })
}

fn mode_changed() {
    let existing = current_mode() == 1;
    let rules = selected_bot().map(|(_, rules)| rules).unwrap_or_default();
    let controls = CONSENT.with(|cell| {
        let mut borrow = cell.borrow_mut();
        let state = borrow.as_mut()?;
        state.pending = if existing { rules } else { Vec::new() };
        Some((state.name, state.bot))
    });
    if let Some((name, bot)) = controls {
        unsafe {
            util::enable(name, !existing);
            util::enable(bot, existing);
        }
    }
    refresh_rules();
    let has_bots = CONSENT.with(|cell| {
        cell.borrow()
            .as_ref()
            .map(|s| !s.data.bots.is_empty())
            .unwrap_or(false)
    });
    if existing && !has_bots {
        set_status("没有可用的 Bot，请改为新建 Bot", true);
    } else if existing {
        set_status("已载入所选 Bot 的现有规则（不会静默清空）", false);
    }
}

fn bot_changed() {
    if current_mode() != 1 {
        return;
    }
    let rules = selected_bot().map(|(_, rules)| rules).unwrap_or_default();
    CONSENT.with(|cell| {
        if let Some(state) = cell.borrow_mut().as_mut() {
            state.pending = rules;
        }
    });
    refresh_rules();
}

fn add_rule() {
    let Some((effect_combo, scope_combo, read_check, write_check, delete_check, status)) = CONSENT
        .with(|cell| {
            let borrow = cell.borrow();
            let state = borrow.as_ref()?;
            Some((
                state.effect,
                state.scope,
                state.read,
                state.write,
                state.delete,
                state.status,
            ))
        })
    else {
        return;
    };
    let effect = if unsafe { util::combo_index(effect_combo) } == 1 {
        Effect::Deny
    } else {
        Effect::Allow
    };
    let scope_text = unsafe { util::combo_text(scope_combo) };
    let scope = scope_for_text(&scope_text);
    let mut read = unsafe { util::is_checked(read_check) };
    let mut write = unsafe { util::is_checked(write_check) };
    let mut delete = unsafe { util::is_checked(delete_check) };
    if !read && !write && !delete {
        unsafe { util::set_window_text(status, "请至少选择一个权限") };
        return;
    }
    if effect == Effect::Deny {
        read = true;
        write = true;
        delete = true;
    }
    CONSENT.with(|cell| {
        if let Some(state) = cell.borrow_mut().as_mut() {
            state
                .pending
                .push(AclRule::with_effect(effect, scope, read, write, delete));
        }
    });
    refresh_rules();
}

fn remove_rule() {
    let Some(list) = CONSENT.with(|cell| cell.borrow().as_ref().map(|s| s.rules)) else {
        return;
    };
    let Some(index) = (unsafe { util::selected_list_row(list) }) else {
        return;
    };
    CONSENT.with(|cell| {
        if let Some(state) = cell.borrow_mut().as_mut() {
            if index < state.pending.len() {
                state.pending.remove(index);
            }
        }
    });
    refresh_rules();
}

fn approve() {
    let mode = current_mode();
    let name_field = CONSENT.with(|cell| cell.borrow().as_ref().map(|s| s.name));
    let name = name_field.map(|field| unsafe { util::window_text(field) });
    // Resolve the selected existing Bot before entering the `CONSENT` borrow: `selected_bot`
    // reads a Win32 combo box with `SendMessageW`, which can re-enter this window's WndProc.
    let existing_bot = if mode == 1 {
        selected_bot().map(|(bot_id, _)| bot_id)
    } else {
        None
    };
    let outcome = CONSENT.with(|cell| {
        let borrow = cell.borrow();
        let state = borrow.as_ref()?;
        if mode == 1 {
            let bot_id = existing_bot?;
            Some((
                state.data.consent_id.clone(),
                UiBotChoice::Existing(bot_id),
                state.pending.clone(),
            ))
        } else {
            let name = name.clone()?;
            if name.trim().is_empty() {
                return None;
            }
            if state.pending.is_empty() {
                return None;
            }
            Some((
                state.data.consent_id.clone(),
                UiBotChoice::New {
                    name: name.trim().to_string(),
                    description: format!("OAuth 客户端 {}", state.data.client_name),
                },
                state.pending.clone(),
            ))
        }
    });
    let Some((consent_id, choice, rules)) = outcome else {
        if mode == 1 {
            set_status("请选择一个现有 Bot", true);
        } else if name.is_some_and(|name| name.trim().is_empty()) {
            set_status("Bot 名称不能为空", true);
        } else {
            set_status("新建 Bot 至少需要一条 ACL 规则", true);
        }
        return;
    };
    resolve_consent(consent_id, true, choice, rules);
    close();
}

fn reject() {
    let consent_id = CONSENT.with(|cell| cell.borrow().as_ref().map(|s| s.data.consent_id.clone()));
    if let Some(consent_id) = consent_id {
        resolve_consent(
            consent_id,
            false,
            UiBotChoice::New {
                name: "rejected".to_string(),
                description: String::new(),
            },
            Vec::new(),
        );
    }
    close();
}

fn close() {
    let hwnd = CONSENT.with(|cell| cell.borrow().as_ref().map(|s| s.hwnd));
    if let Some(hwnd) = hwnd {
        let _ = unsafe { DestroyWindow(hwnd) };
    }
}

fn set_status(message: &str, is_error: bool) {
    let _ = is_error;
    let status = CONSENT.with(|cell| cell.borrow().as_ref().map(|s| s.status));
    if let Some(status) = status {
        unsafe { util::set_window_text(status, message) };
    }
}

unsafe extern "system" fn consent_wndproc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match message {
        WM_CREATE => LRESULT(0),
        WM_COMMAND => {
            let id = unsafe { util::child_id(wparam) };
            let code = unsafe { util::notify_code(wparam) };
            if (id == ID_MODE || id == ID_BOT) && code == CBN_SELCHANGE as u16 {
                if id == ID_MODE {
                    mode_changed();
                } else {
                    bot_changed();
                }
            } else if (id == ID_EFFECT || id == ID_SCOPE) && code == CBN_SELCHANGE as u16 {
                if id == ID_EFFECT {
                    set_effect_defaults();
                }
            } else if code == 0 {
                match id {
                    ID_ADD => add_rule(),
                    ID_REMOVE => remove_rule(),
                    ID_APPROVE => approve(),
                    ID_REJECT => reject(),
                    _ => {}
                }
            }
            LRESULT(0)
        }
        WM_NOTIFY => {
            let header = unsafe { &*(lparam.0 as *const windows::Win32::UI::Controls::NMHDR) };
            // Selection changes in the rule list need no extra work.
            let _ = header;
            LRESULT(0)
        }
        WM_CLOSE => {
            reject();
            LRESULT(0)
        }
        WM_DESTROY => {
            CONSENT.with(|cell| {
                let _ = cell.borrow_mut().take();
            });
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, message, wparam, lparam) },
    }
}

#[allow(dead_code)]
fn _unused(_: HFONT) {
    let _ = LVN_ITEMCHANGED;
    let _ = WindowStyleMarker;
}

struct WindowStyleMarker;
