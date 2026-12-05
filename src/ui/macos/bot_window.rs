//! Native "Bot & MCP" window: server status, Bot CRUD, ACL rules, secret keys and OAuth tokens.
#![allow(non_snake_case)]

use std::cell::RefCell;

use objc2::rc::Retained;
use objc2::runtime::{AnyObject, NSObjectProtocol, ProtocolObject};
use objc2::{MainThreadMarker, MainThreadOnly, define_class, msg_send, sel};
use objc2_app_kit::{
    NSAlert, NSAlertFirstButtonReturn, NSApplication, NSBackingStoreType, NSButton, NSButtonType,
    NSColor, NSComboBox, NSControlStateValueOff, NSControlStateValueOn,
    NSControlTextEditingDelegate, NSFont, NSPasteboard, NSPasteboardTypeString, NSPopUpButton,
    NSTabView, NSTabViewItem, NSTableView, NSTableViewDataSource, NSTableViewDelegate, NSTextField,
    NSView, NSWindow, NSWindowStyleMask,
};
use objc2_foundation::{NSInteger, NSPoint, NSRect, NSSize, NSString};

use crate::auth::policy::{AclRule, Effect, ScopeType};
use crate::ui::{
    BotDetail, BotInfo, OauthTokenInfo, UiCommand, UiEvent, format_unix_ms, format_unix_secs,
    now_unix_secs, oauth_client_label,
};

use super::{
    catalog_scope_options, current_mcp_running, current_port, prompt_text, scope_for_text,
    send_command, show_status, sidebar,
};

thread_local! {
    static BOT_STATE: RefCell<Option<BotState>> = const { RefCell::new(None) };
}

struct BotState {
    window: Retained<NSWindow>,
    _target: Retained<BotTarget>,
    bot_table: Retained<NSTableView>,
    _bot_source: Retained<BotListSource>,
    _rule_source: Retained<RuleSource>,
    _key_source: Retained<KeySource>,
    _token_source: Retained<TokenSource>,
    bot_heading: Retained<NSTextField>,
    mcp_label: Retained<NSTextField>,
    address_label: Retained<NSTextField>,
    start_button: Retained<NSButton>,
    toggle_button: Retained<NSButton>,
    counts_label: Retained<NSTextField>,
    rules_table: Retained<NSTableView>,
    keys_table: Retained<NSTableView>,
    tokens_table: Retained<NSTableView>,
    effect_popup: Retained<NSPopUpButton>,
    scope_combo: Retained<NSComboBox>,
    read_check: Retained<NSButton>,
    write_check: Retained<NSButton>,
    delete_check: Retained<NSButton>,
    acl_status: Retained<NSTextField>,
    key_name: Retained<NSTextField>,
    key_status: Retained<NSTextField>,
    token_status: Retained<NSTextField>,
    bots: Vec<BotInfo>,
    detail: Option<BotDetail>,
    pending_rules: Vec<AclRule>,
    mcp_running: bool,
    mcp_port: u16,
    indexed_files: usize,
    indexed_chunks: usize,
    suppress_selection: bool,
}

fn with_bot<R>(f: impl FnOnce(&BotState) -> R) -> Option<R> {
    BOT_STATE.with(|cell| cell.borrow().as_ref().map(f))
}

fn with_bot_mut<R>(f: impl FnOnce(&mut BotState) -> R) -> Option<R> {
    BOT_STATE.with(|cell| cell.borrow_mut().as_mut().map(f))
}

// ---------------------------------------------------------------------------
// Public entry points
// ---------------------------------------------------------------------------

pub fn show() {
    let mtm = MainThreadMarker::new().expect("Bot window must be opened on the main thread");
    let existing = with_bot(|state| state.window.clone());
    if let Some(window) = existing {
        refresh_labels();
        window.makeKeyAndOrderFront(None);
        NSApplication::sharedApplication(mtm).activate();
        send_command(UiCommand::LoadBots);
        return;
    }
    let Some(state) = BotState::build(mtm) else {
        return;
    };
    state.window.makeKeyAndOrderFront(None);
    NSApplication::sharedApplication(mtm).activate();
    BOT_STATE.with(|cell| *cell.borrow_mut() = Some(state));
    send_command(UiCommand::LoadBots);
}

pub fn handle_event(event: &UiEvent) {
    match event {
        UiEvent::BotsLoaded(bots) => on_bots_loaded(bots.clone()),
        UiEvent::BotDetailLoaded(detail) => on_detail_loaded(detail.clone()),
        UiEvent::SecretKeyCreated { plaintext, .. } => show_one_time_key(plaintext),
        UiEvent::McpStatusChanged(status) => {
            with_bot_mut(|state| {
                state.mcp_running = status.running;
                state.mcp_port = status
                    .bind
                    .map(|bind| bind.port())
                    .unwrap_or(state.mcp_port);
                state.indexed_files = status.indexed_files;
                state.indexed_chunks = status.indexed_chunks;
            });
            refresh_labels();
        }
        _ => {}
    }
}

fn on_bots_loaded(bots: Vec<BotInfo>) {
    let selected = with_bot(|state| state.detail.as_ref().map(|detail| detail.bot.id)).flatten();
    let detail_id = selected;
    let still_there = selected.is_some_and(|id| bots.iter().any(|bot| bot.id == id));
    let next = if still_there {
        selected
    } else {
        bots.first().map(|bot| bot.id)
    };
    let clear_detail = detail_id.is_some_and(|id| !bots.iter().any(|bot| bot.id == id));
    with_bot_mut(|state| {
        state.bots = bots;
        if clear_detail {
            state.detail = None;
            state.pending_rules.clear();
        }
    });
    refresh_bot_list();
    if clear_detail {
        set_heading("未选择 Bot");
        reload_all_ui();
    }
    if let Some(first) = next {
        // Always reload the chosen detail. Previously this only fired when no detail was loaded,
        // so tokens minted through `/oauth/token` never refreshed after the first selection.
        send_command(UiCommand::LoadBotDetail(first));
    }
}

