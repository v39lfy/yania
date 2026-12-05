//! Native Bot & MCP window: MCP status/control, Bot CRUD, ACL rules, secret keys and OAuth
//! tokens. Layout deliberately mirrors the AppKit implementation (left Bot list, right 3-tab view).

use std::cell::RefCell;

use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::Graphics::Gdi::HFONT;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Controls::{
    LVIS_FOCUSED, LVIS_SELECTED, LVN_ITEMCHANGED, NMHDR, NMLISTVIEW, TCM_GETCURSEL, TCN_SELCHANGE,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CBN_SELCHANGE, CreateWindowExW, DefWindowProcW, DestroyWindow, HICON, IDC_ARROW, LoadCursorW,
    RegisterClassW, SW_HIDE, SW_SHOW, SetForegroundWindow, ShowWindow, WINDOW_EX_STYLE, WM_CLOSE,
    WM_COMMAND, WM_CREATE, WM_DESTROY, WM_NOTIFY, WM_SIZE, WNDCLASSW, WS_CAPTION,
    WS_EX_DLGMODALFRAME, WS_POPUP, WS_SYSMENU, WS_VISIBLE,
};

use crate::auth::policy::{AclRule, Effect, ScopeType};
use crate::ui::{
    BotDetail, BotInfo, McpRuntimeStatus, OauthTokenInfo, SecretKeyInfo, UiCommand, UiEvent,
};

use super::util;
use super::{scope_for_text, send_command, with_state};

const CLASS_NAME: windows::core::PCWSTR = windows::core::w!("YaniaBotWindow");

const ID_COPY_ADDRESS: u16 = 1;
const ID_TOGGLE_MCP: u16 = 2;
const ID_CLOSE: u16 = 3;
const ID_BOTS: u16 = 10;
const ID_NEW_BOT: u16 = 11;
const ID_TOGGLE_BOT: u16 = 12;
const ID_DELETE_BOT: u16 = 13;
const ID_TABS: u16 = 20;
const ID_RULES: u16 = 30;
const ID_EFFECT: u16 = 31;
const ID_SCOPE: u16 = 32;
const ID_READ: u16 = 33;
const ID_WRITE: u16 = 34;
const ID_DELETE: u16 = 35;
const ID_ADD_RULE: u16 = 36;
const ID_REMOVE_RULE: u16 = 37;
const ID_SAVE_RULES: u16 = 38;
const ID_KEYS: u16 = 40;
const ID_KEY_NAME: u16 = 41;
const ID_CREATE_KEY: u16 = 42;
const ID_REVOKE_KEY: u16 = 43;
const ID_TOKENS: u16 = 50;
const ID_REVOKE_TOKEN: u16 = 51;
const ID_MCP_STATUS: u16 = 60;
const ID_ADDRESS: u16 = 61;
const ID_COUNTS: u16 = 62;
const ID_ACL_STATUS: u16 = 63;

struct AclControls {
    list: HWND,
    effect: HWND,
    scope: HWND,
    read: HWND,
    write: HWND,
    delete: HWND,
    add: HWND,
    remove: HWND,
    save: HWND,
    status: HWND,
}

struct KeyControls {
    list: HWND,
    name: HWND,
    create: HWND,
    revoke: HWND,
}

struct TokenControls {
    list: HWND,
    revoke: HWND,
}

struct BotState {
    hwnd: HWND,
    font: HFONT,
    dpi: u32,
    mcp_status: HWND,
    address: HWND,
    counts: HWND,
    copy: HWND,
    toggle_mcp: HWND,
    close: HWND,
    bots: Vec<BotInfo>,
    bot_list: HWND,
    new_bot: HWND,
    toggle_bot: HWND,
    delete_bot: HWND,
    tabs: HWND,
    acl: AclControls,
    keys: KeyControls,
    tokens: TokenControls,
    detail: Option<BotDetail>,
    selected_bot: Option<i64>,
    pending_rules: Vec<AclRule>,
    key_ids: Vec<i64>,
    token_ids: Vec<i64>,
}

