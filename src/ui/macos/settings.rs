//! Native settings sheet: knowledge-base root, MCP port/auto-start, update check, reindex.

use std::cell::RefCell;

use objc2::rc::Retained;
use objc2::runtime::{AnyObject, NSObjectProtocol};
use objc2::{MainThreadMarker, MainThreadOnly, define_class, msg_send, sel};
use objc2_app_kit::{
    NSApplication, NSBackingStoreType, NSButton, NSButtonType, NSColor, NSControlStateValueOff,
    NSControlStateValueOn, NSFont, NSModalResponseOK, NSOpenPanel, NSTextField, NSView, NSWindow,
    NSWindowStyleMask,
};
use objc2_foundation::{NSPoint, NSRect, NSSize, NSString};

use crate::ui::{UiCommand, UpdateUiPhase};

use super::{
    auto_check_update_enabled, auto_start_enabled, current_port, current_version_label,
    send_command, set_auto_start, set_mcp_port, show_status, update_phase_now,
    update_status_is_error, update_status_text,
};

thread_local! {
    static SETTINGS: RefCell<Option<SettingsState>> = const { RefCell::new(None) };
}

struct SettingsState {
    window: Retained<NSWindow>,
    _target: Retained<SettingsTarget>,
    root_label: Retained<NSTextField>,
    port_field: Retained<NSTextField>,
    mcp_auto_check: Retained<NSButton>,
    status: Retained<NSTextField>,
    version_label: Retained<NSTextField>,
    auto_update_check: Retained<NSButton>,
    update_status: Retained<NSTextField>,
    check_update: Retained<NSButton>,
    cancel_download: Retained<NSButton>,
    restart_update: Retained<NSButton>,
}

pub fn show() {
    let mtm = MainThreadMarker::new().expect("settings must be opened on the main thread");
    let existing = SETTINGS.with(|cell| cell.borrow().as_ref().map(|s| s.window.clone()));
    if let Some(window) = existing {
        refresh();
        window.makeKeyAndOrderFront(None);
        NSApplication::sharedApplication(mtm).activate();
        return;
    }
    let Some(state) = SettingsState::build(mtm) else {
        return;
    };
    state.window.makeKeyAndOrderFront(None);
    NSApplication::sharedApplication(mtm).activate();
    SETTINGS.with(|cell| *cell.borrow_mut() = Some(state));
    sync_update();
}

fn refresh() {
    let Some((root_label, port_field, mcp_auto_check)) = SETTINGS.with(|cell| {
        cell.borrow().as_ref().map(|state| {
            (
                state.root_label.clone(),
                state.port_field.clone(),
                state.mcp_auto_check.clone(),
            )
        })
    }) else {
        return;
    };
    let root = super::root_label();
    let port = current_port();
    let auto = auto_start_enabled();
    root_label.setStringValue(&NSString::from_str(&root));
    if let Some(port) = port {
        port_field.setStringValue(&NSString::from_str(&port.to_string()));
    }
    mcp_auto_check.setState(if auto {
        NSControlStateValueOn
    } else {
        NSControlStateValueOff
    });
    sync_update();
}

/// Mirror the background update state into the inline settings controls. All state is copied out
/// of the `RefCell` before any AppKit call so re-entrant layout cannot panic.
pub(super) fn sync_update() {
    let Some((
        auto_check,
        version_label,
        update_status,
        check_update,
        cancel_download,
        restart_update,
    )) = SETTINGS.with(|cell| {
        cell.borrow().as_ref().map(|state| {
            (
                state.auto_update_check.clone(),
                state.version_label.clone(),
                state.update_status.clone(),
                state.check_update.clone(),
                state.cancel_download.clone(),
                state.restart_update.clone(),
            )
        })
    })
    else {
        return;
    };
    let enabled = auto_check_update_enabled();
    let phase = update_phase_now();
    let message = update_status_text();
    let is_error = update_status_is_error();

    auto_check.setState(if enabled {
        NSControlStateValueOn
    } else {
        NSControlStateValueOff
    });
    version_label.setStringValue(&NSString::from_str(&current_version_label()));
    set_status_field(&update_status, &message, is_error);
    let downloading = phase == UpdateUiPhase::Downloading;
    let ready = phase == UpdateUiPhase::Ready;
    check_update.setEnabled(!downloading);
    cancel_download.setHidden(!downloading);
    cancel_download.setEnabled(downloading);
    restart_update.setHidden(!ready);
    restart_update.setEnabled(ready);
}