fn on_detail_loaded(detail: BotDetail) {
    let heading = format!(
        "{}  ·  {}",
        detail.bot.name,
        if detail.bot.disabled {
            "已禁用"
        } else {
            "已启用"
        }
    );
    with_bot_mut(|state| {
        state.pending_rules = detail.rules.clone();
        state.detail = Some(detail);
    });
    set_heading(&heading);
    refresh_bot_list();
    reload_all_ui();
}

fn set_heading(text: &str) {
    let Some(heading) = with_bot(|state| state.bot_heading.clone()) else {
        return;
    };
    heading.setStringValue(&NSString::from_str(text));
}

fn select_bot_row(table: &NSTableView, row: NSInteger) {
    if row >= 0 {
        table.selectRowIndexes_byExtendingSelection(
            &objc2_foundation::NSIndexSet::indexSetWithIndex(row as usize),
            false,
        );
        table.scrollRowToVisible(row);
    }
}

/// Rebuild both the Bot list and the selected row without holding `BOT_STATE` across AppKit.
fn refresh_bot_list() {
    let Some((table, bots, selected)) = with_bot(|state| {
        (
            state.bot_table.clone(),
            state.bots.clone(),
            state.detail.as_ref().map(|detail| detail.bot.id),
        )
    }) else {
        return;
    };
    table.reloadData();
    let row = selected
        .and_then(|id| bots.iter().position(|bot| bot.id == id))
        .map(|index| index as NSInteger)
        .unwrap_or(-1);
    with_bot_mut(|state| state.suppress_selection = true);
    select_bot_row(&table, row);
    with_bot_mut(|state| state.suppress_selection = false);
}

/// Reload all three table views and labels after replacing their backing data.
fn reload_all_ui() {
    let Some((rules, keys, tokens, key_status, token_status, detail)) = with_bot(|state| {
        (
            state.rules_table.clone(),
            state.keys_table.clone(),
            state.tokens_table.clone(),
            state.key_status.clone(),
            state.token_status.clone(),
            state.detail.clone(),
        )
    }) else {
        return;
    };
    rules.reloadData();
    keys.reloadData();
    tokens.reloadData();
    if let Some(detail) = detail {
        key_status.setStringValue(&NSString::from_str(&format!(
            "{} 个密钥 · {} 个 OAuth 令牌",
            detail.secret_keys.len(),
            detail.tokens.len()
        )));
        token_status.setStringValue(&NSString::from_str(&format!(
            "{} 个令牌",
            detail.tokens.len()
        )));
    } else {
        key_status.setStringValue(&NSString::from_str("未选择 Bot"));
        token_status.setStringValue(&NSString::from_str("未选择 Bot"));
    }
}

fn refresh_labels() {
    let Some((
        running,
        port,
        files,
        chunks,
        mcp_label,
        start_button,
        address_label,
        counts_label,
        toggle_button,
    )) = with_bot(|state| {
        (
            state.mcp_running,
            state.mcp_port,
            state.indexed_files,
            state.indexed_chunks,
            state.mcp_label.clone(),
            state.start_button.clone(),
            state.address_label.clone(),
            state.counts_label.clone(),
            state.toggle_button.clone(),
        )
    })
    else {
        return;
    };
    mcp_label.setStringValue(&NSString::from_str(if running {
        "MCP 运行中"
    } else {
        "MCP 已停止"
    }));
    let color = if running {
        NSColor::systemGreenColor()
    } else {
        NSColor::secondaryLabelColor()
    };
    mcp_label.setTextColor(Some(&color));
    start_button.setTitle(&NSString::from_str(if running {
        "停止 MCP"
    } else {
        "启动 MCP"
    }));
    address_label.setStringValue(&NSString::from_str(&endpoint(running, port)));
    counts_label.setStringValue(&NSString::from_str(&format!(
        "已索引 {files} 文件 / {chunks} 分块"
    )));
    if running {
        toggle_button.setEnabled(true);
    }
}

// ---------------------------------------------------------------------------
// State
// ---------------------------------------------------------------------------

impl BotState {
    fn build(mtm: MainThreadMarker) -> Option<Self> {
        let window = unsafe {
            NSWindow::initWithContentRect_styleMask_backing_defer(
                NSWindow::alloc(mtm),
                NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(1040.0, 700.0)),
                NSWindowStyleMask::Titled
                    | NSWindowStyleMask::Closable
                    | NSWindowStyleMask::Resizable,
                NSBackingStoreType::Buffered,
                false,
            )
        };
        unsafe { window.setReleasedWhenClosed(false) };
        window.setMinSize(NSSize::new(900.0, 600.0));
        window.setTitle(&NSString::from_str("Bot & MCP"));
        window.center();
        let content = NSView::new(mtm);
        content.setFrame(NSRect::new(
            NSPoint::new(0.0, 0.0),
            NSSize::new(1040.0, 672.0),
        ));
        window.setContentView(Some(&content));
        let target = BotTarget::new(mtm);

        let mcp_label = label(mtm, "MCP 已停止", 16.0, 634.0, 170.0, true);
        content.addSubview(&mcp_label);
        let address_label = NSTextField::labelWithString(
            &NSString::from_str(&endpoint(
                false,
                current_port().unwrap_or_else(crate::ui::default_mcp_port),
            )),
            mtm,
        );
        address_label.setFrame(NSRect::new(
            NSPoint::new(190.0, 634.0),
            NSSize::new(380.0, 20.0),
        ));
        address_label.setSelectable(true);
        address_label.setFont(Some(&NSFont::monospacedSystemFontOfSize_weight(12.0, 0.0)));
        content.addSubview(&address_label);
        let copy = button(mtm, "复制地址", 11, &target);
        copy.setFrame(NSRect::new(
            NSPoint::new(578.0, 628.0),
            NSSize::new(86.0, 28.0),
        ));
        content.addSubview(&copy);
        let start_button = button(mtm, "启动 MCP", 10, &target);
        start_button.setFrame(NSRect::new(
            NSPoint::new(672.0, 628.0),
            NSSize::new(96.0, 28.0),
        ));
        content.addSubview(&start_button);
        let counts_label = label(mtm, "已索引 0 文件 / 0 分块", 780.0, 634.0, 240.0, false);
        content.addSubview(&counts_label);

