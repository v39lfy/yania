//! Win32 catalog tree (`SysTreeView32`), search results (`SysListView32`), context menu and
//! drag-to-move support.

use windows::Win32::Foundation::{HWND, LPARAM, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::HFONT;
use windows::Win32::Graphics::Gdi::ScreenToClient;
use windows::Win32::UI::Controls::{
    HIMAGELIST, HTREEITEM, ImageList_BeginDrag, ImageList_Destroy, ImageList_DragEnter,
    ImageList_DragLeave, ImageList_DragMove, ImageList_EndDrag, NMHDR, NMTREEVIEWW, TVE_EXPAND,
    TVGN_CARET, TVHITTESTINFO, TVHT_ONITEM, TVI_LAST, TVI_ROOT, TVIF_CHILDREN, TVIF_PARAM,
    TVIF_TEXT, TVINSERTSTRUCTW, TVINSERTSTRUCTW_0, TVITEM_MASK, TVITEMW, TVM_CREATEDRAGIMAGE,
    TVM_EXPAND, TVM_GETITEMW, TVM_HITTEST, TVM_INSERTITEMW, TVM_SELECTITEM,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{ReleaseCapture, SetCapture};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, DestroyMenu, GetCursorPos, HMENU, MF_SEPARATOR, MF_STRING,
    TPM_LEFTALIGN, TPM_RETURNCMD, TPM_RIGHTBUTTON, TrackPopupMenu,
};
use windows::core::{PCWSTR, w};

use super::util::{self, wide};
use super::{with_state, with_state_mut};

pub struct Views {
    pub tree: HWND,
    pub list: HWND,
    pub context_menu: HMENU,
}

pub unsafe fn build(parent: HWND, font: HFONT) -> Views {
    let tree = unsafe { util::tree_view(parent, super::ID_TREE, font) };
    unsafe {
        super::dwm_dark_control(tree);
        // Double buffering keeps the tree smooth while background updates arrive.
        windows::Win32::UI::WindowsAndMessaging::SendMessageW(
            tree,
            windows::Win32::UI::Controls::TVM_SETEXTENDEDSTYLE,
            Some(WPARAM(
                windows::Win32::UI::Controls::TVS_EX_DOUBLEBUFFER as usize,
            )),
            Some(LPARAM(
                windows::Win32::UI::Controls::TVS_EX_DOUBLEBUFFER as isize,
            )),
        );
    }
    let list = unsafe { util::list_view(parent, super::ID_LIST, font) };
    unsafe {
        util::set_list_columns(list, &[("搜索结果", 420)]);
    }
    let menu = unsafe { CreatePopupMenu() }.unwrap_or_default();
    for (title, id) in [
        ("新建根页面…", super::ID_CTX_NEW_ROOT),
        ("添加子页面…", super::ID_CTX_NEW_CHILD),
        ("创建同名首页…", super::ID_CTX_HOME),
        ("删除…", super::ID_CTX_DELETE),
    ] {
        let text = wide(title);
        let _ = unsafe { AppendMenuW(menu, MF_STRING, id as usize, PCWSTR(text.as_ptr())) };
    }
    let _ = unsafe { AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null()) };
    for (title, id) in [("上移", super::ID_CTX_UP), ("下移", super::ID_CTX_DOWN)] {
        let text = wide(title);
        let _ = unsafe { AppendMenuW(menu, MF_STRING, id as usize, PCWSTR(text.as_ptr())) };
    }
    Views {
        tree,
        list,
        context_menu: menu,
    }
}

pub unsafe fn destroy(views: &Views) {
    unsafe {
        let _ = DestroyMenu(views.context_menu);
    }
}

fn label(id: i64) -> String {
    with_state(|s| s.outline_label(id)).unwrap_or_default()
}

fn children(id: Option<i64>) -> Vec<i64> {
    with_state(|s| s.children_ids(id)).unwrap_or_default()
}

