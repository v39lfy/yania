//! Sidebar: native `NSOutlineView` catalog tree + search-results table.
#![allow(non_snake_case)]

use objc2::rc::Retained;
use objc2::runtime::{AnyObject, NSObjectProtocol, ProtocolObject};
use objc2::{MainThreadMarker, MainThreadOnly, define_class, msg_send};
use objc2_app_kit::{
    NSControlTextEditingDelegate, NSDragOperation, NSDraggingInfo, NSMenu, NSMenuItem,
    NSOutlineView, NSOutlineViewDataSource, NSOutlineViewDelegate, NSPasteboard, NSPasteboardType,
    NSPasteboardTypeString, NSScrollView, NSTableColumn, NSTableView, NSTableViewDataSource,
    NSTableViewDelegate, NSTextFieldCell,
};
use objc2_foundation::{NSArray, NSInteger, NSNotification, NSNumber, NSString};

use crate::dao::MoveRequest;
use crate::ui::UiCommand;

use super::{ActionTarget, with_state, with_state_opt};

pub struct SidebarViews {
    pub outline_scroll: Retained<NSScrollView>,
    pub outline: Retained<NSOutlineView>,
    pub search_scroll: Retained<NSScrollView>,
    pub search_table: Retained<NSTableView>,
    pub outline_source: Retained<OutlineSource>,
    pub search_source: Retained<SearchSource>,
}

pub fn build(mtm: MainThreadMarker, target: &ActionTarget) -> SidebarViews {
    let outline = NSOutlineView::new(mtm);
    let tree_column = column(mtm, "tree", "", 260.0);
    unsafe { outline.setOutlineTableColumn(Some(&tree_column)) };
    outline.addTableColumn(&tree_column);
    outline.setHeaderView(None);
    outline.setRowHeight(22.0);
    outline.setUsesAlternatingRowBackgroundColors(false);
    outline.setAllowsMultipleSelection(false);
    outline.setAutosaveName(Some(&NSString::from_str("YaniaOutline")));
    let outline_source = OutlineSource::new(mtm);
    let source: &ProtocolObject<dyn NSOutlineViewDataSource> =
        ProtocolObject::from_ref(&*outline_source);
    let delegate: &ProtocolObject<dyn NSOutlineViewDelegate> =
        ProtocolObject::from_ref(&*outline_source);
    unsafe {
        outline.setDataSource(Some(source));
        outline.setDelegate(Some(delegate));
    }
    let menu = build_context_menu(mtm, target);
    unsafe { outline.setMenu(Some(&menu)) };
    let drag_types: [&NSPasteboardType; 1] = [unsafe { NSPasteboardTypeString }];
    outline.registerForDraggedTypes(&NSArray::from_slice(&drag_types));
    outline.setDraggingSourceOperationMask_forLocal(NSDragOperation::Move, true);
    let outline_scroll = scroll_around(&outline, mtm);

    let search_table = NSTableView::new(mtm);
    let search_column = column(mtm, "search", "", 260.0);
    search_table.addTableColumn(&search_column);
    search_table.setHeaderView(None);
    search_table.setRowHeight(32.0);
    search_table.setAllowsMultipleSelection(false);
    let search_source = SearchSource::new(mtm);
    let search_source_data: &ProtocolObject<dyn NSTableViewDataSource> =
        ProtocolObject::from_ref(&*search_source);
    let search_delegate: &ProtocolObject<dyn NSTableViewDelegate> =
        ProtocolObject::from_ref(&*search_source);
    unsafe {
        search_table.setDataSource(Some(search_source_data));
        search_table.setDelegate(Some(search_delegate));
        search_table.setTarget(Some(target));
        search_table.setDoubleAction(Some(objc2::sel!(performAction:)));
    }
    // Tag 40 = open the selected search hit.
    search_table.setTag(40);
    let search_scroll = scroll_around(&search_table, mtm);
    search_scroll.setHidden(true);

    SidebarViews {
        outline_scroll,
        outline,
        search_scroll,
        search_table,
        outline_source,
        search_source,
    }
}