        let bot_heading = label(mtm, "未选择 Bot", 300.0, 600.0, 700.0, true);
        content.addSubview(&bot_heading);

        // Bot list.
        let bot_table = NSTableView::new(mtm);
        bot_table.addTableColumn(&sidebar::make_column(mtm, "bot", "Bot", 250.0));
        bot_table.setHeaderView(None);
        bot_table.setRowHeight(24.0);
        bot_table.setAllowsMultipleSelection(false);
        let bot_source = BotListSource::new(mtm);
        let bot_data: &ProtocolObject<dyn NSTableViewDataSource> =
            ProtocolObject::from_ref(&*bot_source);
        let bot_delegate: &ProtocolObject<dyn NSTableViewDelegate> =
            ProtocolObject::from_ref(&*bot_source);
        unsafe {
            bot_table.setDataSource(Some(bot_data));
            bot_table.setDelegate(Some(bot_delegate));
        }
        let bot_scroll = sidebar::make_scroll(mtm, &bot_table, 270.0, 520.0);
        bot_scroll.setFrame(NSRect::new(
            NSPoint::new(16.0, 80.0),
            NSSize::new(270.0, 500.0),
        ));
        content.addSubview(&bot_scroll);

        let new_bot = button(mtm, "新建 Bot", 1, &target);
        new_bot.setFrame(NSRect::new(
            NSPoint::new(16.0, 42.0),
            NSSize::new(84.0, 28.0),
        ));
        content.addSubview(&new_bot);
        let toggle_button = button(mtm, "启用/禁用", 2, &target);
        toggle_button.setFrame(NSRect::new(
            NSPoint::new(104.0, 42.0),
            NSSize::new(96.0, 28.0),
        ));
        content.addSubview(&toggle_button);
        let delete_bot = button(mtm, "删除", 3, &target);
        delete_bot.setFrame(NSRect::new(
            NSPoint::new(204.0, 42.0),
            NSSize::new(82.0, 28.0),
        ));
        content.addSubview(&delete_bot);

        // Tabs.
        let tab_view = NSTabView::new(mtm);
        tab_view.setFrame(NSRect::new(
            NSPoint::new(300.0, 16.0),
            NSSize::new(724.0, 578.0),
        ));
        content.addSubview(&tab_view);

        // ACL tab.
        let acl_view = NSView::new(mtm);
        acl_view.setFrame(NSRect::new(
            NSPoint::new(0.0, 0.0),
            NSSize::new(710.0, 540.0),
        ));
        let rules_table = NSTableView::new(mtm);
        rules_table.addTableColumn(&sidebar::make_column(mtm, "rule", "规则", 680.0));
        rules_table.setHeaderView(None);
        rules_table.setRowHeight(22.0);
        let rule_source = RuleSource::new(mtm);
        let rule_data: &ProtocolObject<dyn NSTableViewDataSource> =
            ProtocolObject::from_ref(&*rule_source);
        unsafe { rules_table.setDataSource(Some(rule_data)) };
        let rules_scroll = sidebar::make_scroll(mtm, &rules_table, 690.0, 340.0);
        rules_scroll.setFrame(NSRect::new(
            NSPoint::new(8.0, 148.0),
            NSSize::new(694.0, 370.0),
        ));
        acl_view.addSubview(&rules_scroll);

        let effect_popup = NSPopUpButton::new(mtm);
        effect_popup.setFrame(NSRect::new(
            NSPoint::new(8.0, 108.0),
            NSSize::new(92.0, 26.0),
        ));
        effect_popup.addItemWithTitle(&NSString::from_str("允许"));
        effect_popup.addItemWithTitle(&NSString::from_str("拒绝"));
        unsafe {
            effect_popup.setTarget(Some(&target));
            effect_popup.setAction(Some(sel!(performAction:)));
        }
        effect_popup.setTag(20);
        acl_view.addSubview(&effect_popup);

        let scope_combo = NSComboBox::new(mtm);
        scope_combo.setFrame(NSRect::new(
            NSPoint::new(108.0, 108.0),
            NSSize::new(360.0, 26.0),
        ));
        scope_combo.setEditable(true);
        scope_combo.setCompletes(true);
        let mut values = vec!["全部".to_string()];
        values.extend(catalog_scope_options());
        for value in values {
            let object: Retained<AnyObject> =
                unsafe { Retained::cast_unchecked(NSString::from_str(&value)) };
            unsafe { scope_combo.addItemWithObjectValue(&object) };
        }
        scope_combo.setStringValue(&NSString::from_str("全部"));
        acl_view.addSubview(&scope_combo);
        let scope_hint = label(
            mtm,
            "留空=全部；可直接输入未来路径",
            474.0,
            112.0,
            230.0,
            false,
        );
        scope_hint.setFont(Some(&NSFont::systemFontOfSize(10.0)));
        acl_view.addSubview(&scope_hint);

