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
    format_unix_ms, format_unix_secs, now_unix_secs, oauth_client_label,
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
const ID_REFRESH_TOKENS: u16 = 52;
const ID_MCP_STATUS: u16 = 60;
const ID_ADDRESS: u16 = 61;
const ID_COUNTS: u16 = 62;
const ID_ACL_STATUS: u16 = 63;
const ID_TOKEN_STATUS: u16 = 64;
const ID_KEY_STATUS: u16 = 65;
const ID_TOKEN_TITLE: u16 = 70;
const ID_TOKEN_HINT: u16 = 71;
const ID_KEY_TITLE: u16 = 72;
const ID_KEY_HINT: u16 = 73;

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
    status: HWND,
    title: HWND,
    hint: HWND,
}

struct TokenControls {
    list: HWND,
    revoke: HWND,
    refresh: HWND,
    status: HWND,
    title: HWND,
    hint: HWND,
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
        util::add_tab(tabs, 0, "目录权限 (ACL)");
        util::add_tab(tabs, 1, "授权管理");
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

    // Authorization manager: OAuth tokens above, static keys below.
    let token_title =
        unsafe { util::static_text(tabs, "OAuth 2.1 授权令牌", ID_TOKEN_TITLE, font) };
    let token_hint = unsafe {
        util::static_text(
            tabs,
            "第三方 MCP 客户端接入上方地址后自动弹窗授权",
            ID_TOKEN_HINT,
            font,
        )
    };
    let tokens = unsafe { util::list_view(tabs, ID_TOKENS, font) };
    unsafe {
        util::set_list_columns(
            tokens,
            &[("客户端", 260), ("过期时间 (UTC)", 200), ("状态", 160)],
        );
    }
    let revoke_token = unsafe { util::button(tabs, "撤销选中令牌", ID_REVOKE_TOKEN, font) };
    let refresh_tokens = unsafe { util::button(tabs, "刷新", ID_REFRESH_TOKENS, font) };
    let token_status = unsafe { util::static_text(tabs, "", ID_TOKEN_STATUS, font) };

    let key_title = unsafe { util::static_text(tabs, "静态密钥 (SK)", ID_KEY_TITLE, font) };
    let key_hint = unsafe {
        util::static_text(
            tabs,
            "用于不支持 OAuth 的脚本或客户端，以 Bearer Token 方式访问",
            ID_KEY_HINT,
            font,
        )
    };
    let keys = unsafe { util::list_view(tabs, ID_KEYS, font) };
    unsafe {
        util::set_list_columns(keys, &[("名称", 200), ("前缀", 170), ("状态", 240)]);
    }
    let key_name = unsafe { util::edit(tabs, "", ID_KEY_NAME, font, false) };
    let create_key = unsafe { util::button(tabs, "生成密钥", ID_CREATE_KEY, font) };
    let revoke_key = unsafe { util::button(tabs, "撤销选中密钥", ID_REVOKE_KEY, font) };
    let key_status = unsafe { util::static_text(tabs, "", ID_KEY_STATUS, font) };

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
            status: key_status,
            title: key_title,
            hint: key_hint,
        },
        tokens: TokenControls {
            list: tokens,
            revoke: revoke_token,
            refresh: refresh_tokens,
            status: token_status,
            title: token_title,
            hint: token_hint,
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
    let Some((status, address_label, counts_label, toggle)) = with_bot(|state| {
        (
            state.mcp_status,
            state.address,
            state.counts,
            state.toggle_mcp,
        )
    }) else {
        return;
    };
    unsafe {
        util::set_window_text(
            status,
            if running {
                "MCP 运行中（仅回环地址）"
            } else {
                "MCP 已停止"
            },
        );
        util::set_window_text(address_label, &address);
        util::set_window_text(
            counts_label,
            &format!("已索引 {files} 文件 / {chunks} 分块"),
        );
        util::set_window_text(toggle, if running { "停止 MCP" } else { "启动 MCP" });
    }
}