/// Rebuild the tree, expand every group, then restore the current page selection.
pub unsafe fn reload(tree: HWND, list: HWND) {
    unsafe {
        windows::Win32::UI::WindowsAndMessaging::SendMessageW(
            tree,
            windows::Win32::UI::Controls::TVM_DELETEITEM,
            Some(WPARAM(0)),
            Some(LPARAM(TVI_ROOT.0)),
        );
    }
    let roots = with_state(|s| s.roots.clone()).unwrap_or_default();
    let mut handles = std::collections::HashMap::new();
    for id in roots {
        unsafe { insert_node(tree, TVI_ROOT, id, &mut handles) };
    }
    for (id, handle) in &handles {
        if !children(Some(*id)).is_empty() {
            unsafe {
                windows::Win32::UI::WindowsAndMessaging::SendMessageW(
                    tree,
                    TVM_EXPAND,
                    Some(WPARAM(TVE_EXPAND.0 as usize)),
                    Some(LPARAM(handle.0)),
                );
            }
        }
    }
    with_state_mut(|s| {
        s.tree_items = handles;
    });
    unsafe { select_current(tree) };
    unsafe { reload_search(list) };
}

unsafe fn insert_node(
    tree: HWND,
    parent: HTREEITEM,
    id: i64,
    handles: &mut std::collections::HashMap<i64, HTREEITEM>,
) {
    let text = label(id);
    let mut text = wide(&text);
    let has_children = !children(Some(id)).is_empty();
    let item = TVITEMW {
        mask: TVITEM_MASK(TVIF_TEXT.0 | TVIF_PARAM.0 | TVIF_CHILDREN.0),
        hItem: HTREEITEM(0),
        state: Default::default(),
        stateMask: Default::default(),
        pszText: windows::core::PWSTR(text.as_mut_ptr()),
        cchTextMax: 0,
        iImage: 0,
        iSelectedImage: 0,
        cChildren: windows::Win32::UI::Controls::TVITEMEXW_CHILDREN(if has_children {
            1
        } else {
            0
        }),
        lParam: LPARAM(id as isize),
    };
    let insert = TVINSERTSTRUCTW {
        hParent: parent,
        hInsertAfter: TVI_LAST,
        Anonymous: TVINSERTSTRUCTW_0 { item },
    };
    let handle = unsafe {
        windows::Win32::UI::WindowsAndMessaging::SendMessageW(
            tree,
            TVM_INSERTITEMW,
            Some(WPARAM(0)),
            Some(LPARAM(&insert as *const _ as isize)),
        )
    };
    let handle = HTREEITEM(handle.0);
    if handle.0 == 0 {
        return;
    }
    handles.insert(id, handle);
    for child in children(Some(id)) {
        unsafe { insert_node(tree, handle, child, handles) };
    }
}

pub(super) unsafe fn select_current(tree: HWND) {
    let id = with_state(|s| s.current.as_ref().map(|p| s.outline_item_id(p.id))).flatten();
    let Some(id) = id else {
        return;
    };
    let handle = with_state(|s| s.tree_items.get(&id).copied()).flatten();
    let Some(handle) = handle else {
        return;
    };
    with_state_mut(|s| s.suppress_selection = true);
    unsafe {
        windows::Win32::UI::WindowsAndMessaging::SendMessageW(
            tree,
            TVM_SELECTITEM,
            Some(WPARAM(TVGN_CARET as usize)),
            Some(LPARAM(handle.0)),
        );
    }
    with_state_mut(|s| s.suppress_selection = false);
}

pub unsafe fn reload_search(list: HWND) {
    unsafe {
        util::clear_list(list);
    }
    let hits = with_state(|s| s.hits.clone()).unwrap_or_default();
    for hit in hits {
        let title = if hit.heading_path.is_empty() {
            hit.rel_path.clone()
        } else {
            format!("{}  ·  {}", hit.heading_path, hit.rel_path)
        };
        let label = format!("{}   L{}-{}", title, hit.start_line, hit.end_line);
        unsafe { util::add_list_row(list, &[label]) };
    }
}

fn item_id(tree: HWND, handle: HTREEITEM) -> Option<i64> {
    let mut item = TVITEMW {
        mask: TVITEM_MASK(TVIF_PARAM.0),
        hItem: handle,
        ..Default::default()
    };
    let result = unsafe {
        windows::Win32::UI::WindowsAndMessaging::SendMessageW(
            tree,
            TVM_GETITEMW,
            Some(WPARAM(0)),
            Some(LPARAM(&mut item as *mut _ as isize)),
        )
    };
    if result.0 == 0 {
        None
    } else {
        Some(item.lParam.0 as i64)
    }
}