        let read_check = unsafe {
            NSButton::buttonWithTitle_target_action(
                &NSString::from_str("读"),
                Some(&target),
                Some(sel!(performAction:)),
                mtm,
            )
        };
        read_check.setButtonType(NSButtonType::Switch);
        read_check.setTag(21);
        read_check.setState(NSControlStateValueOn);
        read_check.setFrame(NSRect::new(
            NSPoint::new(8.0, 72.0),
            NSSize::new(56.0, 22.0),
        ));
        acl_view.addSubview(&read_check);
        let write_check = unsafe {
            NSButton::buttonWithTitle_target_action(
                &NSString::from_str("写"),
                Some(&target),
                Some(sel!(performAction:)),
                mtm,
            )
        };
        write_check.setButtonType(NSButtonType::Switch);
        write_check.setTag(22);
        write_check.setFrame(NSRect::new(
            NSPoint::new(64.0, 72.0),
            NSSize::new(56.0, 22.0),
        ));
        acl_view.addSubview(&write_check);
        let delete_check = unsafe {
            NSButton::buttonWithTitle_target_action(
                &NSString::from_str("删除"),
                Some(&target),
                Some(sel!(performAction:)),
                mtm,
            )
        };
        delete_check.setButtonType(NSButtonType::Switch);
        delete_check.setTag(23);
        delete_check.setFrame(NSRect::new(
            NSPoint::new(120.0, 72.0),
            NSSize::new(66.0, 22.0),
        ));
        acl_view.addSubview(&delete_check);
        let add_rule = button(mtm, "添加规则", 30, &target);
        add_rule.setFrame(NSRect::new(
            NSPoint::new(196.0, 68.0),
            NSSize::new(96.0, 28.0),
        ));
        acl_view.addSubview(&add_rule);
        let remove_rule = button(mtm, "移除选中", 32, &target);
        remove_rule.setFrame(NSRect::new(
            NSPoint::new(300.0, 68.0),
            NSSize::new(96.0, 28.0),
        ));
        acl_view.addSubview(&remove_rule);
        let save_rule = button(mtm, "保存规则", 31, &target);
        save_rule.setFrame(NSRect::new(
            NSPoint::new(592.0, 68.0),
            NSSize::new(110.0, 28.0),
        ));
        acl_view.addSubview(&save_rule);
        let acl_status = label(mtm, "选择 Bot 后可编辑 ACL 规则", 8.0, 36.0, 690.0, false);
        acl_status.setFont(Some(&NSFont::systemFontOfSize(11.0)));
        acl_view.addSubview(&acl_status);

        let acl_item = NSTabViewItem::new();
        acl_item.setLabel(&NSString::from_str("目录权限 (ACL)"));
        acl_item.setView(Some(&acl_view));
        tab_view.addTabViewItem(&acl_item);

        // Authorization manager: OAuth tokens above, static keys below.
        let auth_view = NSView::new(mtm);
        auth_view.setFrame(NSRect::new(
            NSPoint::new(0.0, 0.0),
            NSSize::new(710.0, 540.0),
        ));

        let oauth_title = label(mtm, "OAuth 2.1 授权令牌", 8.0, 514.0, 690.0, true);
        auth_view.addSubview(&oauth_title);
        let oauth_hint = label(
            mtm,
            "第三方 MCP 客户端接入上方地址后自动弹窗授权",
            8.0,
            492.0,
            690.0,
            false,
        );
        oauth_hint.setFont(Some(&NSFont::systemFontOfSize(10.0)));
        auth_view.addSubview(&oauth_hint);

        let tokens_table = NSTableView::new(mtm);
        tokens_table.addTableColumn(&sidebar::make_column(mtm, "client", "客户端", 260.0));
        tokens_table.addTableColumn(&sidebar::make_column(
            mtm,
            "expiry",
            "过期时间 (UTC)",
            210.0,
        ));
        tokens_table.addTableColumn(&sidebar::make_column(mtm, "status", "状态", 186.0));
        tokens_table.setRowHeight(22.0);
        let token_source = TokenSource::new(mtm);
        let token_data: &ProtocolObject<dyn NSTableViewDataSource> =
            ProtocolObject::from_ref(&*token_source);
        unsafe { tokens_table.setDataSource(Some(token_data)) };
        let tokens_scroll = sidebar::make_scroll(mtm, &tokens_table, 690.0, 166.0);
        tokens_scroll.setFrame(NSRect::new(
            NSPoint::new(8.0, 320.0),
            NSSize::new(694.0, 166.0),
        ));
        auth_view.addSubview(&tokens_scroll);
        let revoke_token = button(mtm, "撤销选中令牌", 50, &target);
        revoke_token.setFrame(NSRect::new(
            NSPoint::new(8.0, 284.0),
            NSSize::new(120.0, 28.0),
        ));
        auth_view.addSubview(&revoke_token);
        let refresh_token = button(mtm, "刷新", 51, &target);
        refresh_token.setFrame(NSRect::new(
            NSPoint::new(136.0, 284.0),
            NSSize::new(72.0, 28.0),
        ));
        auth_view.addSubview(&refresh_token);
        let token_status = label(mtm, "", 216.0, 288.0, 486.0, false);
        token_status.setFont(Some(&NSFont::systemFontOfSize(11.0)));
        auth_view.addSubview(&token_status);

        let key_title = label(mtm, "静态密钥 (SK)", 8.0, 250.0, 690.0, true);
        auth_view.addSubview(&key_title);
        let key_hint = label(
            mtm,
            "用于不支持 OAuth 的脚本或客户端，以 Bearer Token 方式访问",
            8.0,
            230.0,
            690.0,
            false,
        );
        key_hint.setFont(Some(&NSFont::systemFontOfSize(10.0)));
        auth_view.addSubview(&key_hint);