fn layout() {
    let Some((
        dpi,
        hwnd,
        mcp_status,
        address,
        copy,
        toggle_mcp,
        counts,
        bot_list,
        new_bot,
        toggle_bot,
        delete_bot,
        close,
        tabs,
        acl_list,
        acl_effect,
        acl_scope,
        acl_read,
        acl_write,
        acl_delete,
        acl_add,
        acl_remove,
        acl_save,
        acl_status,
        token_title,
        token_hint,
        tokens_list,
        tokens_revoke,
        tokens_refresh,
        token_status,
        key_title,
        key_hint,
        keys_list,
        keys_name,
        keys_create,
        keys_revoke,
        key_status,
    )) = with_bot(|state| {
        (
            state.dpi,
            state.hwnd,
            state.mcp_status,
            state.address,
            state.copy,
            state.toggle_mcp,
            state.counts,
            state.bot_list,
            state.new_bot,
            state.toggle_bot,
            state.delete_bot,
            state.close,
            state.tabs,
            state.acl.list,
            state.acl.effect,
            state.acl.scope,
            state.acl.read,
            state.acl.write,
            state.acl.delete,
            state.acl.add,
            state.acl.remove,
            state.acl.save,
            state.acl.status,
            state.tokens.title,
            state.tokens.hint,
            state.tokens.list,
            state.tokens.revoke,
            state.tokens.refresh,
            state.tokens.status,
            state.keys.title,
            state.keys.hint,
            state.keys.list,
            state.keys.name,
            state.keys.create,
            state.keys.revoke,
            state.keys.status,
        )
    })
    else {
        return;
    };
    let s = |v: i32| util::scale(dpi, v);
    let rect = unsafe { util::client_rect(hwnd) };
    let width = (rect.right - rect.left).max(s(900));
    let height = (rect.bottom - rect.top).max(s(600));
    unsafe {
        util::move_child(mcp_status, s(16), s(12), s(430), s(24));
        util::move_child(address, s(16), s(40), s(560), s(24));
        util::move_child(copy, s(584), s(36), s(100), s(30));
        util::move_child(toggle_mcp, s(692), s(36), s(110), s(30));
        util::move_child(counts, s(814), s(40), width - s(830), s(24));
        util::move_child(bot_list, s(16), s(84), s(250), height - s(148));
        util::move_child(new_bot, s(16), height - s(52), s(78), s(32));
        util::move_child(toggle_bot, s(98), height - s(52), s(80), s(32));
        util::move_child(delete_bot, s(182), height - s(52), s(70), s(32));
        util::move_child(close, width - s(96), height - s(52), s(80), s(32));
        util::move_child(tabs, s(280), s(80), width - s(296), height - s(100));
    }
    let page = unsafe { util::tab_rect(tabs) };
    let page_width = (page.right - page.left).max(s(400));
    let page_height = (page.bottom - page.top).max(s(300));
    let x = page.left + s(12);
    let y = page.top + s(12);
    unsafe {
        // ACL page.
        util::move_child(acl_list, x, y, page_width - s(24), page_height - s(190));
        util::move_child(acl_effect, x, y + page_height - s(176), s(100), s(200));
        util::move_child(
            acl_scope,
            x + s(110),
            y + page_height - s(176),
            s(330),
            s(200),
        );
        util::move_child(acl_read, x + s(454), y + page_height - s(174), s(70), s(24));
        util::move_child(
            acl_write,
            x + s(524),
            y + page_height - s(174),
            s(70),
            s(24),
        );
        util::move_child(
            acl_delete,
            x + s(594),
            y + page_height - s(174),
            s(70),
            s(24),
        );
        util::move_child(acl_add, x, y + page_height - s(136), s(100), s(30));
        util::move_child(
            acl_remove,
            x + s(110),
            y + page_height - s(136),
            s(100),
            s(30),
        );
        util::move_child(
            acl_save,
            x + s(220),
            y + page_height - s(136),
            s(100),
            s(30),
        );
        util::move_child(
            acl_status,
            x,
            y + page_height - s(96),
            page_width - s(24),
            s(24),
        );

        // Authorization page: OAuth tokens on top, static keys below.
        util::move_child(token_title, x, y + s(4), page_width - s(24), s(22));
        util::move_child(token_hint, x, y + s(26), page_width - s(24), s(18));
        let token_list_y = y + s(50);
        let token_list_h = (page_height * 36 / 100).max(s(110));
        util::move_child(
            tokens_list,
            x,
            token_list_y,
            page_width - s(24),
            token_list_h,
        );
        let token_btn_y = token_list_y + token_list_h + s(6);
        util::move_child(tokens_revoke, x, token_btn_y, s(130), s(30));
        util::move_child(tokens_refresh, x + s(140), token_btn_y, s(72), s(30));
        util::move_child(
            token_status,
            x + s(224),
            token_btn_y + s(5),
            page_width - s(248),
            s(22),
        );

        let key_title_y = token_btn_y + s(40);
        util::move_child(key_title, x, key_title_y, page_width - s(24), s(22));
        let key_hint_y = key_title_y + s(20);
        util::move_child(key_hint, x, key_hint_y, page_width - s(24), s(18));
        let key_list_y = key_hint_y + s(24);
        let key_name_y = y + page_height - s(84);
        let key_status_y = y + page_height - s(24);
        let key_list_h = (key_name_y - s(10) - key_list_y).max(s(50));
        util::move_child(keys_list, x, key_list_y, page_width - s(24), key_list_h);
        util::move_child(keys_name, x, key_name_y, s(240), s(28));
        util::move_child(keys_create, x + s(252), key_name_y, s(100), s(30));
        util::move_child(keys_revoke, x + s(362), key_name_y, s(130), s(30));
        util::move_child(key_status, x, key_status_y, page_width - s(24), s(22));
    }
}