fn is_group(id: i64) -> bool {
    with_state(|s| s.nodes.get(&id).is_some_and(|n| n.kind == "group")).unwrap_or(false)
}

/// Handle tree/list notifications. Returns true when the notification was consumed.
pub unsafe fn handle_notify(lparam: LPARAM) -> bool {
    if lparam.0 == 0 {
        return false;
    }
    let header = unsafe { &*(lparam.0 as *const NMHDR) };
    let tree = with_state(|s| s.tree).unwrap_or_default();
    let list = with_state(|s| s.list).unwrap_or_default();
    if header.hwndFrom == tree {
        match header.code {
            windows::Win32::UI::Controls::TVN_SELCHANGEDW => {
                let event = unsafe { &*(lparam.0 as *const NMTREEVIEWW) };
                if let Some(id) = item_id(tree, event.itemNew.hItem) {
                    super::open_outline_node(id);
                }
                true
            }
            windows::Win32::UI::Controls::NM_RCLICK => {
                unsafe { show_context_menu(tree) };
                true
            }
            windows::Win32::UI::Controls::TVN_BEGINDRAGW => {
                let event = unsafe { &*(lparam.0 as *const NMTREEVIEWW) };
                if let Some(id) = item_id(tree, event.itemNew.hItem) {
                    unsafe { begin_drag(tree, id) };
                }
                true
            }
            _ => false,
        }
    } else if header.hwndFrom == list {
        if header.code == windows::Win32::UI::Controls::NM_DBLCLK {
            let row = unsafe { util::selected_list_row(list) };
            unsafe { open_selected_hit(row) };
            true
        } else {
            false
        }
    } else {
        false
    }
}

unsafe fn show_context_menu(tree: HWND) {
    let mut point = POINT::default();
    if unsafe { GetCursorPos(&mut point) }.is_err() {
        return;
    }
    let mut client = point;
    unsafe {
        let _ = ScreenToClient(tree, &mut client);
    }
    let mut hit = TVHITTESTINFO {
        pt: client,
        ..Default::default()
    };
    unsafe {
        windows::Win32::UI::WindowsAndMessaging::SendMessageW(
            tree,
            TVM_HITTEST,
            Some(WPARAM(0)),
            Some(LPARAM(&mut hit as *mut _ as isize)),
        );
    }
    if !hit.flags.contains(TVHT_ONITEM) || hit.hItem.0 == 0 {
        return;
    }
    // Select the right-clicked node so every context action (child page, home page, delete,
    // move) targets it. Suppress the selection notification so this does not also open the page.
    with_state_mut(|s| s.suppress_selection = true);
    unsafe {
        windows::Win32::UI::WindowsAndMessaging::SendMessageW(
            tree,
            TVM_SELECTITEM,
            Some(WPARAM(TVGN_CARET as usize)),
            Some(LPARAM(hit.hItem.0)),
        );
    }
    with_state_mut(|s| s.suppress_selection = false);
    let menu = with_state(|s| s.context_menu).unwrap_or_default();
    let selected = unsafe {
        TrackPopupMenu(
            menu,
            TPM_LEFTALIGN | TPM_RIGHTBUTTON | TPM_RETURNCMD,
            point.x,
            point.y,
            None,
            tree,
            None,
        )
    };
    if selected.0 > 0 {
        super::action_from_menu(selected.0 as u16);
    }
}

unsafe fn begin_drag(tree: HWND, id: i64) {
    let handle = with_state(|s| s.tree_items.get(&id).copied()).flatten();
    let Some(handle) = handle else {
        return;
    };
    let image = unsafe {
        windows::Win32::UI::WindowsAndMessaging::SendMessageW(
            tree,
            TVM_CREATEDRAGIMAGE,
            Some(WPARAM(0)),
            Some(LPARAM(handle.0)),
        )
    };
    let image = HIMAGELIST(image.0);
    if image.0 == 0 {
        return;
    }
    let main = with_state(|s| s.hwnd).unwrap_or_default();
    unsafe {
        let _ = ImageList_BeginDrag(image, 0, 0, 0);
        let _ = ImageList_DragEnter(tree, 0, 0);
        SetCapture(main);
    }
    with_state_mut(|s| {
        s.drag_source = Some(id);
        s.drag_image = Some(image);
    });
}

