//! Native OAuth consent dialog.
#![allow(non_snake_case)]
//!
//! The dialog is opened by the background consent listener through
//! [`UiEvent::OAuthConsentRequested`](crate::ui::UiEvent::OAuthConsentRequested). Choosing an
//! existing Bot loads and echoes its current ACL; the user's edits are submitted back. An
//! untouched existing Bot keeps every original rule (never silently cleared).

use std::cell::RefCell;

use objc2::rc::Retained;
use objc2::runtime::{AnyObject, NSObjectProtocol, ProtocolObject};
use objc2::{MainThreadMarker, MainThreadOnly, define_class, msg_send, sel};
use objc2_app_kit::{
    NSApplication, NSBackingStoreType, NSButton, NSButtonType, NSColor, NSComboBox,
    NSControlStateValueOff, NSControlStateValueOn, NSFloatingWindowLevel, NSFont, NSPopUpButton,
    NSTableView, NSTableViewDataSource, NSTextField, NSView, NSWindow, NSWindowCollectionBehavior,
    NSWindowDelegate, NSWindowStyleMask,
};
use objc2_foundation::{NSInteger, NSPoint, NSRect, NSSize, NSString};

use crate::auth::policy::{AclRule, Effect, ScopeType};
use crate::ui::{ConsentPromptData, UiBotChoice};

use super::{catalog_scope_options, resolve_consent, scope_for_text, sidebar};

thread_local! {
    static CONSENT: RefCell<Option<ConsentState>> = const { RefCell::new(None) };
}

struct ConsentState {
    window: Retained<NSWindow>,
    _target: Retained<ConsentTarget>,
    _window_delegate: Retained<ConsentWindowDelegate>,
    data: ConsentPromptData,
    pending_rules: Vec<AclRule>,
    mode_popup: Retained<NSPopUpButton>,
    bot_popup: Retained<NSPopUpButton>,
    name_field: Retained<NSTextField>,
    rules_table: Retained<NSTableView>,
    _rule_source: Retained<ConsentRuleSource>,
    effect_popup: Retained<NSPopUpButton>,
    scope_combo: Retained<NSComboBox>,
    read_check: Retained<NSButton>,
    write_check: Retained<NSButton>,
    delete_check: Retained<NSButton>,
    status: Retained<NSTextField>,
}

fn with_consent<R>(f: impl FnOnce(&ConsentState) -> R) -> Option<R> {
    CONSENT.with(|cell| cell.borrow().as_ref().map(f))
}

fn with_consent_mut<R>(f: impl FnOnce(&mut ConsentState) -> R) -> Option<R> {
    CONSENT.with(|cell| cell.borrow_mut().as_mut().map(f))
}

pub fn show(data: ConsentPromptData) {
    let mtm = MainThreadMarker::new().expect("consent dialog must be opened on the main thread");
    // Replace any stale dialog with the newest request.
    dismiss_consent_window();
    let Some(state) = ConsentState::build(mtm, data) else {
        return;
    };
    state.window.setLevel(NSFloatingWindowLevel);
    state.window.setHidesOnDeactivate(false);
    state.window.setCollectionBehavior(
        NSWindowCollectionBehavior::CanJoinAllSpaces
            | NSWindowCollectionBehavior::FullScreenAuxiliary,
    );
    CONSENT.with(|cell| *cell.borrow_mut() = Some(state));
    raise_consent_window(&mtm);
}

/// Raise the consent window above everything and activate the app, so a background OAuth request
/// cannot be hidden behind the browser that initiated it.
fn raise_consent_window(mtm: &MainThreadMarker) {
    let Some(window) = with_consent(|state| state.window.clone()) else {
        return;
    };
    let app = NSApplication::sharedApplication(*mtm);
    #[allow(deprecated)]
    app.activateIgnoringOtherApps(true);
    app.activate();
    window.orderFrontRegardless();
    window.makeKeyAndOrderFront(None);
}

/// Close and release the current consent window. The state is taken out under a short borrow;
/// AppKit calls happen only after that borrow has been released.
pub fn dismiss_consent_window() {
    let state = CONSENT.with(|cell| cell.borrow_mut().take());
    if let Some(state) = state {
        state.window.setDelegate(None);
        state.window.orderOut(None);
        state.window.close();
    }
}