        let keys_table = NSTableView::new(mtm);
        keys_table.addTableColumn(&sidebar::make_column(mtm, "name", "名称", 220.0));
        keys_table.addTableColumn(&sidebar::make_column(mtm, "prefix", "前缀", 190.0));
        keys_table.addTableColumn(&sidebar::make_column(mtm, "status", "状态", 240.0));
        keys_table.setRowHeight(22.0);
        let key_source = KeySource::new(mtm);
        let key_data: &ProtocolObject<dyn NSTableViewDataSource> =
            ProtocolObject::from_ref(&*key_source);
        unsafe { keys_table.setDataSource(Some(key_data)) };
        let keys_scroll = sidebar::make_scroll(mtm, &keys_table, 690.0, 124.0);
        keys_scroll.setFrame(NSRect::new(
            NSPoint::new(8.0, 100.0),
            NSSize::new(694.0, 124.0),
        ));
        auth_view.addSubview(&keys_scroll);
        let key_name = NSTextField::textFieldWithString(&NSString::from_str("default"), mtm);
        key_name.setFrame(NSRect::new(
            NSPoint::new(8.0, 58.0),
            NSSize::new(200.0, 26.0),
        ));
        auth_view.addSubview(&key_name);
        let create_key = button(mtm, "生成密钥", 40, &target);
        create_key.setFrame(NSRect::new(
            NSPoint::new(218.0, 56.0),
            NSSize::new(96.0, 28.0),
        ));
        auth_view.addSubview(&create_key);
        let revoke_key = button(mtm, "撤销选中密钥", 41, &target);
        revoke_key.setFrame(NSRect::new(
            NSPoint::new(322.0, 56.0),
            NSSize::new(120.0, 28.0),
        ));
        auth_view.addSubview(&revoke_key);
        let key_status = label(mtm, "", 8.0, 26.0, 690.0, false);
        key_status.setFont(Some(&NSFont::systemFontOfSize(11.0)));
        auth_view.addSubview(&key_status);

        let auth_item = NSTabViewItem::new();
        auth_item.setLabel(&NSString::from_str("授权管理"));
        auth_item.setView(Some(&auth_view));
        tab_view.addTabViewItem(&auth_item);

        Some(Self {
            window,
            _target: target,
            bot_table,
            _bot_source: bot_source,
            _rule_source: rule_source,
            _key_source: key_source,
            _token_source: token_source,
            bot_heading,
            mcp_label,
            address_label,
            start_button,
            toggle_button,
            counts_label,
            rules_table,
            keys_table,
            tokens_table,
            effect_popup,
            scope_combo,
            read_check,
            write_check,
            delete_check,
            acl_status,
            key_name,
            key_status,
            token_status,
            bots: Vec::new(),
            detail: None,
            pending_rules: Vec::new(),
            mcp_running: current_mcp_running(),
            mcp_port: current_port().unwrap_or_else(crate::ui::default_mcp_port),
            indexed_files: 0,
            indexed_chunks: 0,
            suppress_selection: false,
        })
    }
}

fn endpoint(running: bool, port: u16) -> String {
    if running {
        format!("http://127.0.0.1:{port}/mcp")
    } else {
        format!("http://127.0.0.1:{port}/mcp（未监听）")
    }
}

// ---------------------------------------------------------------------------
// Actions
// ---------------------------------------------------------------------------

fn selected_row(table: &NSTableView) -> Option<usize> {
    let row = table.selectedRow();
    if row < 0 { None } else { Some(row as usize) }
}

fn prompt_new_bot() {
    let Some(mtm) = MainThreadMarker::new() else {
        return;
    };
    let Some(name) = prompt_text(mtm, "新建 Bot", "名称", "MCP Client") else {
        return;
    };
    send_command(UiCommand::CreateBot {
        name,
        description: String::new(),
    });
}

fn toggle_selected_bot() {
    let Some((id, disabled)) =
        with_bot(|state| state.detail.as_ref().map(|d| (d.bot.id, d.bot.disabled))).flatten()
    else {
        show_status("请先选择 Bot", true);
        return;
    };
    send_command(UiCommand::UpdateBot {
        bot_id: id,
        name: None,
        description: None,
        disabled: Some(!disabled),
    });
}

fn delete_selected_bot() {
    let mtm = MainThreadMarker::new().expect("main thread");
    let Some(id) = with_bot(|state| state.detail.as_ref().map(|d| d.bot.id)).flatten() else {
        show_status("请先选择 Bot", true);
        return;
    };
    let alert = NSAlert::new(mtm);
    alert.setMessageText(&NSString::from_str("删除 Bot"));
    alert.setInformativeText(&NSString::from_str(
        "该 Bot 的 ACL、密钥和令牌都会被删除，已签发的授权将失效。",
    ));
    alert.addButtonWithTitle(&NSString::from_str("删除"));
    alert.addButtonWithTitle(&NSString::from_str("取消"));
    if alert.runModal() == NSAlertFirstButtonReturn {
        with_bot_mut(|state| {
            state.detail = None;
            state.pending_rules.clear();
        });
        reload_all_ui();
        send_command(UiCommand::DeleteBot(id));
    }
}

fn toggle_mcp() {
    let running = with_bot(|state| state.mcp_running).unwrap_or(false);
    send_command(UiCommand::ToggleMcpServer(!running));
    if let Some(button) = with_bot(|state| state.start_button.clone()) {
        button.setTitle(&NSString::from_str(if running {
            "正在停止…"
        } else {
            "正在启动…"
        }));
    }
}

fn copy_endpoint() {
    let text = with_bot(|state| endpoint(state.mcp_running, state.mcp_port))
        .unwrap_or_else(|| format!("http://127.0.0.1:{}/mcp", crate::ui::default_mcp_port()));
    let pasteboard = NSPasteboard::generalPasteboard();
    pasteboard.clearContents();
    let _ = pasteboard.setString_forType(&NSString::from_str(&text), unsafe {
        NSPasteboardTypeString
    });
    show_status("MCP 地址已复制到剪贴板", false);
}

fn on_effect_changed() {
    let Some((deny, read_check, write_check, delete_check)) = with_bot(|state| {
        (
            state.effect_popup.indexOfSelectedItem() == 1,
            state.read_check.clone(),
            state.write_check.clone(),
            state.delete_check.clone(),
        )
    }) else {
        return;
    };
    read_check.setState(NSControlStateValueOn);
    write_check.setState(if deny {
        NSControlStateValueOn
    } else {
        NSControlStateValueOff
    });
    delete_check.setState(if deny {
        NSControlStateValueOn
    } else {
        NSControlStateValueOff
    });
}