/// Handle mouse movement while a tree item is being dragged. `client` is main-window client.
pub unsafe fn drag_move(client: POINT) {
    let tree = with_state(|s| s.tree).unwrap_or_default();
    if !with_state(|s| s.drag_source.is_some()).unwrap_or(false) {
        return;
    }
    let mut tree_point = client;
    unsafe {
        let _ = ScreenToClient(tree, &mut tree_point);
    }
    let _ = unsafe { ImageList_DragMove(tree_point.x, tree_point.y) };
}

pub unsafe fn drag_finish(tree: HWND, client: POINT) {
    let source = with_state(|s| s.drag_source).flatten();
    let image = with_state(|s| s.drag_image).flatten();
    with_state_mut(|s| {
        s.drag_source = None;
        s.drag_image = None;
    });
    unsafe {
        let _ = ImageList_EndDrag();
        let _ = ImageList_DragLeave(tree);
        let _ = ReleaseCapture();
        if let Some(image) = image {
            let _ = ImageList_Destroy(Some(image));
        }
    }
    let Some(source) = source else {
        return;
    };
    let mut point = client;
    unsafe {
        let _ = ScreenToClient(tree, &mut point);
    }
    let mut hit = TVHITTESTINFO {
        pt: point,
        ..Default::default()
    };
    unsafe {
        windows::Win32::UI::WindowsAndMessaging::SendMessageW(
            tree,
            TVM_HITTEST,
            Some(WPARAM(0)),
            Some(LPARAM(&mut hit as *mut _ as isize)),
        );
    }
    if !hit.flags.contains(TVHT_ONITEM) || hit.hItem.0 == 0 {
        return;
    }
    let Some(target) = item_id(tree, hit.hItem) else {
        return;
    };
    if target == source {
        return;
    }
    let target_group = is_group(target);
    let mut rect = RECT {
        left: hit.hItem.0 as i32,
        ..Default::default()
    };
    unsafe {
        windows::Win32::UI::WindowsAndMessaging::SendMessageW(
            tree,
            windows::Win32::UI::Controls::TVM_GETITEMRECT,
            Some(WPARAM(1)),
            Some(LPARAM(&mut rect as *mut _ as isize)),
        );
    }
    let height = (rect.bottom - rect.top).max(1);
    let relative = ((point.y - rect.top) as f64 / height as f64).clamp(0.0, 1.0);
    let inside = target_group && relative > 0.25 && relative < 0.75;
    let (to_dir_id, target_id, position) = if inside {
        (Some(target), None, "inside".to_string())
    } else if relative <= 0.5 {
        let parent = with_state(|s| s.nodes.get(&target).and_then(|n| n.parent)).flatten();
        (parent, Some(target), "before".to_string())
    } else {
        let parent = with_state(|s| s.nodes.get(&target).and_then(|n| n.parent)).flatten();
        (parent, Some(target), "after".to_string())
    };
    let command = super::UiCommand::MoveNode(crate::dao::MoveRequest {
        from_id: source,
        to_dir_id,
        target_id,
        position: Some(position),
    });
    super::send_command(command);
}

unsafe fn open_selected_hit(row: Option<usize>) {
    let Some(row) = row else {
        return;
    };
    let hit = with_state(|s| s.hits.get(row).cloned()).flatten();
    let Some(hit) = hit else {
        return;
    };
    let id = with_state(|s| s.id_for_page_path(&hit.rel_path)).flatten();
    match id {
        Some(id) => super::open_page_or_confirm(id, Some(hit.start_line.max(1) as u32)),
        None => {
            super::show_status("命中页面不在当前目录树中，请刷新目录", true);
        }
    }
}

#[allow(dead_code)]
fn _unused(_: PCWSTR, _: HWND) {
    let _ = w!("");
}