fn column(mtm: MainThreadMarker, id: &str, title: &str, width: f64) -> Retained<NSTableColumn> {
    let column =
        NSTableColumn::initWithIdentifier(NSTableColumn::alloc(mtm), &NSString::from_str(id));
    column.setTitle(&NSString::from_str(title));
    column.setWidth(width);
    let cell = NSTextFieldCell::initTextCell(NSTextFieldCell::alloc(mtm), &NSString::from_str(""));
    unsafe { column.setDataCell(&cell) };
    column
}

fn scroll_around(view: &NSTableView, mtm: MainThreadMarker) -> Retained<NSScrollView> {
    let scroll = NSScrollView::new(mtm);
    scroll.setHasVerticalScroller(true);
    scroll.setAutohidesScrollers(true);
    scroll.setDocumentView(Some(view));
    view.setFrameSize(objc2_foundation::NSSize::new(260.0, 600.0));
    scroll
}

fn build_context_menu(mtm: MainThreadMarker, target: &ActionTarget) -> Retained<NSMenu> {
    let menu = NSMenu::initWithTitle(NSMenu::alloc(mtm), &NSString::from_str("节点操作"));
    let entries = [
        ("新建根页面…", 30, ""),
        ("添加子页面…", 31, ""),
        ("创建同名首页…", 32, ""),
        ("删除…", 33, ""),
        ("", -1, ""),
        ("上移", 34, ""),
        ("下移", 35, ""),
        ("", -1, ""),
        ("拖动可移动或排序", -1, ""),
    ];
    for (title, tag, key) in entries {
        if title.is_empty() {
            menu.addItem(&NSMenuItem::separatorItem(mtm));
            continue;
        }
        let item = unsafe {
            NSMenuItem::initWithTitle_action_keyEquivalent(
                NSMenuItem::alloc(mtm),
                &NSString::from_str(title),
                Some(objc2::sel!(menuAction:)),
                &NSString::from_str(key),
            )
        };
        item.setTag(tag);
        if tag >= 0 {
            unsafe { item.setTarget(Some(target)) };
        } else {
            item.setEnabled(false);
        }
        menu.addItem(&item);
    }
    menu
}

/// Rebuild the outline after a `TreeUpdated` event.
pub fn reload(outline: &NSOutlineView, search_table: &NSTableView) {
    outline.reloadData();
    search_table.reloadData();
    // Expand every group so a newly created parent group is visible immediately.
    let groups = with_state(|s| {
        s.nodes
            .values()
            .filter(|node| node.kind == "group")
            .map(|node| node.id)
            .collect::<Vec<_>>()
    });
    for id in groups {
        let item = NSNumber::new_i64(id);
        let obj: Retained<AnyObject> = unsafe { Retained::cast_unchecked(item) };
        unsafe { outline.expandItem(Some(&obj)) };
    }
}

#[derive(Debug)]
pub(super) struct EmptyIvars;