impl ConsentState {
    fn build(mtm: MainThreadMarker, data: ConsentPromptData) -> Option<Self> {
        let window = unsafe {
            NSWindow::initWithContentRect_styleMask_backing_defer(
                NSWindow::alloc(mtm),
                NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(780.0, 640.0)),
                NSWindowStyleMask::Titled | NSWindowStyleMask::Closable,
                NSBackingStoreType::Buffered,
                false,
            )
        };
        unsafe { window.setReleasedWhenClosed(false) };
        window.setTitle(&NSString::from_str("Yania OAuth 授权"));
        window.center();
        let content = NSView::new(mtm);
        content.setFrame(NSRect::new(
            NSPoint::new(0.0, 0.0),
            NSSize::new(780.0, 612.0),
        ));
        window.setContentView(Some(&content));
        let target = ConsentTarget::new(mtm);
        let window_delegate = ConsentWindowDelegate::new(mtm);
        let delegate_ref: &ProtocolObject<dyn NSWindowDelegate> =
            ProtocolObject::from_ref(&*window_delegate);
        window.setDelegate(Some(delegate_ref));

        let heading = label(
            mtm,
            "OAuth 客户端请求访问你的知识库",
            16.0,
            572.0,
            748.0,
            true,
        );
        heading.setFont(Some(&NSFont::boldSystemFontOfSize(16.0)));
        content.addSubview(&heading);

        let mut detail = format!(
            "客户端：{}\nClient ID：{}\n回调地址：{}",
            data.client_name, data.client_id, data.redirect_uri
        );
        if let Some(state) = data.state.as_ref() {
            detail.push_str(&format!("\nstate：{state}"));
        }
        if !data.suggested_scopes.is_empty() {
            detail.push_str(&format!(
                "\n请求的 scopes：{}",
                data.suggested_scopes.join(", ")
            ));
        }
        let info = NSTextField::wrappingLabelWithString(&NSString::from_str(&detail), mtm);
        info.setFrame(NSRect::new(
            NSPoint::new(16.0, 466.0),
            NSSize::new(748.0, 100.0),
        ));
        info.setFont(Some(&NSFont::systemFontOfSize(11.0)));
        info.setTextColor(Some(&NSColor::secondaryLabelColor()));
        content.addSubview(&info);

        let mode_popup = NSPopUpButton::new(mtm);
        mode_popup.setFrame(NSRect::new(
            NSPoint::new(16.0, 426.0),
            NSSize::new(170.0, 26.0),
        ));
        mode_popup.addItemWithTitle(&NSString::from_str("新建 Bot"));
        mode_popup.addItemWithTitle(&NSString::from_str("使用现有 Bot"));
        mode_popup.selectItemAtIndex(0);
        attach(&mode_popup, &target, 1);
        content.addSubview(&mode_popup);

        let name_field = NSTextField::textFieldWithString(
            &NSString::from_str(&format!("{} 客户端", data.client_name)),
            mtm,
        );
        name_field.setFrame(NSRect::new(
            NSPoint::new(196.0, 426.0),
            NSSize::new(360.0, 26.0),
        ));
        name_field.setPlaceholderString(Some(&NSString::from_str("新 Bot 名称")));
        content.addSubview(&name_field);

        let bot_popup = NSPopUpButton::new(mtm);
        bot_popup.setFrame(NSRect::new(
            NSPoint::new(196.0, 426.0),
            NSSize::new(360.0, 26.0),
        ));
        for bot in &data.bots {
            bot_popup.addItemWithTitle(&NSString::from_str(&bot.bot.name));
        }
        bot_popup.setHidden(true);
        attach(&bot_popup, &target, 2);
        content.addSubview(&bot_popup);

        // Rule editor.
        let rules_table = NSTableView::new(mtm);
        rules_table.addTableColumn(&sidebar::make_column(mtm, "rule", "授权规则", 720.0));
        rules_table.setHeaderView(None);
        rules_table.setRowHeight(22.0);
        let rule_source = ConsentRuleSource::new(mtm);
        let rule_data: &ProtocolObject<dyn NSTableViewDataSource> =
            ProtocolObject::from_ref(&*rule_source);
        unsafe { rules_table.setDataSource(Some(rule_data)) };
        let rules_scroll = sidebar::make_scroll(mtm, &rules_table, 740.0, 210.0);
        rules_scroll.setFrame(NSRect::new(
            NSPoint::new(16.0, 206.0),
            NSSize::new(748.0, 212.0),
        ));
        content.addSubview(&rules_scroll);

        let effect_popup = NSPopUpButton::new(mtm);
        effect_popup.setFrame(NSRect::new(
            NSPoint::new(16.0, 166.0),
            NSSize::new(92.0, 26.0),
        ));
        effect_popup.addItemWithTitle(&NSString::from_str("允许"));
        effect_popup.addItemWithTitle(&NSString::from_str("拒绝"));
        attach(&effect_popup, &target, 3);
        content.addSubview(&effect_popup);