thread_local! {
    static BOT: RefCell<Option<BotState>> = const { RefCell::new(None) };
    /// True while list contents/selection are changed programmatically: list-view notifications
    /// fire synchronously inside `SendMessageW`, so they must not touch the borrowed state.
    static SUPPRESS_BOT_SELECTION: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

pub fn show() {
    if let Some(hwnd) = BOT.with(|cell| cell.borrow().as_ref().map(|s| s.hwnd)) {
        unsafe {
            let _ = ShowWindow(hwnd, SW_SHOW);
            let _ = SetForegroundWindow(hwnd);
        }
        send_command(UiCommand::LoadBots);
        return;
    }
    unsafe { create() };
    send_command(UiCommand::LoadBots);
}

unsafe fn create() {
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
        lpfnWndProc: Some(bot_wndproc),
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
    let width = util::scale(dpi, 1040);
    let height = util::scale(dpi, 720);
    let title = util::wide("Bot & MCP — Yania");
    let hwnd = unsafe {
        CreateWindowExW(
            WS_EX_DLGMODALFRAME,
            CLASS_NAME,
            util::pwstr(&title),
            WS_POPUP | WS_CAPTION | WS_SYSMENU | WS_VISIBLE,
            60,
            60,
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
    let mcp_status = unsafe { util::static_text(hwnd, "", ID_MCP_STATUS, font) };
    let address = unsafe { util::static_text(hwnd, "", ID_ADDRESS, font) };
    let counts = unsafe { util::static_text(hwnd, "", ID_COUNTS, font) };
    let copy = unsafe { util::button(hwnd, "复制地址", ID_COPY_ADDRESS, font) };
    let toggle_mcp = unsafe { util::button(hwnd, "启动 MCP", ID_TOGGLE_MCP, font) };
    let close = unsafe { util::button(hwnd, "关闭", ID_CLOSE, font) };
    let bot_list = unsafe { util::list_view(hwnd, ID_BOTS, font) };
    unsafe { util::set_list_columns(bot_list, &[("Bot", 180), ("状态", 60)]) };
    let new_bot = unsafe { util::button(hwnd, "新建 Bot", ID_NEW_BOT, font) };
    let toggle_bot = unsafe { util::button(hwnd, "启用/禁用", ID_TOGGLE_BOT, font) };
    let delete_bot = unsafe { util::button(hwnd, "删除", ID_DELETE_BOT, font) };
    let tabs = unsafe { util::tab_control(hwnd, ID_TABS, font) };
    unsafe {
        util::add_tab(tabs, 0, "ACL 规则");
        util::add_tab(tabs, 1, "密钥");
        util::add_tab(tabs, 2, "OAuth 令牌");
    }

    let rules = unsafe { util::list_view(tabs, ID_RULES, font) };
    unsafe {
        util::set_list_columns(
            rules,
            &[
                ("效果", 80),
                ("范围", 280),
                ("读", 46),
                ("写", 46),
                ("删", 46),
            ],
        );
    }
    let effect = unsafe { util::combo(tabs, ID_EFFECT, font, false) };
    unsafe {
        util::combo_add(effect, "Allow");
        util::combo_add(effect, "Deny");
        util::combo_select(effect, 0);
    }
    let scope = unsafe { util::combo(tabs, ID_SCOPE, font, true) };
    unsafe {
        util::combo_add(scope, "全部");
        for option in super::catalog_scope_options() {
            util::combo_add(scope, &option);
        }
        util::combo_select(scope, 0);
    }
    let read = unsafe { util::checkbox(tabs, "读取", ID_READ, font) };
    let write = unsafe { util::checkbox(tabs, "写入", ID_WRITE, font) };
    let delete = unsafe { util::checkbox(tabs, "删除", ID_DELETE, font) };
    unsafe { util::set_checked(read, true) };
    let add = unsafe { util::button(tabs, "添加规则", ID_ADD_RULE, font) };
    let remove = unsafe { util::button(tabs, "移除所选", ID_REMOVE_RULE, font) };
    let save = unsafe { util::button(tabs, "保存规则", ID_SAVE_RULES, font) };
    let acl_status =
        unsafe { util::static_text(tabs, "选择左侧 Bot 以编辑 ACL", ID_ACL_STATUS, font) };

    let keys = unsafe { util::list_view(tabs, ID_KEYS, font) };
    unsafe {
        util::set_list_columns(keys, &[("名称", 180), ("前缀", 160), ("状态", 100)]);
    }
    let key_name = unsafe { util::edit(tabs, "", ID_KEY_NAME, font, false) };
    let create_key = unsafe { util::button(tabs, "生成密钥", ID_CREATE_KEY, font) };
    let revoke_key = unsafe { util::button(tabs, "吊销所选", ID_REVOKE_KEY, font) };

    let tokens = unsafe { util::list_view(tabs, ID_TOKENS, font) };
    unsafe {
        util::set_list_columns(
            tokens,
            &[("客户端", 220), ("访问令牌到期", 180), ("状态", 100)],
        );
    }
    let revoke_token = unsafe { util::button(tabs, "吊销所选令牌", ID_REVOKE_TOKEN, font) };

    let state = BotState {
        hwnd,
        font,
        dpi,
        mcp_status,
        address,
        counts,
        copy,
        toggle_mcp,
        close,
        bots: Vec::new(),
        bot_list,
        new_bot,
        toggle_bot,
        delete_bot,
        tabs,
        acl: AclControls {
            list: rules,
            effect,
            scope,
            read,
            write,
            delete,
            add,
            remove,
            save,
            status: acl_status,
        },
        keys: KeyControls {
            list: keys,
            name: key_name,
            create: create_key,
            revoke: revoke_key,
        },
        tokens: TokenControls {
            list: tokens,
            revoke: revoke_token,
        },
        detail: None,
        selected_bot: None,
        pending_rules: Vec::new(),
        key_ids: Vec::new(),
        token_ids: Vec::new(),
    };
    BOT.with(|cell| {
        *cell.borrow_mut() = Some(state);
    });
    update_mcp();
    layout();
    show_tab(0);
    unsafe {
        let _ = ShowWindow(hwnd, SW_SHOW);
        let _ = SetForegroundWindow(hwnd);
    }
}

fn with_bot<R>(f: impl FnOnce(&BotState) -> R) -> Option<R> {
    BOT.with(|cell| cell.borrow().as_ref().map(f))
}

fn with_bot_mut<R>(f: impl FnOnce(&mut BotState) -> R) -> Option<R> {
    BOT.with(|cell| cell.borrow_mut().as_mut().map(f))
}

fn update_mcp() {
    let running = super::current_mcp_running();
    let address = super::mcp_address();
    let (files, chunks) = super::mcp_counts();
    with_bot_mut(|state| unsafe {
        util::set_window_text(
            state.mcp_status,
            if running {
                "MCP 运行中（仅回环地址）"
            } else {
                "MCP 已停止"
            },
        );
        util::set_window_text(state.address, &address);
        util::set_window_text(
            state.counts,
            &format!("已索引 {files} 文件 / {chunks} 分块"),
        );
        util::set_window_text(
            state.toggle_mcp,
            if running { "停止 MCP" } else { "启动 MCP" },
        );
    });
}

fn layout() {
    with_bot_mut(|state| {
        let dpi = state.dpi;
        let s = |v: i32| util::scale(dpi, v);
        let rect = unsafe { util::client_rect(state.hwnd) };
        let width = (rect.right - rect.left).max(s(900));
        let height = (rect.bottom - rect.top).max(s(600));
        unsafe {
            util::move_child(state.mcp_status, s(16), s(12), s(430), s(24));
            util::move_child(state.address, s(16), s(40), s(560), s(24));
            util::move_child(state.copy, s(584), s(36), s(100), s(30));
            util::move_child(state.toggle_mcp, s(692), s(36), s(110), s(30));
            util::move_child(state.counts, s(814), s(40), width - s(830), s(24));
            util::move_child(state.bot_list, s(16), s(84), s(250), height - s(148));
            util::move_child(state.new_bot, s(16), height - s(52), s(78), s(32));
            util::move_child(state.toggle_bot, s(98), height - s(52), s(80), s(32));
            util::move_child(state.delete_bot, s(182), height - s(52), s(70), s(32));
            util::move_child(state.close, width - s(96), height - s(52), s(80), s(32));
            util::move_child(state.tabs, s(280), s(80), width - s(296), height - s(100));
        }
        let page = unsafe { util::tab_rect(state.tabs) };
        let page_width = (page.right - page.left).max(s(400));
        let page_height = (page.bottom - page.top).max(s(300));
        let x = page.left + s(12);
        let y = page.top + s(12);
        unsafe {
            util::move_child(
                state.acl.list,
                x,
                y,
                page_width - s(24),
                page_height - s(190),
            );
            util::move_child(
                state.acl.effect,
                x,
                y + page_height - s(176),
                s(100),
                s(200),
            );
            util::move_child(
                state.acl.scope,
                x + s(110),
                y + page_height - s(176),
                s(330),
                s(200),
            );
            util::move_child(
                state.acl.read,
                x + s(454),
                y + page_height - s(174),
                s(70),
                s(24),
            );
            util::move_child(
                state.acl.write,
                x + s(524),
                y + page_height - s(174),
                s(70),
                s(24),
            );
            util::move_child(
                state.acl.delete,
                x + s(594),
                y + page_height - s(174),
                s(70),
                s(24),
            );
            util::move_child(state.acl.add, x, y + page_height - s(136), s(100), s(30));
            util::move_child(
                state.acl.remove,
                x + s(110),
                y + page_height - s(136),
                s(100),
                s(30),
            );
            util::move_child(
                state.acl.save,
                x + s(220),
                y + page_height - s(136),
                s(100),
                s(30),
            );
            util::move_child(
                state.acl.status,
                x,
                y + page_height - s(96),
                page_width - s(24),
                s(24),
            );

            util::move_child(
                state.keys.list,
                x,
                y,
                page_width - s(24),
                page_height - s(100),
            );
            util::move_child(state.keys.name, x, y + page_height - s(84), s(240), s(28));
            util::move_child(
                state.keys.create,
                x + s(252),
                y + page_height - s(84),
                s(100),
                s(30),
            );
            util::move_child(
                state.keys.revoke,
                x + s(362),
                y + page_height - s(84),
                s(110),
                s(30),
            );

            util::move_child(
                state.tokens.list,
                x,
                y,
                page_width - s(24),
                page_height - s(80),
            );
            util::move_child(
                state.tokens.revoke,
                x,
                y + page_height - s(64),
                s(140),
                s(30),
            );
        }
    });
}

fn show_tab(index: i32) {
    with_bot(|state| unsafe {
        let visible = |hwnd: HWND| {
            let _ = ShowWindow(hwnd, if index == 0 { SW_SHOW } else { SW_HIDE });
        };
        visible(state.acl.list);
        visible(state.acl.effect);
        visible(state.acl.scope);
        visible(state.acl.read);
        visible(state.acl.write);
        visible(state.acl.delete);
        visible(state.acl.add);
        visible(state.acl.remove);
        visible(state.acl.save);
        visible(state.acl.status);
        let key_visible = |hwnd: HWND| {
            let _ = ShowWindow(hwnd, if index == 1 { SW_SHOW } else { SW_HIDE });
        };
        key_visible(state.keys.list);
        key_visible(state.keys.name);
        key_visible(state.keys.create);
        key_visible(state.keys.revoke);
        let token_visible = |hwnd: HWND| {
            let _ = ShowWindow(hwnd, if index == 2 { SW_SHOW } else { SW_HIDE });
        };
        token_visible(state.tokens.list);
        token_visible(state.tokens.revoke);
    });
}

fn refresh_bot_list() {
    SUPPRESS_BOT_SELECTION.with(|flag| flag.set(true));
    with_bot_mut(|state| {
        unsafe {
            util::clear_list(state.bot_list);
        }
        for bot in &state.bots {
            let row = [
                bot.name.clone(),
                if bot.disabled {
                    "已禁用"
                } else {
                    "已启用"
                }
                .to_string(),
            ];
            unsafe { util::add_list_row(state.bot_list, &row) };
        }
        if let Some(selected) = state.selected_bot {
            if let Some(index) = state.bots.iter().position(|b| b.id == selected) {
                SUPPRESS_BOT_SELECTION.with(|flag| flag.set(true));
                unsafe { util::select_list_row(state.bot_list, index) };
            }
        }
    });
    SUPPRESS_BOT_SELECTION.with(|flag| flag.set(false));
}

fn refresh_detail() {
    let pending = with_bot(|state| state.pending_rules.clone()).unwrap_or_default();
    SUPPRESS_BOT_SELECTION.with(|flag| flag.set(true));
    with_bot_mut(|state| {
        let detail = state.detail.clone();
        unsafe {
            util::clear_list(state.acl.list);
            util::clear_list(state.keys.list);
            util::clear_list(state.tokens.list);
        }
        state.key_ids.clear();
        state.token_ids.clear();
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
            unsafe { util::add_list_row(state.acl.list, &row) };
        }
        let Some(detail) = detail else {
            unsafe { util::set_window_text(state.acl.status, "选择左侧 Bot 以编辑 ACL") };
            SUPPRESS_BOT_SELECTION.with(|flag| flag.set(false));
            return;
        };
        unsafe {
            util::set_window_text(
                state.acl.status,
                &format!("{} · 共 {} 条规则", detail.bot.name, pending.len()),
            );
        }
        for key in &detail.secret_keys {
            let row = [
                key.name.clone(),
                key.key_prefix.clone(),
                if key.revoked { "已吊销" } else { "有效" }.to_string(),
            ];
            unsafe { util::add_list_row(state.keys.list, &row) };
            state.key_ids.push(key.id);
        }
        for token in &detail.tokens {
            let row = [
                token.client_id.clone(),
                format_ts(token.access_expires_at),
                if token.revoked { "已吊销" } else { "有效" }.to_string(),
            ];
            unsafe { util::add_list_row(state.tokens.list, &row) };
            state.token_ids.push(token.id);
        }
    });
    SUPPRESS_BOT_SELECTION.with(|flag| flag.set(false));
    if let Some(disabled) = with_bot(|s| s.detail.as_ref().map(|d| d.bot.disabled)).flatten() {
        with_bot(|state| unsafe {
            util::set_window_text(
                state.toggle_bot,
                if disabled { "启用 Bot" } else { "禁用 Bot" },
            );
        });
    }
}

pub fn handle_event(event: &UiEvent) {
    if with_bot(|_| ()).is_none() {
        return;
    }
    match event {
        UiEvent::BotsLoaded(bots) => {
            let selected = with_bot(|s| s.selected_bot).flatten();
            let still_there = selected.is_some_and(|id| bots.iter().any(|b| b.id == id));
            with_bot_mut(|state| {
                state.bots = bots.clone();
                if !still_there {
                    state.selected_bot = bots.first().map(|b| b.id);
                }
            });
            refresh_bot_list();
            let first = with_bot(|s| s.selected_bot).flatten();
            if let Some(id) = first {
                if selected != Some(id) || with_bot(|s| s.detail.is_none()).unwrap_or(true) {
                    send_command(UiCommand::LoadBotDetail(id));
                }
            } else {
                with_bot_mut(|state| {
                    state.detail = None;
                    state.pending_rules.clear();
                });
                refresh_detail();
            }
        }
        UiEvent::BotDetailLoaded(detail) => {
            with_bot_mut(|state| {
                state.detail = Some(detail.clone());
                state.selected_bot = Some(detail.bot.id);
                state.pending_rules = detail.rules.clone();
            });
            refresh_bot_list();
            refresh_detail();
        }
        UiEvent::SecretKeyCreated { bot_id, plaintext } => {
            let hwnd = with_bot(|s| s.hwnd).unwrap_or_default();
            unsafe {
                util::copy_text(hwnd, plaintext);
                util::info_box(
                    hwnd,
                    "新的密钥（仅显示一次）",
                    &format!("{plaintext}\n\n密钥已复制到剪贴板。关闭此窗口后将无法再次查看。"),
                );
            }
            send_command(UiCommand::LoadBotDetail(*bot_id));
        }
        UiEvent::McpStatusChanged(_status) => update_mcp(),
        _ => {}
    }
}

fn yes(value: bool) -> String {
    if value { "✓" } else { "—" }.to_string()
}

fn format_ts(ts: i64) -> String {
    if ts <= 0 {
        return "—".to_string();
    }
    let days = ts / 86_400;
    let seconds = ts % 86_400;
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let mut year = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = mp + if mp < 10 { 3 } else { -9 };
    if month <= 2 {
        year += 1;
    }
    format!(
        "{year:04}-{month:02}-{day:02} {:02}:{:02} UTC",
        seconds / 3_600,
        (seconds % 3_600) / 60
    )
}

fn selected_bot_id() -> Option<i64> {
    with_bot(|state| {
        unsafe { util::selected_list_row(state.bot_list) }
            .and_then(|index| state.bots.get(index).map(|b| b.id))
            .or(state.selected_bot)
    })
    .flatten()
}

fn effect_defaults() {
    with_bot(|state| {
        let deny = unsafe { util::combo_index(state.acl.effect) } == 1;
        unsafe {
            util::set_checked(state.acl.read, true);
            util::set_checked(state.acl.write, deny);
            util::set_checked(state.acl.delete, deny);
        }
    });
}

fn add_rule() {
    with_bot_mut(|state| {
        let effect = if unsafe { util::combo_index(state.acl.effect) } == 1 {
            Effect::Deny
        } else {
            Effect::Allow
        };
        let scope_text = unsafe { util::combo_text(state.acl.scope) };
        let read = unsafe { util::is_checked(state.acl.read) };
        let write = unsafe { util::is_checked(state.acl.write) };
        let delete = unsafe { util::is_checked(state.acl.delete) };
        if !read && !write && !delete {
            unsafe { util::set_window_text(state.acl.status, "请至少选择一个权限") };
            return;
        }
        state.pending_rules.push(AclRule::with_effect(
            effect,
            scope_for_text(&scope_text),
            read,
            write,
            delete,
        ));
    });
    refresh_detail();
}

fn remove_rule() {
    with_bot_mut(|state| {
        if let Some(index) = unsafe { util::selected_list_row(state.acl.list) } {
            if index < state.pending_rules.len() {
                state.pending_rules.remove(index);
            }
        }
    });
    refresh_detail();
}

fn save_rules() {
    let bot_id = with_bot(|s| s.selected_bot).flatten();
    let Some(bot_id) = bot_id else {
        with_bot(|state| unsafe {
            util::set_window_text(state.acl.status, "请先选择一个 Bot")
        });
        return;
    };
    let rules = with_bot(|s| s.pending_rules.clone()).unwrap_or_default();
    send_command(UiCommand::SaveBotAcl { bot_id, rules });
    with_bot(|state| unsafe { util::set_window_text(state.acl.status, "正在保存 ACL…") });
}

fn new_bot() {
    let hwnd = with_bot(|s| s.hwnd).unwrap_or_default();
    let Some(name) = (unsafe { super::prompt_text(hwnd, "新建 Bot", "Bot 名称", "Bot") })
    else {
        return;
    };
    send_command(UiCommand::CreateBot {
        name,
        description: String::new(),
    });
}

fn toggle_bot() {
    let Some(bot_id) = selected_bot_id() else {
        return;
    };
    let disabled = with_bot(|state| {
        state
            .detail
            .as_ref()
            .filter(|d| d.bot.id == bot_id)
            .map(|d| d.bot.disabled)
            .or_else(|| {
                state
                    .bots
                    .iter()
                    .find(|b| b.id == bot_id)
                    .map(|b| b.disabled)
            })
    })
    .flatten()
    .unwrap_or(false);
    send_command(UiCommand::UpdateBot {
        bot_id,
        name: None,
        description: None,
        disabled: Some(!disabled),
    });
}

fn delete_bot() {
    let Some(bot_id) = selected_bot_id() else {
        return;
    };
    let hwnd = with_bot(|s| s.hwnd).unwrap_or_default();
    let name = with_bot(|state| {
        state
            .bots
            .iter()
            .find(|b| b.id == bot_id)
            .map(|b| b.name.clone())
            .unwrap_or_default()
    })
    .unwrap_or_default();
    if unsafe {
        util::confirm(
            hwnd,
            "删除 Bot",
            &format!("确定删除 Bot「{name}」及其全部 ACL、密钥和令牌？"),
        )
    } {
        send_command(UiCommand::DeleteBot(bot_id));
        with_bot_mut(|state| {
            state.detail = None;
            state.pending_rules.clear();
        });
        refresh_detail();
    }
}

fn create_key() {
    let Some(bot_id) = with_bot(|s| s.selected_bot).flatten() else {
        return;
    };
    let hwnd = with_bot(|s| s.hwnd).unwrap_or_default();
    let name = with_bot(|state| unsafe { util::window_text(state.keys.name) }).unwrap_or_default();
    let name = if name.trim().is_empty() {
        "default".to_string()
    } else {
        name.trim().to_string()
    };
    let _ = hwnd;
    send_command(UiCommand::CreateBotKey { bot_id, name });
}

fn revoke_key() {
    let Some(bot_id) = with_bot(|s| s.selected_bot).flatten() else {
        return;
    };
    let selection = with_bot(|state| {
        unsafe { util::selected_list_row(state.keys.list) }
            .and_then(|index| state.key_ids.get(index).copied())
    })
    .flatten();
    if let Some(key_id) = selection {
        send_command(UiCommand::RevokeBotKey { bot_id, key_id });
    }
}

fn revoke_token() {
    let Some(bot_id) = with_bot(|s| s.selected_bot).flatten() else {
        return;
    };
    let selection = with_bot(|state| {
        unsafe { util::selected_list_row(state.tokens.list) }
            .and_then(|index| state.token_ids.get(index).copied())
    })
    .flatten();
    if let Some(token_id) = selection {
        send_command(UiCommand::RevokeBotToken { bot_id, token_id });
    }
}

unsafe extern "system" fn bot_wndproc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match message {
        WM_CREATE => LRESULT(0),
        WM_SIZE => {
            layout();
            LRESULT(0)
        }
        WM_COMMAND => {
            let id = unsafe { util::child_id(wparam) };
            let code = unsafe { util::notify_code(wparam) };
            if (id == ID_EFFECT || id == ID_SCOPE) && code == CBN_SELCHANGE as u16 {
                if id == ID_EFFECT {
                    effect_defaults();
                }
            } else if code == 0 {
                match id {
                    ID_CLOSE => {
                        let _ = unsafe { DestroyWindow(hwnd) };
                    }
                    ID_COPY_ADDRESS => {
                        let address = super::mcp_address();
                        unsafe { util::copy_text(hwnd, &address) };
                    }
                    ID_TOGGLE_MCP => {
                        let running = super::current_mcp_running();
                        send_command(UiCommand::ToggleMcpServer(!running));
                    }
                    ID_NEW_BOT => new_bot(),
                    ID_TOGGLE_BOT => toggle_bot(),
                    ID_DELETE_BOT => delete_bot(),
                    ID_ADD_RULE => add_rule(),
                    ID_REMOVE_RULE => remove_rule(),
                    ID_SAVE_RULES => save_rules(),
                    ID_CREATE_KEY => create_key(),
                    ID_REVOKE_KEY => revoke_key(),
                    ID_REVOKE_TOKEN => revoke_token(),
                    _ => {}
                }
            }
            LRESULT(0)
        }
        WM_NOTIFY => {
            if SUPPRESS_BOT_SELECTION.with(|flag| flag.get()) {
                return LRESULT(0);
            }
            let header = unsafe { &*(lparam.0 as *const NMHDR) };
            if header.code == LVN_ITEMCHANGED {
                let event = unsafe { &*(lparam.0 as *const NMLISTVIEW) };
                let bot_list = with_bot(|s| s.bot_list).unwrap_or_default();
                if event.hdr.hwndFrom == bot_list
                    && event.iItem >= 0
                    && (event.uNewState & LVIS_SELECTED.0) != 0
                {
                    let id = with_bot(|state| state.bots.get(event.iItem as usize).map(|b| b.id))
                        .flatten();
                    if let Some(id) = id {
                        with_bot_mut(|state| state.selected_bot = Some(id));
                        send_command(UiCommand::LoadBotDetail(id));
                    }
                }
                let _ = LVIS_FOCUSED;
            } else if header.code == TCN_SELCHANGE {
                let tabs = with_bot(|s| s.tabs).unwrap_or_default();
                if header.hwndFrom == tabs {
                    let index = unsafe {
                        windows::Win32::UI::WindowsAndMessaging::SendMessageW(
                            tabs,
                            TCM_GETCURSEL,
                            None,
                            None,
                        )
                    }
                    .0 as i32;
                    show_tab(index);
                }
            }
            LRESULT(0)
        }
        WM_CLOSE => {
            let _ = unsafe { DestroyWindow(hwnd) };
            LRESULT(0)
        }
        WM_DESTROY => {
            BOT.with(|cell| {
                let _ = cell.borrow_mut().take();
            });
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, message, wparam, lparam) },
    }
}

#[allow(dead_code)]
fn _unused(_: McpRuntimeStatus, _: OauthTokenInfo, _: SecretKeyInfo, _: BotDetail) {
    let _ = Vec::<u8>::new();
    let _ = ScopeType::All;
    let _ = HWND::default();
    let _ = util::selected_list_row;
    let _ = TCN_SELCHANGE;
    let _ = LVN_ITEMCHANGED;
    let _ = windows::Win32::UI::Controls::LVIS_SELECTED;
    let _ = WS_VISIBLE;
    let _ = WS_POPUP;
    let _ = WS_CAPTION;
    let _ = WS_SYSMENU;
    let _ = WM_CLOSE;
    let _ = DestroyWindow;
    let _ = WINDOW_EX_STYLE(0);
    let _ = LVIS_FOCUSED;
}