fn set_acl_status(text: &str) {
    let Some(status) = with_bot(|state| state.acl_status.clone()) else {
        return;
    };
    status.setStringValue(&NSString::from_str(text));
}

fn set_key_status(text: &str) {
    let Some(status) = with_bot(|state| state.key_status.clone()) else {
        return;
    };
    status.setStringValue(&NSString::from_str(text));
}

fn add_rule() {
    let Some((has_detail, effect_popup, scope_combo, read_check, write_check, delete_check, table)) =
        with_bot(|state| {
            (
                state.detail.is_some(),
                state.effect_popup.clone(),
                state.scope_combo.clone(),
                state.read_check.clone(),
                state.write_check.clone(),
                state.delete_check.clone(),
                state.rules_table.clone(),
            )
        })
    else {
        return;
    };
    if !has_detail {
        set_acl_status("请先选择 Bot");
        return;
    }
    let effect = if effect_popup.indexOfSelectedItem() == 1 {
        Effect::Deny
    } else {
        Effect::Allow
    };
    let scope_text = scope_combo.stringValue().to_string();
    let mut can_read = read_check.state() == NSControlStateValueOn;
    let mut can_write = write_check.state() == NSControlStateValueOn;
    let mut can_delete = delete_check.state() == NSControlStateValueOn;
    let scope = scope_for_text(&scope_text);
    if effect == Effect::Deny {
        can_read = true;
        can_write = true;
        can_delete = true;
    } else if !can_read && !can_write && !can_delete {
        can_read = true;
    }
    with_bot_mut(|state| {
        state.pending_rules.push(AclRule::with_effect(
            effect, scope, can_read, can_write, can_delete,
        ));
    });
    table.reloadData();
    set_acl_status("已添加规则，点击“保存规则”写入");
}

fn remove_rule() {
    let Some(table) = with_bot(|state| state.rules_table.clone()) else {
        return;
    };
    let Some(row) = selected_row(&table) else {
        set_acl_status("请选择要移除的规则");
        return;
    };
    with_bot_mut(|state| {
        if row < state.pending_rules.len() {
            state.pending_rules.remove(row);
        }
    });
    table.reloadData();
    set_acl_status("已移除规则（尚未保存）");
}

fn save_rules() {
    let Some((bot_id, rules)) =
        with_bot(|state| Some((state.detail.as_ref()?.bot.id, state.pending_rules.clone())))
            .flatten()
    else {
        set_acl_status("请先选择 Bot");
        return;
    };
    send_command(UiCommand::SaveBotAcl { bot_id, rules });
    set_acl_status("正在保存规则…");
}

fn create_key() {
    let Some((detail_id, key_name, key_status)) = with_bot(|state| {
        Some((
            state.detail.as_ref()?.bot.id,
            state.key_name.clone(),
            state.key_status.clone(),
        ))
    })
    .flatten() else {
        set_key_status("请先选择 Bot");
        return;
    };
    let name = key_name.stringValue().to_string();
    let name = if name.trim().is_empty() {
        "default".to_string()
    } else {
        name
    };
    send_command(UiCommand::CreateBotKey {
        bot_id: detail_id,
        name,
    });
    key_status.setStringValue(&NSString::from_str("正在生成密钥…"));
}

fn revoke_key() {
    let Some((table, status, detail)) = with_bot(|state| {
        (
            state.keys_table.clone(),
            state.key_status.clone(),
            state.detail.clone(),
        )
    }) else {
        return;
    };
    let Some(detail) = detail else {
        status.setStringValue(&NSString::from_str("请先选择 Bot"));
        return;
    };
    let Some(row) = selected_row(&table) else {
        status.setStringValue(&NSString::from_str("请选择要撤销的密钥"));
        return;
    };
    let Some(key) = detail.secret_keys.get(row) else {
        return;
    };
    send_command(UiCommand::RevokeBotKey {
        bot_id: detail.bot.id,
        key_id: key.id,
    });
    status.setStringValue(&NSString::from_str("正在撤销密钥…"));
}

fn revoke_token() {
    let Some((table, status, detail)) = with_bot(|state| {
        (
            state.tokens_table.clone(),
            state.token_status.clone(),
            state.detail.clone(),
        )
    }) else {
        return;
    };
    let Some(detail) = detail else {
        status.setStringValue(&NSString::from_str("请先选择 Bot"));
        return;
    };
    let Some(row) = selected_row(&table) else {
        status.setStringValue(&NSString::from_str("请选择要撤销的令牌"));
        return;
    };
    let Some(token) = detail.tokens.get(row) else {
        return;
    };
    send_command(UiCommand::RevokeBotToken {
        bot_id: detail.bot.id,
        token_id: token.id,
    });
    status.setStringValue(&NSString::from_str("正在撤销令牌…"));
}

/// Manual refresh for the authorization tab: reload the bot list and the current detail.
fn refresh_authorization() {
    let detail_id = with_bot(|state| state.detail.as_ref().map(|detail| detail.bot.id)).flatten();
    send_command(UiCommand::LoadBots);
    if let Some(detail_id) = detail_id {
        send_command(UiCommand::LoadBotDetail(detail_id));
    }
    if let Some(status) = with_bot(|state| state.token_status.clone()) {
        status.setStringValue(&NSString::from_str("正在刷新授权数据…"));
    }
}