define_class!(
    #[unsafe(super = objc2_foundation::NSObject)]
    #[thread_kind = objc2::MainThreadOnly]
    #[ivars = EmptyIvars]
    #[name = "YaniaOutlineSource"]
    pub(super) struct OutlineSource;

    unsafe impl NSObjectProtocol for OutlineSource {}
    unsafe impl NSControlTextEditingDelegate for OutlineSource {}

    unsafe impl NSOutlineViewDataSource for OutlineSource {
        #[unsafe(method(outlineView:numberOfChildrenOfItem:))]
        fn outlineView_numberOfChildrenOfItem(
            &self,
            _outline: &NSOutlineView,
            item: Option<&AnyObject>,
        ) -> NSInteger {
            let parent = item.and_then(object_id);
            // AppKit fires the data-source callbacks synchronously from `setDataSource`, which
            // happens while `UiState::build` is still assembling the window and before `STATE`
            // is installed. Treat that window as an empty tree instead of panicking.
            with_state_opt(|s| s.children_ids(parent).len() as NSInteger).unwrap_or(0)
        }

        #[unsafe(method_id(outlineView:child:ofItem:))]
        fn outlineView_child_ofItem(
            &self,
            _outline: &NSOutlineView,
            index: NSInteger,
            item: Option<&AnyObject>,
        ) -> Retained<AnyObject> {
            let parent = item.and_then(object_id);
            let id = with_state_opt(|s| {
                s.children_ids(parent)
                    .get(index as usize)
                    .copied()
                    .unwrap_or(-1)
            })
            .unwrap_or(-1);
            unsafe { Retained::cast_unchecked(NSNumber::new_i64(id)) }
        }

        #[unsafe(method(outlineView:isItemExpandable:))]
        fn outlineView_isItemExpandable(&self, _outline: &NSOutlineView, item: &AnyObject) -> bool {
            object_id(item).is_some_and(|id| {
                with_state_opt(|s| !s.children_ids(Some(id)).is_empty()).unwrap_or(false)
            })
        }

        #[unsafe(method_id(outlineView:objectValueForTableColumn:byItem:))]
        fn outlineView_objectValueForTableColumn_byItem(
            &self,
            _outline: &NSOutlineView,
            _column: Option<&NSTableColumn>,
            item: Option<&AnyObject>,
        ) -> Option<Retained<AnyObject>> {
            let label = match item.and_then(object_id) {
                Some(id) => with_state_opt(|s| s.outline_label(id)),
                None => None,
            };
            label.map(|label| unsafe { Retained::cast_unchecked(NSString::from_str(&label)) })
        }

        #[allow(deprecated)]
        #[unsafe(method(outlineView:writeItems:toPasteboard:))]
        unsafe fn outlineView_writeItems_toPasteboard(
            &self,
            _outline: &NSOutlineView,
            items: &NSArray,
            pasteboard: &NSPasteboard,
        ) -> bool {
            let mut ids = Vec::new();
            for index in 0..items.count() {
                let item = items.objectAtIndex(index);
                if let Some(number) = item.downcast_ref::<NSNumber>() {
                    ids.push(number.as_i64().to_string());
                }
            }
            if ids.is_empty() {
                return false.into();
            }
            pasteboard.clearContents();
            pasteboard.setString_forType(&NSString::from_str(&ids.join(",")), unsafe {
                NSPasteboardTypeString
            })
        }

        #[unsafe(method(outlineView:validateDrop:proposedItem:proposedChildIndex:))]
        unsafe fn outlineView_validateDrop_proposedItem_proposedChildIndex(
            &self,
            outline: &NSOutlineView,
            info: &ProtocolObject<dyn NSDraggingInfo>,
            item: Option<&AnyObject>,
            index: NSInteger,
        ) -> NSDragOperation {
            let pasteboard = info.draggingPasteboard();
            let Some(text) = pasteboard.stringForType(unsafe { NSPasteboardTypeString }) else {
                return NSDragOperation::None;
            };
            let text = text.to_string();
            let Some(source) = text.split(',').next().and_then(|v| v.parse::<i64>().ok()) else {
                return NSDragOperation::None;
            };
            // Never allow dropping a node into itself or a direct descendant.
            if item.and_then(object_id) == Some(source) {
                return NSDragOperation::None;
            }
            unsafe { outline.setDropItem_dropChildIndex(item, index) };
            NSDragOperation::Move
        }

        #[unsafe(method(outlineView:acceptDrop:item:childIndex:))]
        unsafe fn outlineView_acceptDrop_item_childIndex(
            &self,
            _outline: &NSOutlineView,
            info: &ProtocolObject<dyn NSDraggingInfo>,
            item: Option<&AnyObject>,
            index: NSInteger,
        ) -> bool {
            let pasteboard = info.draggingPasteboard();
            let Some(text) = pasteboard.stringForType(unsafe { NSPasteboardTypeString }) else {
                return false.into();
            };
            let text = text.to_string();
            let Some(source) = text.split(',').next().and_then(|v| v.parse::<i64>().ok()) else {
                return false.into();
            };
            let parent = item.and_then(object_id);
            let Some((to_dir_id, target_id, position)) = with_state_opt(|state| {
                if index < 0 {
                    (parent, None, "inside".to_string())
                } else {
                    let siblings = state.children_ids(parent);
                    if let Some(target) = siblings.get(index as usize) {
                        (parent, Some(*target), "before".to_string())
                    } else {
                        (parent, siblings.last().copied(), "after".to_string())
                    }
                }
            }) else {
                return false.into();
            };
            if position != "inside" && target_id.is_none() {
                return false.into();
            }
            let command = UiCommand::MoveNode(MoveRequest {
                from_id: source,
                to_dir_id,
                target_id,
                position: Some(position),
            });
            super::send_ui(command);
            true.into()
        }
    }

    unsafe impl NSOutlineViewDelegate for OutlineSource {
        #[unsafe(method(outlineViewSelectionDidChange:))]
        fn outlineViewSelectionDidChange(&self, _notification: &NSNotification) {
            let Some(outline) = with_state_opt(|s| s.outline.clone()) else {
                return;
            };
            let row = outline.selectedRow();
            if row < 0 {
                return;
            }
            let item = outline.itemAtRow(row);
            let id = item.and_then(|obj| object_id(&obj));
            if let Some(id) = id {
                super::open_outline_node(id);
            }
        }
    }
);