impl SettingsState {
    fn build(mtm: MainThreadMarker) -> Option<Self> {
        let window = unsafe {
            NSWindow::initWithContentRect_styleMask_backing_defer(
                NSWindow::alloc(mtm),
                NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(620.0, 540.0)),
                NSWindowStyleMask::Titled | NSWindowStyleMask::Closable,
                NSBackingStoreType::Buffered,
                false,
            )
        };
        unsafe { window.setReleasedWhenClosed(false) };
        window.setTitle(&NSString::from_str("Yania 设置"));
        window.center();
        let content = NSView::new(mtm);
        content.setFrame(NSRect::new(
            NSPoint::new(0.0, 0.0),
            NSSize::new(620.0, 540.0),
        ));
        window.setContentView(Some(&content));

        let target = SettingsTarget::new(mtm);

        // ---- Update section -------------------------------------------------
        let update_title = label(mtm, "应用更新", 16.0, 506.0, 560.0);
        content.addSubview(&update_title);

        let version_label = NSTextField::wrappingLabelWithString(
            &NSString::from_str(&current_version_label()),
            mtm,
        );
        version_label.setFrame(NSRect::new(
            NSPoint::new(16.0, 478.0),
            NSSize::new(588.0, 20.0),
        ));
        version_label.setFont(Some(&NSFont::systemFontOfSize(12.0)));
        content.addSubview(&version_label);

        let auto_update_check = unsafe {
            NSButton::buttonWithTitle_target_action(
                &NSString::from_str("启动时自动检查更新"),
                Some(&target),
                Some(sel!(performAction:)),
                mtm,
            )
        };
        auto_update_check.setButtonType(NSButtonType::Switch);
        auto_update_check.setTag(6);
        auto_update_check.setState(if auto_check_update_enabled() {
            NSControlStateValueOn
        } else {
            NSControlStateValueOff
        });
        auto_update_check.setFrame(NSRect::new(
            NSPoint::new(16.0, 450.0),
            NSSize::new(280.0, 24.0),
        ));
        content.addSubview(&auto_update_check);

        let check_update = button(mtm, "检查更新", 5, &target);
        check_update.setFrame(NSRect::new(
            NSPoint::new(16.0, 414.0),
            NSSize::new(100.0, 28.0),
        ));
        content.addSubview(&check_update);

        let cancel_download = button(mtm, "取消下载", 7, &target);
        cancel_download.setFrame(NSRect::new(
            NSPoint::new(126.0, 414.0),
            NSSize::new(100.0, 28.0),
        ));
        cancel_download.setHidden(true);
        content.addSubview(&cancel_download);

        let restart_update = button(mtm, "立即重启并更新", 8, &target);
        restart_update.setFrame(NSRect::new(
            NSPoint::new(236.0, 414.0),
            NSSize::new(150.0, 28.0),
        ));
        restart_update.setHidden(true);
        content.addSubview(&restart_update);

        let update_status = label(mtm, &update_status_text(), 16.0, 382.0, 588.0);
        update_status.setFont(Some(&NSFont::systemFontOfSize(11.0)));
        update_status.setTextColor(Some(&NSColor::secondaryLabelColor()));
        content.addSubview(&update_status);