fn show_tab(index: i32) {
    let Some((acl, auth)) = with_bot(|state| {
        (
            vec![
                state.acl.list,
                state.acl.effect,
                state.acl.scope,
                state.acl.read,
                state.acl.write,
                state.acl.delete,
                state.acl.add,
                state.acl.remove,
                state.acl.save,
                state.acl.status,
            ],
            vec![
                state.tokens.title,
                state.tokens.hint,
                state.tokens.list,
                state.tokens.revoke,
                state.tokens.refresh,
                state.tokens.status,
                state.keys.title,
                state.keys.hint,
                state.keys.list,
                state.keys.name,
                state.keys.create,
                state.keys.revoke,
                state.keys.status,
            ],
        )
    }) else {
        return;
    };
    for hwnd in acl {
        let _ = unsafe { ShowWindow(hwnd, if index == 0 { SW_SHOW } else { SW_HIDE }) };
    }
    for hwnd in auth {
        let _ = unsafe { ShowWindow(hwnd, if index != 0 { SW_SHOW } else { SW_HIDE }) };
    }
}

fn refresh_bot_list() {
    let Some((list, bots, selected)) =
        with_bot(|state| (state.bot_list, state.bots.clone(), state.selected_bot))
    else {
        return;
    };
    SUPPRESS_BOT_SELECTION.with(|flag| flag.set(true));
    unsafe { util::clear_list(list) };
    for bot in &bots {
        let row = [
            bot.name.clone(),
            if bot.disabled {
                "已禁用"
            } else {
                "已启用"
            }
            .to_string(),
        ];
        unsafe { util::add_list_row(list, &row) };
    }
    if let Some(selected) = selected {
        if let Some(index) = bots.iter().position(|bot| bot.id == selected) {
            unsafe { util::select_list_row(list, index) };
        }
    }
    SUPPRESS_BOT_SELECTION.with(|flag| flag.set(false));
}