        let scope_combo = NSComboBox::new(mtm);
        scope_combo.setFrame(NSRect::new(
            NSPoint::new(116.0, 166.0),
            NSSize::new(380.0, 26.0),
        ));
        scope_combo.setEditable(true);
        let mut values = vec!["全部".to_string()];
        values.extend(catalog_scope_options());
        for value in values {
            let object: Retained<AnyObject> =
                unsafe { Retained::cast_unchecked(NSString::from_str(&value)) };
            unsafe { scope_combo.addItemWithObjectValue(&object) };
        }
        scope_combo.setStringValue(&NSString::from_str("全部"));
        content.addSubview(&scope_combo);

        let read_check = checkbox(mtm, "读", 4, &target, true);
        read_check.setFrame(NSRect::new(
            NSPoint::new(16.0, 132.0),
            NSSize::new(56.0, 22.0),
        ));
        content.addSubview(&read_check);
        let write_check = checkbox(mtm, "写", 5, &target, false);
        write_check.setFrame(NSRect::new(
            NSPoint::new(72.0, 132.0),
            NSSize::new(56.0, 22.0),
        ));
        content.addSubview(&write_check);
        let delete_check = checkbox(mtm, "删除", 6, &target, false);
        delete_check.setFrame(NSRect::new(
            NSPoint::new(128.0, 132.0),
            NSSize::new(66.0, 22.0),
        ));
        content.addSubview(&delete_check);
        let add = button(mtm, "添加授权", 7, &target);
        add.setFrame(NSRect::new(
            NSPoint::new(206.0, 128.0),
            NSSize::new(96.0, 28.0),
        ));
        content.addSubview(&add);
        let remove = button(mtm, "移除选中", 8, &target);
        remove.setFrame(NSRect::new(
            NSPoint::new(310.0, 128.0),
            NSSize::new(96.0, 28.0),
        ));
        content.addSubview(&remove);

        let status = label(mtm, "", 16.0, 90.0, 600.0, false);
        status.setFont(Some(&NSFont::systemFontOfSize(11.0)));
        content.addSubview(&status);

        let reject = button(mtm, "拒绝", 11, &target);
        reject.setFrame(NSRect::new(
            NSPoint::new(520.0, 40.0),
            NSSize::new(110.0, 32.0),
        ));
        content.addSubview(&reject);
        let approve = button(mtm, "允许授权", 10, &target);
        approve.setFrame(NSRect::new(
            NSPoint::new(642.0, 40.0),
            NSSize::new(122.0, 32.0),
        ));
        content.addSubview(&approve);

        let mut state = Self {
            window,
            _target: target,
            _window_delegate: window_delegate,
            data,
            pending_rules: Vec::new(),
            mode_popup,
            bot_popup,
            name_field,
            rules_table,
            _rule_source: rule_source,
            effect_popup,
            scope_combo,
            read_check,
            write_check,
            delete_check,
            status,
        };
        state.load_selected_mode();
        state.rules_table.reloadData();
        Some(state)
    }

    fn load_selected_mode(&mut self) {
        let existing = self.mode_popup.indexOfSelectedItem() == 1;
        self.name_field.setHidden(existing);
        self.bot_popup.setHidden(!existing);
        if existing {
            let index = self.bot_popup.indexOfSelectedItem();
            if let Some(bot) = self.data.bots.get(index.max(0) as usize) {
                self.pending_rules = bot.rules.clone();
                self.status.setStringValue(&NSString::from_str(&format!(
                    "已载入 {} 的 {} 条现有规则；未修改即原样保留",
                    bot.bot.name,
                    bot.rules.len()
                )));
            } else {
                self.pending_rules.clear();
                self.status
                    .setStringValue(&NSString::from_str("没有可用的现有 Bot"));
            }
        } else {
            self.pending_rules.clear();
            self.status
                .setStringValue(&NSString::from_str("将创建新 Bot，请添加至少一条授权规则"));
        }
    }
}

fn attach(control: &objc2_app_kit::NSControl, target: &ConsentTarget, tag: isize) {
    unsafe {
        control.setTarget(Some(target));
        control.setAction(Some(sel!(performAction:)));
    }
    control.setTag(tag);
}

fn checkbox(
    mtm: MainThreadMarker,
    title: &str,
    tag: isize,
    target: &ConsentTarget,
    on: bool,
) -> Retained<NSButton> {
    let check = unsafe {
        NSButton::buttonWithTitle_target_action(
            &NSString::from_str(title),
            Some(target),
            Some(sel!(performAction:)),
            mtm,
        )
    };
    check.setButtonType(NSButtonType::Switch);
    check.setTag(tag);
    check.setState(if on {
        NSControlStateValueOn
    } else {
        NSControlStateValueOff
    });
    check
}