fn show_one_time_key(plaintext: &str) {
    let mtm = MainThreadMarker::new().expect("main thread");
    let pasteboard = NSPasteboard::generalPasteboard();
    pasteboard.clearContents();
    let _ = pasteboard.setString_forType(&NSString::from_str(plaintext), unsafe {
        NSPasteboardTypeString
    });
    let alert = NSAlert::new(mtm);
    alert.setMessageText(&NSString::from_str("密钥已生成（仅显示一次）"));
    alert.setInformativeText(&NSString::from_str(
        "明文已复制到剪贴板。关闭后无法再次查看，请立即妥善保存。",
    ));
    alert.addButtonWithTitle(&NSString::from_str("关闭"));
    let field = NSTextField::textFieldWithString(&NSString::from_str(plaintext), mtm);
    field.setFrame(NSRect::new(
        NSPoint::new(0.0, 0.0),
        NSSize::new(520.0, 26.0),
    ));
    field.setEditable(false);
    field.setSelectable(true);
    field.setFont(Some(&NSFont::monospacedSystemFontOfSize_weight(12.0, 0.0)));
    alert.setAccessoryView(Some(&field));
    alert.runModal();
}

fn label(
    mtm: MainThreadMarker,
    text: &str,
    x: f64,
    y: f64,
    width: f64,
    bold: bool,
) -> Retained<NSTextField> {
    let field = NSTextField::labelWithString(&NSString::from_str(text), mtm);
    field.setFrame(NSRect::new(NSPoint::new(x, y), NSSize::new(width, 20.0)));
    let font = if bold {
        NSFont::boldSystemFontOfSize(13.0)
    } else {
        NSFont::systemFontOfSize(11.0)
    };
    field.setFont(Some(&font));
    field
}

fn button(
    mtm: MainThreadMarker,
    title: &str,
    tag: isize,
    target: &BotTarget,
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
    button
}

fn rule_text(rule: &AclRule) -> String {
    let effect = match rule.effect {
        Effect::Allow => "允许",
        Effect::Deny => "拒绝",
    };
    let scope = match &rule.scope {
        ScopeType::All => "全部".to_string(),
        ScopeType::Group(path) => format!("组:{path}"),
        ScopeType::File(path) => format!("文件:{path}"),
    };
    let mut perms = String::new();
    if rule.can_read {
        perms.push('R');
    }
    if rule.can_write {
        perms.push('W');
    }
    if rule.can_delete {
        perms.push('D');
    }
    if perms.is_empty() {
        perms.push('—');
    }
    format!("{effect}  ·  {scope}  ·  {perms}")
}

fn token_client(token: &OauthTokenInfo) -> String {
    oauth_client_label(token.client_name.as_deref(), &token.client_id)
}

// ---------------------------------------------------------------------------
// Table data sources
// ---------------------------------------------------------------------------

#[derive(Debug)]
pub(super) struct EmptyIvars;

define_class!(
    #[unsafe(super = objc2_foundation::NSObject)]
    #[thread_kind = objc2::MainThreadOnly]
    #[ivars = EmptyIvars]
    #[name = "YaniaBotListSource"]
    struct BotListSource;

    unsafe impl NSObjectProtocol for BotListSource {}
    unsafe impl NSControlTextEditingDelegate for BotListSource {}

    unsafe impl NSTableViewDataSource for BotListSource {
        #[unsafe(method(numberOfRowsInTableView:))]
        fn numberOfRowsInTableView(&self, _table: &NSTableView) -> NSInteger {
            with_bot(|state| state.bots.len() as NSInteger).unwrap_or(0)
        }

        #[unsafe(method_id(tableView:objectValueForTableColumn:row:))]
        fn tableView_objectValueForTableColumn_row(
            &self,
            _table: &NSTableView,
            _column: Option<&objc2_app_kit::NSTableColumn>,
            row: NSInteger,
        ) -> Option<Retained<AnyObject>> {
            with_bot(|state| {
                state.bots.get(row as usize).map(|bot| {
                    let text = if bot.disabled {
                        format!("{}（已禁用）", bot.name)
                    } else {
                        bot.name.clone()
                    };
                    unsafe { Retained::cast_unchecked(NSString::from_str(&text)) }
                })
            })
            .flatten()
        }
    }

    unsafe impl NSTableViewDelegate for BotListSource {
        #[unsafe(method(tableViewSelectionDidChange:))]
        fn tableViewSelectionDidChange(&self, _notification: &objc2_foundation::NSNotification) {
            if with_bot(|state| state.suppress_selection).unwrap_or(true) {
                return;
            }
            let Some(table) = with_bot(|state| state.bot_table.clone()) else {
                return;
            };
            let row = table.selectedRow();
            if row < 0 {
                return;
            }
            let id = with_bot(|state| state.bots.get(row as usize).map(|bot| bot.id)).flatten();
            let Some(id) = id else {
                return;
            };
            let current =
                with_bot(|state| state.detail.as_ref().map(|detail| detail.bot.id)).flatten();
            if current != Some(id) {
                send_command(UiCommand::LoadBotDetail(id));
            }
        }
    }
);

impl BotListSource {
    fn new(mtm: MainThreadMarker) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(EmptyIvars);
        unsafe { msg_send![super(this), init] }
    }
}

#[derive(Debug)]
pub(super) struct RuleIvars;

define_class!(
    #[unsafe(super = objc2_foundation::NSObject)]
    #[thread_kind = objc2::MainThreadOnly]
    #[ivars = RuleIvars]
    #[name = "YaniaRuleSource"]
    struct RuleSource;

    unsafe impl NSObjectProtocol for RuleSource {}

    unsafe impl NSTableViewDataSource for RuleSource {
        #[unsafe(method(numberOfRowsInTableView:))]
        fn numberOfRowsInTableView(&self, _table: &NSTableView) -> NSInteger {
            with_bot(|state| state.pending_rules.len() as NSInteger).unwrap_or(0)
        }

        #[unsafe(method_id(tableView:objectValueForTableColumn:row:))]
        fn tableView_objectValueForTableColumn_row(
            &self,
            _table: &NSTableView,
            _column: Option<&objc2_app_kit::NSTableColumn>,
            row: NSInteger,
        ) -> Option<Retained<AnyObject>> {
            with_bot(|state| {
                state.pending_rules.get(row as usize).map(|rule| unsafe {
                    Retained::cast_unchecked(NSString::from_str(&rule_text(rule)))
                })
            })
            .flatten()
        }
    }
);