        // ---- Knowledge base -------------------------------------------------
        let root_title = label(mtm, "知识库目录", 16.0, 344.0, 560.0);
        content.addSubview(&root_title);
        let root_label =
            NSTextField::wrappingLabelWithString(&NSString::from_str(&super::root_label()), mtm);
        root_label.setFrame(NSRect::new(
            NSPoint::new(16.0, 302.0),
            NSSize::new(588.0, 36.0),
        ));
        root_label.setFont(Some(&NSFont::systemFontOfSize(12.0)));
        root_label.setTextColor(Some(&NSColor::secondaryLabelColor()));
        content.addSubview(&root_label);
        let choose = button(mtm, "选择目录…", 1, &target);
        choose.setFrame(NSRect::new(
            NSPoint::new(16.0, 266.0),
            NSSize::new(120.0, 28.0),
        ));
        content.addSubview(&choose);

        // ---- MCP ------------------------------------------------------------
        let port_title = label(mtm, "MCP 端口（仅监听 127.0.0.1）", 16.0, 224.0, 320.0);
        content.addSubview(&port_title);
        let port_field = NSTextField::textFieldWithString(
            &NSString::from_str(
                &current_port()
                    .unwrap_or_else(crate::ui::default_mcp_port)
                    .to_string(),
            ),
            mtm,
        );
        port_field.setFrame(NSRect::new(
            NSPoint::new(16.0, 188.0),
            NSSize::new(100.0, 26.0),
        ));
        content.addSubview(&port_field);
        let apply_port = button(mtm, "应用端口", 2, &target);
        apply_port.setFrame(NSRect::new(
            NSPoint::new(126.0, 186.0),
            NSSize::new(100.0, 28.0),
        ));
        content.addSubview(&apply_port);
        let hint = label(mtm, "修改端口会重启 MCP 服务", 236.0, 191.0, 360.0);
        hint.setFont(Some(&NSFont::systemFontOfSize(11.0)));
        hint.setTextColor(Some(&NSColor::secondaryLabelColor()));
        content.addSubview(&hint);

        let mcp_auto_check = unsafe {
            NSButton::buttonWithTitle_target_action(
                &NSString::from_str("登录时自动启动 MCP"),
                Some(&target),
                Some(sel!(performAction:)),
                mtm,
            )
        };
        mcp_auto_check.setButtonType(NSButtonType::Switch);
        mcp_auto_check.setTag(3);
        mcp_auto_check.setState(if auto_start_enabled() {
            NSControlStateValueOn
        } else {
            NSControlStateValueOff
        });
        mcp_auto_check.setFrame(NSRect::new(
            NSPoint::new(16.0, 144.0),
            NSSize::new(260.0, 24.0),
        ));
        content.addSubview(&mcp_auto_check);

        let reindex = button(mtm, "立即重建索引", 4, &target);
        reindex.setFrame(NSRect::new(
            NSPoint::new(16.0, 100.0),
            NSSize::new(140.0, 28.0),
        ));
        content.addSubview(&reindex);

        let status = label(mtm, "", 16.0, 40.0, 588.0);
        status.setFont(Some(&NSFont::systemFontOfSize(11.0)));
        status.setTextColor(Some(&NSColor::secondaryLabelColor()));
        content.addSubview(&status);

        Some(Self {
            window,
            _target: target,
            root_label,
            port_field,
            mcp_auto_check,
            status,
            version_label,
            auto_update_check,
            update_status,
            check_update,
            cancel_download,
            restart_update,
        })
    }
}

fn set_status_field(status: &NSTextField, message: &str, is_error: bool) {
    status.setStringValue(&NSString::from_str(message));
    let color = if is_error {
        NSColor::systemRedColor()
    } else {
        NSColor::secondaryLabelColor()
    };
    status.setTextColor(Some(&color));
}

fn label(mtm: MainThreadMarker, text: &str, x: f64, y: f64, width: f64) -> Retained<NSTextField> {
    let field = NSTextField::labelWithString(&NSString::from_str(text), mtm);
    field.setFrame(NSRect::new(NSPoint::new(x, y), NSSize::new(width, 20.0)));
    field.setFont(Some(&NSFont::boldSystemFontOfSize(12.0)));
    field
}