fn refresh_detail() {
    let Some((
        acl_list,
        keys_list,
        tokens_list,
        acl_status,
        token_status,
        key_status,
        toggle_text,
        pending,
        detail,
    )) = with_bot(|state| {
        (
            state.acl.list,
            state.keys.list,
            state.tokens.list,
            state.acl.status,
            state.tokens.status,
            state.keys.status,
            state.detail.as_ref().map(|d| {
                if d.bot.disabled {
                    "启用 Bot"
                } else {
                    "禁用 Bot"
                }
            }),
            state.pending_rules.clone(),
            state.detail.clone(),
        )
    })
    else {
        return;
    };
    let key_ids: Vec<i64> = detail
        .as_ref()
        .map(|d| d.secret_keys.iter().map(|k| k.id).collect())
        .unwrap_or_default();
    let token_ids: Vec<i64> = detail
        .as_ref()
        .map(|d| d.tokens.iter().map(|t| t.id).collect())
        .unwrap_or_default();
    SUPPRESS_BOT_SELECTION.with(|flag| flag.set(true));
    unsafe {
        util::clear_list(acl_list);
        util::clear_list(keys_list);
        util::clear_list(tokens_list);
    }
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
        unsafe { util::add_list_row(acl_list, &row) };
    }
    if let Some(detail) = &detail {
        unsafe {
            util::set_window_text(
                acl_status,
                &format!("{} · 共 {} 条规则", detail.bot.name, pending.len()),
            );
            util::set_window_text(token_status, &format!("{} 个令牌", detail.tokens.len()));
            util::set_window_text(key_status, &format!("{} 个密钥", detail.secret_keys.len()));
        }
        for key in &detail.secret_keys {
            let status = if key.revoked {
                "已撤销".to_string()
            } else {
                format!("有效 · {}", format_unix_ms(key.created_at))
            };
            let row = [key.name.clone(), key.key_prefix.clone(), status];
            unsafe { util::add_list_row(keys_list, &row) };
        }
        let now = now_unix_secs();
        for token in &detail.tokens {
            let status = if token.revoked {
                "已撤销".to_string()
            } else if token.access_expires_at <= now {
                "已过期".to_string()
            } else if token.refresh_expires_at.is_some() {
                "有效（含刷新令牌）".to_string()
            } else {
                "有效".to_string()
            };
            let row = [
                oauth_client_label(token.client_name.as_deref(), &token.client_id),
                format_unix_secs(token.access_expires_at),
                status,
            ];
            unsafe { util::add_list_row(tokens_list, &row) };
        }
    } else {
        unsafe {
            util::set_window_text(acl_status, "选择左侧 Bot 以编辑 ACL");
            util::set_window_text(token_status, "未选择 Bot");
            util::set_window_text(key_status, "未选择 Bot");
        }
    }
    SUPPRESS_BOT_SELECTION.with(|flag| flag.set(false));
    with_bot_mut(|state| {
        state.key_ids = key_ids;
        state.token_ids = token_ids;
    });
    if let Some(text) = toggle_text {
        if let Some(toggle) = with_bot(|state| state.toggle_bot) {
            unsafe { util::set_window_text(toggle, text) };
        }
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
                // Always reload the detail: OAuth tokens minted through `/oauth/token` would
                // otherwise never appear after the first selection.
                send_command(UiCommand::LoadBotDetail(id));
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

fn selected_bot_id() -> Option<i64> {
    let (list, bots, selected) =
        with_bot(|state| (state.bot_list, state.bots.clone(), state.selected_bot))?;
    let row = unsafe { util::selected_list_row(list) };
    row.and_then(|index| bots.get(index).map(|bot| bot.id))
        .or(selected)
}

fn set_acl_status(message: &str) {
    let Some(status) = with_bot(|state| state.acl.status) else {
        return;
    };
    unsafe { util::set_window_text(status, message) };
}

fn effect_defaults() {
    let Some((effect, read, write, delete)) = with_bot(|state| {
        (
            state.acl.effect,
            state.acl.read,
            state.acl.write,
            state.acl.delete,
        )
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

fn add_rule() {
    let Some((effect_combo, scope_combo, read_check, write_check, delete_check)) =
        with_bot(|state| {
            (
                state.acl.effect,
                state.acl.scope,
                state.acl.read,
                state.acl.write,
                state.acl.delete,
            )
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
    let read = unsafe { util::is_checked(read_check) };
    let write = unsafe { util::is_checked(write_check) };
    let delete = unsafe { util::is_checked(delete_check) };
    if !read && !write && !delete {
        set_acl_status("请至少选择一个权限");
        return;
    }
    with_bot_mut(|state| {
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
    let Some(list) = with_bot(|state| state.acl.list) else {
        return;
    };
    let Some(index) = (unsafe { util::selected_list_row(list) }) else {
        return;
    };
    with_bot_mut(|state| {
        if index < state.pending_rules.len() {
            state.pending_rules.remove(index);
        }
    });
    refresh_detail();
}

fn save_rules() {
    let Some(bot_id) = with_bot(|s| s.selected_bot).flatten() else {
        set_acl_status("请先选择一个 Bot");
        return;
    };
    let rules = with_bot(|s| s.pending_rules.clone()).unwrap_or_default();
    send_command(UiCommand::SaveBotAcl { bot_id, rules });
    set_acl_status("正在保存 ACL…");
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
    let Some(name_field) = with_bot(|state| state.keys.name) else {
        return;
    };
    let name = unsafe { util::window_text(name_field) };
    let name = if name.trim().is_empty() {
        "default".to_string()
    } else {
        name.trim().to_string()
    };
    send_command(UiCommand::CreateBotKey { bot_id, name });
}

fn revoke_key() {
    let Some(bot_id) = with_bot(|s| s.selected_bot).flatten() else {
        return;
    };
    let Some(list) = with_bot(|state| state.keys.list) else {
        return;
    };
    let row = unsafe { util::selected_list_row(list) };
    let selection =
        with_bot(|state| row.and_then(|index| state.key_ids.get(index).copied())).flatten();
    if let Some(key_id) = selection {
        send_command(UiCommand::RevokeBotKey { bot_id, key_id });
    }
}

fn revoke_token() {
    let Some(bot_id) = with_bot(|s| s.selected_bot).flatten() else {
        return;
    };
    let Some(list) = with_bot(|state| state.tokens.list) else {
        return;
    };
    let row = unsafe { util::selected_list_row(list) };
    let selection =
        with_bot(|state| row.and_then(|index| state.token_ids.get(index).copied())).flatten();
    if let Some(token_id) = selection {
        send_command(UiCommand::RevokeBotToken { bot_id, token_id });
    }
}

fn refresh_authorization() {
    let bot_id = with_bot(|state| state.selected_bot).flatten();
    send_command(UiCommand::LoadBots);
    if let Some(bot_id) = bot_id {
        send_command(UiCommand::LoadBotDetail(bot_id));
    }
    if let Some(status) = with_bot(|state| state.tokens.status) {
        unsafe { util::set_window_text(status, "正在刷新授权数据…") };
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
                    ID_REFRESH_TOKENS => refresh_authorization(),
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