impl RuleSource {
    fn new(mtm: MainThreadMarker) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(RuleIvars);
        unsafe { msg_send![super(this), init] }
    }
}

#[derive(Debug)]
pub(super) struct KeyIvars;

define_class!(
    #[unsafe(super = objc2_foundation::NSObject)]
    #[thread_kind = objc2::MainThreadOnly]
    #[ivars = KeyIvars]
    #[name = "YaniaKeySource"]
    struct KeySource;

    unsafe impl NSObjectProtocol for KeySource {}

    unsafe impl NSTableViewDataSource for KeySource {
        #[unsafe(method(numberOfRowsInTableView:))]
        fn numberOfRowsInTableView(&self, _table: &NSTableView) -> NSInteger {
            with_bot(|state| {
                state
                    .detail
                    .as_ref()
                    .map(|d| d.secret_keys.len() as NSInteger)
                    .unwrap_or(0)
            })
            .unwrap_or(0)
        }

        #[unsafe(method_id(tableView:objectValueForTableColumn:row:))]
        fn tableView_objectValueForTableColumn_row(
            &self,
            _table: &NSTableView,
            column: Option<&objc2_app_kit::NSTableColumn>,
            row: NSInteger,
        ) -> Option<Retained<AnyObject>> {
            let identifier = column
                .map(|c| c.identifier().to_string())
                .unwrap_or_default();
            with_bot(|state| {
                let key = state.detail.as_ref()?.secret_keys.get(row as usize)?;
                let text = match identifier.as_str() {
                    "prefix" => key.key_prefix.clone(),
                    "status" => {
                        if key.revoked {
                            "已撤销".to_string()
                        } else {
                            format!("有效 · 创建于 {}", format_unix_ms(key.created_at))
                        }
                    }
                    _ => key.name.clone(),
                };
                Some(unsafe { Retained::cast_unchecked(NSString::from_str(&text)) })
            })
            .flatten()
        }
    }
);

impl KeySource {
    fn new(mtm: MainThreadMarker) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(KeyIvars);
        unsafe { msg_send![super(this), init] }
    }
}

#[derive(Debug)]
pub(super) struct TokenIvars;

define_class!(
    #[unsafe(super = objc2_foundation::NSObject)]
    #[thread_kind = objc2::MainThreadOnly]
    #[ivars = TokenIvars]
    #[name = "YaniaTokenSource"]
    struct TokenSource;

    unsafe impl NSObjectProtocol for TokenSource {}

    unsafe impl NSTableViewDataSource for TokenSource {
        #[unsafe(method(numberOfRowsInTableView:))]
        fn numberOfRowsInTableView(&self, _table: &NSTableView) -> NSInteger {
            with_bot(|state| {
                state
                    .detail
                    .as_ref()
                    .map(|d| d.tokens.len() as NSInteger)
                    .unwrap_or(0)
            })
            .unwrap_or(0)
        }

        #[unsafe(method_id(tableView:objectValueForTableColumn:row:))]
        fn tableView_objectValueForTableColumn_row(
            &self,
            _table: &NSTableView,
            column: Option<&objc2_app_kit::NSTableColumn>,
            row: NSInteger,
        ) -> Option<Retained<AnyObject>> {
            let identifier = column
                .map(|c| c.identifier().to_string())
                .unwrap_or_default();
            with_bot(|state| {
                let token = state.detail.as_ref()?.tokens.get(row as usize)?;
                let now = now_unix_secs();
                let text = match identifier.as_str() {
                    "expiry" => format_unix_secs(token.access_expires_at),
                    "status" => {
                        if token.revoked {
                            "已撤销".to_string()
                        } else if token.access_expires_at <= now {
                            "已过期".to_string()
                        } else if token.refresh_expires_at.is_some() {
                            "有效（含刷新令牌）".to_string()
                        } else {
                            "有效".to_string()
                        }
                    }
                    _ => token_client(token),
                };
                Some(unsafe { Retained::cast_unchecked(NSString::from_str(&text)) })
            })
            .flatten()
        }
    }
);

impl TokenSource {
    fn new(mtm: MainThreadMarker) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(TokenIvars);
        unsafe { msg_send![super(this), init] }
    }
}

// ---------------------------------------------------------------------------
// Action target
// ---------------------------------------------------------------------------

define_class!(
    #[unsafe(super = objc2_foundation::NSObject)]
    #[thread_kind = objc2::MainThreadOnly]
    #[ivars = EmptyIvars]
    #[name = "YaniaBotTarget"]
    pub(super) struct BotTarget;

    unsafe impl NSObjectProtocol for BotTarget {}

    impl BotTarget {
        #[unsafe(method(performAction:))]
        fn perform_action(&self, sender: Option<&AnyObject>) {
            let tag = sender
                .and_then(|obj| obj.downcast_ref::<objc2_app_kit::NSControl>())
                .map(|control| control.tag())
                .unwrap_or(-1);
            match tag {
                1 => prompt_new_bot(),
                2 => toggle_selected_bot(),
                3 => delete_selected_bot(),
                10 => toggle_mcp(),
                11 => copy_endpoint(),
                20 => on_effect_changed(),
                30 => add_rule(),
                31 => save_rules(),
                32 => remove_rule(),
                40 => create_key(),
                41 => revoke_key(),
                50 => revoke_token(),
                51 => refresh_authorization(),
                _ => {}
            }
        }
    }
);

impl BotTarget {
    fn new(mtm: MainThreadMarker) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(EmptyIvars);
        unsafe { msg_send![super(this), init] }
    }
}

// Keep borrowed state fields alive for the lifetime of the window.
#[allow(dead_code)]
fn _retain(_: &BotState) {}