fn button(
    mtm: MainThreadMarker,
    title: &str,
    tag: isize,
    target: &ConsentTarget,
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
        NSFont::boldSystemFontOfSize(12.0)
    } else {
        NSFont::systemFontOfSize(11.0)
    };
    field.setFont(Some(&font));
    field
}

fn reload_rules_ui() {
    let Some(table) = with_consent(|state| state.rules_table.clone()) else {
        return;
    };
    table.reloadData();
}

/// Re-read the mode/bot popups and repopulate the rule table without holding `CONSENT` across
/// any AppKit control access.
fn load_selected_mode_ui() {
    let Some((mode_popup, bot_popup, name_field, status, rules_table)) = with_consent(|state| {
        (
            state.mode_popup.clone(),
            state.bot_popup.clone(),
            state.name_field.clone(),
            state.status.clone(),
            state.rules_table.clone(),
        )
    }) else {
        return;
    };
    let existing = mode_popup.indexOfSelectedItem() == 1;
    name_field.setHidden(existing);
    bot_popup.setHidden(!existing);
    let index = bot_popup.indexOfSelectedItem().max(0) as usize;
    let (pending, message) = with_consent(|state| {
        if existing {
            match state.data.bots.get(index) {
                Some(bot) => (
                    bot.rules.clone(),
                    format!(
                        "已载入 {} 的 {} 条现有规则；未修改即原样保留",
                        bot.bot.name,
                        bot.rules.len()
                    ),
                ),
                None => (Vec::new(), "没有可用的现有 Bot".to_string()),
            }
        } else {
            (
                Vec::new(),
                "将创建新 Bot，请添加至少一条授权规则".to_string(),
            )
        }
    })
    .unwrap_or_default();
    with_consent_mut(|state| state.pending_rules = pending);
    status.setStringValue(&NSString::from_str(&message));
    rules_table.reloadData();
}

fn on_mode_changed() {
    load_selected_mode_ui();
}

fn on_bot_changed() {
    load_selected_mode_ui();
}