impl OutlineSource {
    fn new(mtm: MainThreadMarker) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(EmptyIvars);
        unsafe { msg_send![super(this), init] }
    }
}

define_class!(
    #[unsafe(super = objc2_foundation::NSObject)]
    #[thread_kind = objc2::MainThreadOnly]
    #[ivars = EmptyIvars]
    #[name = "YaniaSearchSource"]
    pub(super) struct SearchSource;

    unsafe impl NSObjectProtocol for SearchSource {}
    unsafe impl NSControlTextEditingDelegate for SearchSource {}

    unsafe impl NSTableViewDataSource for SearchSource {
        #[unsafe(method(numberOfRowsInTableView:))]
        fn numberOfRowsInTableView(&self, _table: &NSTableView) -> NSInteger {
            with_state_opt(|s| s.hits.len() as NSInteger).unwrap_or(0)
        }

        #[unsafe(method_id(tableView:objectValueForTableColumn:row:))]
        fn tableView_objectValueForTableColumn_row(
            &self,
            _table: &NSTableView,
            _column: Option<&NSTableColumn>,
            row: NSInteger,
        ) -> Option<Retained<AnyObject>> {
            let label = with_state_opt(|s| {
                s.hits.get(row as usize).map(|hit| {
                    let title = if hit.heading_path.is_empty() {
                        hit.rel_path.clone()
                    } else {
                        format!("{}  ·  {}", hit.heading_path, hit.rel_path)
                    };
                    format!("{}   L{}-{}", title, hit.start_line, hit.end_line)
                })
            });
            label
                .flatten()
                .map(|label| unsafe { Retained::cast_unchecked(NSString::from_str(&label)) })
        }
    }

    unsafe impl NSTableViewDelegate for SearchSource {
        #[unsafe(method(tableViewSelectionDidChange:))]
        fn tableViewSelectionDidChange(&self, _notification: &NSNotification) {
            // Single click only selects; double-click opens through the target/action.
        }
    }
);

impl SearchSource {
    fn new(mtm: MainThreadMarker) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(EmptyIvars);
        unsafe { msg_send![super(this), init] }
    }
}

fn object_id(obj: &AnyObject) -> Option<i64> {
    obj.downcast_ref::<NSNumber>().map(|n| n.as_i64())
}

/// Table utility shared by the bot/consent windows.
pub(crate) fn make_column(
    mtm: MainThreadMarker,
    id: &str,
    title: &str,
    width: f64,
) -> Retained<NSTableColumn> {
    column(mtm, id, title, width)
}

pub(crate) fn make_scroll(
    mtm: MainThreadMarker,
    view: &NSTableView,
    width: f64,
    height: f64,
) -> Retained<NSScrollView> {
    let scroll = NSScrollView::new(mtm);
    scroll.setHasVerticalScroller(true);
    scroll.setAutohidesScrollers(true);
    scroll.setDocumentView(Some(view));
    view.setFrameSize(objc2_foundation::NSSize::new(width, height));
    scroll
}