fn button(
    mtm: MainThreadMarker,
    title: &str,
    tag: isize,
    target: &SettingsTarget,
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

fn choose_root() {
    let Some(mtm) = MainThreadMarker::new() else {
        return;
    };
    let panel = NSOpenPanel::openPanel(mtm);
    panel.setCanChooseDirectories(true);
    panel.setCanChooseFiles(false);
    panel.setAllowsMultipleSelection(false);
    panel.setMessage(Some(&NSString::from_str("选择知识库目录")));
    if panel.runModal() == NSModalResponseOK {
        if let Some(url) = panel.URLs().iter().next() {
            if let Some(path) = url.path() {
                send_command(UiCommand::OpenWorkspace(std::path::PathBuf::from(
                    path.to_string(),
                )));
            }
        }
    }
}

fn apply_port() {
    let Some((port_field, status)) = SETTINGS.with(|cell| {
        cell.borrow()
            .as_ref()
            .map(|state| (state.port_field.clone(), state.status.clone()))
    }) else {
        return;
    };
    let text = port_field.stringValue().to_string();
    match text.trim().parse::<u16>() {
        Ok(port) if port > 0 => {
            set_mcp_port(port);
            set_status_field(&status, "端口已更新，MCP 正在按新端口重启", false);
        }
        _ => set_status_field(&status, "端口必须是 1-65535 的整数", true),
    }
}

fn toggle_auto() {
    let Some(mcp_auto_check) =
        SETTINGS.with(|cell| cell.borrow().as_ref().map(|s| s.mcp_auto_check.clone()))
    else {
        return;
    };
    let enabled = mcp_auto_check.state() == NSControlStateValueOn;
    set_auto_start(enabled);
    show_status(
        if enabled {
            "已开启 MCP 自动启动"
        } else {
            "已关闭 MCP 自动启动"
        },
        false,
    );
}

fn toggle_auto_update() {
    let Some(auto_update_check) =
        SETTINGS.with(|cell| cell.borrow().as_ref().map(|s| s.auto_update_check.clone()))
    else {
        return;
    };
    let enabled = auto_update_check.state() == NSControlStateValueOn;
    super::set_auto_check_update(enabled);
    let Some(status) =
        SETTINGS.with(|cell| cell.borrow().as_ref().map(|s| s.update_status.clone()))
    else {
        return;
    };
    set_status_field(
        &status,
        if enabled {
            "已开启启动时自动检查更新"
        } else {
            "已关闭启动时自动检查更新"
        },
        false,
    );
}

#[derive(Debug)]
pub(super) struct EmptyIvars;

define_class!(
    #[unsafe(super = objc2_foundation::NSObject)]
    #[thread_kind = objc2::MainThreadOnly]
    #[ivars = EmptyIvars]
    #[name = "YaniaSettingsTarget"]
    pub(super) struct SettingsTarget;

    unsafe impl NSObjectProtocol for SettingsTarget {}

    impl SettingsTarget {
        #[unsafe(method(performAction:))]
        fn perform_action(&self, sender: Option<&AnyObject>) {
            let tag = sender
                .and_then(|obj| obj.downcast_ref::<objc2_app_kit::NSControl>())
                .map(|control| control.tag())
                .unwrap_or(-1);
            match tag {
                1 => choose_root(),
                2 => apply_port(),
                3 => toggle_auto(),
                4 => {
                    let status = SETTINGS.with(|cell| {
                        cell.borrow().as_ref().map(|state| state.status.clone())
                    });
                    super::reindex();
                    if let Some(status) = status {
                        set_status_field(&status, "已提交重建索引任务", false);
                    }
                }
                5 => super::request_update_check(),
                6 => toggle_auto_update(),
                7 => super::cancel_update_download(),
                8 => super::install_downloaded_update(),
                _ => {}
            }
        }
    }
);

impl SettingsTarget {
    fn new(mtm: MainThreadMarker) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(EmptyIvars);
        unsafe { msg_send![super(this), init] }
    }
}