fn on_effect_changed() {
    let Some((deny, read_check, write_check, delete_check)) = with_consent(|state| {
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

fn add_rule() {
    let Some((effect_popup, scope_combo, read_check, write_check, delete_check)) =
        with_consent(|state| {
            (
                state.effect_popup.clone(),
                state.scope_combo.clone(),
                state.read_check.clone(),
                state.write_check.clone(),
                state.delete_check.clone(),
            )
        })
    else {
        return;
    };
    let effect = if effect_popup.indexOfSelectedItem() == 1 {
        Effect::Deny
    } else {
        Effect::Allow
    };
    let scope_text = scope_combo.stringValue().to_string();
    let scope = scope_for_text(&scope_text);
    let mut can_read = read_check.state() == NSControlStateValueOn;
    let mut can_write = write_check.state() == NSControlStateValueOn;
    let mut can_delete = delete_check.state() == NSControlStateValueOn;
    if effect == Effect::Deny {
        can_read = true;
        can_write = true;
        can_delete = true;
    } else if !can_read && !can_write && !can_delete {
        can_read = true;
    }
    with_consent_mut(|state| {
        state.pending_rules.push(AclRule::with_effect(
            effect, scope, can_read, can_write, can_delete,
        ));
    });
    reload_rules_ui();
}

fn remove_rule() {
    let Some(table) = with_consent(|state| state.rules_table.clone()) else {
        return;
    };
    let row = table.selectedRow();
    if row >= 0 {
        with_consent_mut(|state| {
            if (row as usize) < state.pending_rules.len() {
                state.pending_rules.remove(row as usize);
            }
        });
        reload_rules_ui();
    }
}

fn approve() {
    let Some((mode_popup, bot_popup, name_field, status, consent_id, client_name, pending)) =
        with_consent(|state| {
            (
                state.mode_popup.clone(),
                state.bot_popup.clone(),
                state.name_field.clone(),
                state.status.clone(),
                state.data.consent_id.clone(),
                state.data.client_name.clone(),
                state.pending_rules.clone(),
            )
        })
    else {
        return;
    };
    if mode_popup.indexOfSelectedItem() == 1 {
        let index = bot_popup.indexOfSelectedItem().max(0) as usize;
        let bot_id = with_consent(|state| state.data.bots.get(index).map(|bot| bot.bot.id));
        let Some(bot_id) = bot_id.flatten() else {
            status.setStringValue(&NSString::from_str("没有可用的现有 Bot"));
            return;
        };
        // Echo exactly what is shown; untouched existing rules are preserved.
        resolve_consent(consent_id, true, UiBotChoice::Existing(bot_id), pending);
        dismiss_consent_window();
        return;
    }
    let name = name_field.stringValue().to_string();
    let name = name.trim().to_string();
    if name.is_empty() {
        status.setStringValue(&NSString::from_str("请输入新 Bot 名称"));
        return;
    }
    if pending.is_empty() {
        status.setStringValue(&NSString::from_str("请先添加至少一条授权规则"));
        return;
    }
    resolve_consent(
        consent_id,
        true,
        UiBotChoice::New {
            name,
            description: format!("OAuth 客户端 {client_name}"),
        },
        pending,
    );
    dismiss_consent_window();
}

fn reject() {
    let consent_id = with_consent(|state| state.data.consent_id.clone());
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
    dismiss_consent_window();
}

define_class!(
    #[unsafe(super = objc2_foundation::NSObject)]
    #[thread_kind = objc2::MainThreadOnly]
    #[ivars = EmptyIvars]
    #[name = "YaniaConsentWindowDelegate"]
    struct ConsentWindowDelegate;

    unsafe impl NSObjectProtocol for ConsentWindowDelegate {}

    unsafe impl NSWindowDelegate for ConsentWindowDelegate {
        #[unsafe(method(windowShouldClose:))]
        fn window_should_close(&self, _sender: &NSWindow) -> bool {
            // Red-X is equivalent to rejecting the request; the `CONSENT.is_some()` guard plus
            // `setDelegate(None)` in `dismiss_consent_window` prevents recursive close callbacks.
            if CONSENT.with(|cell| cell.borrow().is_some()) {
                reject();
            }
            true
        }
    }
);

impl ConsentWindowDelegate {
    fn new(mtm: MainThreadMarker) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(EmptyIvars);
        unsafe { msg_send![super(this), init] }
    }
}

// ---------------------------------------------------------------------------
// Rule table
// ---------------------------------------------------------------------------

#[derive(Debug)]
pub(super) struct EmptyIvars;

define_class!(
    #[unsafe(super = objc2_foundation::NSObject)]
    #[thread_kind = objc2::MainThreadOnly]
    #[ivars = EmptyIvars]
    #[name = "YaniaConsentRuleSource"]
    struct ConsentRuleSource;

    unsafe impl NSObjectProtocol for ConsentRuleSource {}

    unsafe impl NSTableViewDataSource for ConsentRuleSource {
        #[unsafe(method(numberOfRowsInTableView:))]
        fn numberOfRowsInTableView(&self, _table: &NSTableView) -> NSInteger {
            with_consent(|state| state.pending_rules.len() as NSInteger).unwrap_or(0)
        }

        #[unsafe(method_id(tableView:objectValueForTableColumn:row:))]
        fn tableView_objectValueForTableColumn_row(
            &self,
            _table: &NSTableView,
            _column: Option<&objc2_app_kit::NSTableColumn>,
            row: NSInteger,
        ) -> Option<Retained<AnyObject>> {
            with_consent(|state| {
                state.pending_rules.get(row as usize).map(|rule| unsafe {
                    Retained::cast_unchecked(NSString::from_str(&rule_text(rule)))
                })
            })
            .flatten()
        }
    }
);

impl ConsentRuleSource {
    fn new(mtm: MainThreadMarker) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(EmptyIvars);
        unsafe { msg_send![super(this), init] }
    }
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

// ---------------------------------------------------------------------------
// Action target
// ---------------------------------------------------------------------------

define_class!(
    #[unsafe(super = objc2_foundation::NSObject)]
    #[thread_kind = objc2::MainThreadOnly]
    #[ivars = EmptyIvars]
    #[name = "YaniaConsentTarget"]
    pub(super) struct ConsentTarget;

    unsafe impl NSObjectProtocol for ConsentTarget {}

    impl ConsentTarget {
        #[unsafe(method(performAction:))]
        fn perform_action(&self, sender: Option<&AnyObject>) {
            let tag = sender
                .and_then(|obj| obj.downcast_ref::<objc2_app_kit::NSControl>())
                .map(|control| control.tag())
                .unwrap_or(-1);
            match tag {
                1 => on_mode_changed(),
                2 => on_bot_changed(),
                3 => on_effect_changed(),
                7 => add_rule(),
                8 => remove_rule(),
                10 => approve(),
                11 => reject(),
                _ => {}
            }
        }
    }
);

impl ConsentTarget {
    fn new(mtm: MainThreadMarker) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(EmptyIvars);
        unsafe { msg_send![super(this), init] }
    }
}
