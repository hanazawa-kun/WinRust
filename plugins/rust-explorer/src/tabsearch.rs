//! Tab search (Ctrl+P): type to filter the open tabs by any part of their full path, Enter or a click switches,
//! Ctrl+W or a middle click closes a tab, Esc leaves.
#![allow(unsafe_op_in_unsafe_fn)]
use super::{ST, address_text, label, ui, w};
use std::{cell::{Cell, RefCell}, path::PathBuf, ptr};
use windows_sys::Win32::{Foundation::*, Graphics::Gdi::*, System::LibraryLoader::GetModuleHandleW, UI::{Controls::*, Input::KeyboardAndMouse::{GetKeyState, SetFocus, VK_CONTROL}, WindowsAndMessaging::*}};

#[derive(Default)]
struct Popup { main: isize, edit: isize, list: isize, tabs: Vec<PathBuf>, active: usize, shown: Vec<usize> }

thread_local! {
    static P: RefCell<Popup> = RefCell::new(Popup::default());
    static WND: Cell<isize> = const { Cell::new(0) };
    static OLD: Cell<isize> = const { Cell::new(0) };
    static FONTS: Cell<(isize, isize)> = const { Cell::new((0, 0)) };
    static BRUSH: Cell<isize> = const { Cell::new(0) };
}

/// The tabs whose full path (or title) has every typed word, in tab order.
fn filter(tabs: &[(String, String)], q: &str) -> Vec<usize> {
    let terms: Vec<String> = q.split_whitespace().map(str::to_lowercase).collect();
    tabs.iter().enumerate().filter(|(_, (name, path))| {
        let hay = format!("{name}\n{path}").to_lowercase();
        terms.iter().all(|t| hay.contains(t))
    }).map(|(i, _)| i).collect()
}

pub unsafe fn open(main: HWND) {
    let old = WND.get();
    if old != 0 { DestroyWindow(old as HWND); }
    let inst = GetModuleHandleW(ptr::null());
    let cls = w("RxTabSearch");
    // registering again just fails
    RegisterClassW(&WNDCLASSW { lpfnWndProc: Some(proc), hInstance: inst, lpszClassName: cls.as_ptr(), hCursor: LoadCursorW(0 as _, IDC_ARROW), ..std::mem::zeroed() });
    let mut r: RECT = std::mem::zeroed();
    GetClientRect(main, &mut r);
    let mut at = POINT { x: 0, y: 0 };
    ClientToScreen(main, &mut at);
    let wd = ui::sc(720).min(r.right - ui::sc(24)).max(ui::sc(320));
    let ht = (ui::sc(46) * 9 + ui::sc(48)).min(r.bottom - ui::sc(60)).max(ui::sc(200));
    let h = CreateWindowExW(WS_EX_TOOLWINDOW, cls.as_ptr(), ptr::null(), WS_POPUP | WS_BORDER | WS_CLIPCHILDREN, at.x + (r.right - wd) / 2, at.y + ui::sc(44), wd, ht, main, 0 as _, inst, ptr::null());
    if h.is_null() { return; }
    WND.set(h as isize);
    let mut c: RECT = std::mem::zeroed();
    GetClientRect(h, &mut c);
    let edit = CreateWindowExW(0, w("EDIT").as_ptr(), ptr::null(), WS_CHILD | WS_VISIBLE | ES_AUTOHSCROLL as u32, ui::sc(14), ui::sc(12), c.right - ui::sc(28), ui::sc(22), h, 0 as _, inst, ptr::null());
    let style = WS_CHILD | WS_VISIBLE | WS_VSCROLL | (LBS_OWNERDRAWFIXED | LBS_NODATA | LBS_NOTIFY | LBS_NOINTEGRALHEIGHT) as u32;
    let list = CreateWindowExW(0, w("LISTBOX").as_ptr(), ptr::null(), style, 0, ui::sc(46), c.right, c.bottom - ui::sc(46), h, 0 as _, inst, ptr::null());
    if FONTS.get().0 == 0 { FONTS.set((ui::font(14, 600, ui::ui_face()), ui::font(12, 400, ui::ui_face()))); }
    SendMessageW(edit, WM_SETFONT, FONTS.get().0 as usize, 1);
    let hint = w("Search open tabs (name or path) \u{2022} Enter: switch \u{2022} Ctrl+W: close");
    SendMessageW(edit, 0x1501, 1, hint.as_ptr() as isize); // EM_SETCUEBANNER
    SendMessageW(list, LB_SETITEMHEIGHT, 0, ui::sc(46) as isize);
    OLD.set(SetWindowLongPtrW(edit, GWLP_WNDPROC, edit_proc as *const () as isize));
    P.set(Popup { main: main as isize, edit: edit as isize, list: list as isize, ..Default::default() });
    refill(true);
    ShowWindow(h, SW_SHOW);
    SetFocus(edit);
}

/// Reads the tabs again and filters them by what is typed. `at_active` selects the shown tab.
unsafe fn refill(at_active: bool) {
    let (edit, list) = P.with_borrow(|p| (p.edit as HWND, p.list as HWND));
    let mut buf = [0u16; 512];
    let n = GetWindowTextW(edit, buf.as_mut_ptr(), buf.len() as i32) as usize;
    let q = String::from_utf16_lossy(&buf[..n]);
    let (tabs, active) = ST.with_borrow(|st| (st.tabs.clone(), st.active));
    let texts: Vec<(String, String)> = tabs.iter().map(|p| (label(p), address_text(p))).collect();
    let shown = filter(&texts, &q);
    let count = shown.len();
    let sel = if at_active { shown.iter().position(|&i| i == active).unwrap_or(0) } else { SendMessageW(list, LB_GETCURSEL, 0, 0).max(0) as usize };
    P.with_borrow_mut(|p| { p.tabs = tabs; p.active = active; p.shown = shown; });
    SendMessageW(list, LB_SETCOUNT, count, 0);
    if count > 0 { SendMessageW(list, LB_SETCURSEL, sel.min(count - 1), 0); }
    InvalidateRect(list, ptr::null(), 1);
}

/// The tab behind row `row` of the list.
fn tab_of(row: isize) -> Option<usize> { usize::try_from(row).ok().and_then(|r| P.with_borrow(|p| p.shown.get(r).copied())) }

unsafe fn choose() {
    let (main, list) = P.with_borrow(|p| (p.main as HWND, p.list as HWND));
    let Some(i) = tab_of(SendMessageW(list, LB_GETCURSEL, 0, 0)) else { return };
    close();
    SetForegroundWindow(main);
    PostMessageW(main, ui::WM_UI, 1, i as isize);
}

unsafe fn close_tab(row: isize) {
    let main = P.with_borrow(|p| p.main as HWND);
    let Some(i) = tab_of(row) else { return };
    if P.with_borrow(|p| p.tabs.len()) < 2 { return; }
    SendMessageW(main, ui::WM_UI, 2, i as isize);
    refill(false);
}

unsafe fn close() {
    let h = WND.replace(0);
    if h != 0 { DestroyWindow(h as HWND); }
}

unsafe extern "system" fn edit_proc(h: HWND, m: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let list = P.with_borrow(|p| p.list as HWND);
    if m == WM_KEYDOWN {
        let count = SendMessageW(list, LB_GETCOUNT, 0, 0);
        let cur = SendMessageW(list, LB_GETCURSEL, 0, 0);
        let to = match wp { 0x26 => Some(cur - 1), 0x28 => Some(cur + 1), 0x21 => Some(cur - 8), 0x22 => Some(cur + 8), _ => None };
        if let Some(to) = to {
            if count > 0 { SendMessageW(list, LB_SETCURSEL, to.clamp(0, count - 1) as usize, 0); }
            return 0;
        }
        match wp {
            13 => { choose(); return 0; }
            27 => { close(); return 0; }
            0x57 if GetKeyState(VK_CONTROL as i32) < 0 => { close_tab(cur); return 0; }
            _ => {}
        }
    }
    if m == WM_CHAR && matches!(wp, 13 | 27 | 23) { return 0; } // no beep
    CallWindowProcW(std::mem::transmute::<isize, WNDPROC>(OLD.get()), h, m, wp, lp)
}

unsafe extern "system" fn proc(h: HWND, m: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match m {
        WM_ACTIVATE if wp & 0xFFFF == WA_INACTIVE as usize => { PostMessageW(h, WM_CLOSE, 0, 0); 0 }
        WM_CLOSE => { if WND.get() == h as isize { WND.set(0); } DestroyWindow(h); 0 }
        WM_COMMAND if (wp >> 16) as u32 == EN_CHANGE && lp == P.with_borrow(|p| p.edit) => { refill(false); 0 }
        WM_COMMAND if (wp >> 16) as u32 == LBN_SELCHANGE && lp == P.with_borrow(|p| p.list) => { choose(); 0 }
        WM_PARENTNOTIFY if (wp & 0xFFFF) as u32 == WM_MBUTTONDOWN => {
            let list = P.with_borrow(|p| p.list as HWND);
            let mut pt: POINT = std::mem::zeroed();
            GetCursorPos(&mut pt);
            ScreenToClient(list, &mut pt);
            let r = SendMessageW(list, LB_ITEMFROMPOINT, 0, ((pt.y as u32) << 16 | (pt.x as u32 & 0xFFFF)) as isize);
            if (r >> 16) == 0 { close_tab(r & 0xFFFF); }
            0
        }
        WM_CTLCOLOREDIT | WM_CTLCOLORLISTBOX => {
            let dc = wp as HDC;
            SetTextColor(dc, ui::pal().text);
            SetBkColor(dc, ui::pal().bg);
            if BRUSH.get() != 0 { DeleteObject(BRUSH.get() as _); } // the theme may have changed
            BRUSH.set(CreateSolidBrush(ui::pal().bg) as isize);
            BRUSH.get()
        }
        WM_ERASEBKGND => {
            let mut r: RECT = std::mem::zeroed();
            GetClientRect(h, &mut r);
            ui::fill(wp as HDC, r, ui::pal().bg, 0);
            1
        }
        WM_DRAWITEM => {
            let d = &*(lp as *const DRAWITEMSTRUCT);
            let Some(i) = tab_of(d.itemID as i32 as isize) else { return 1 };
            let Some((path, active)) = P.with_borrow(|p| p.tabs.get(i).cloned().map(|t| (t, i == p.active))) else { return 1 };
            let (r, pal, dc) = (d.rcItem, ui::pal(), d.hDC);
            ui::fill(dc, r, pal.bg, 0);
            if d.itemState & ODS_SELECTED != 0 { ui::fill(dc, RECT { left: r.left + ui::sc(6), top: r.top + ui::sc(2), right: r.right - ui::sc(6), bottom: r.bottom - ui::sc(2) }, pal.active, ui::sc(8)); }
            if active { ui::fill(dc, RECT { left: r.left + ui::sc(9), top: r.top + ui::sc(12), right: r.left + ui::sc(12), bottom: r.bottom - ui::sc(12) }, pal.accent, ui::sc(3)); }
            SetBkMode(dc, TRANSPARENT as i32);
            let old = SelectObject(dc, FONTS.get().0 as _);
            let line = |top: i32, bottom: i32| RECT { left: r.left + ui::sc(20), top: r.top + ui::sc(top), right: r.right - ui::sc(16), bottom: r.top + ui::sc(bottom) };
            ui::text(dc, &format!("{}  {}", i + 1, label(&path)), line(4, 24), pal.text, DT_LEFT);
            SelectObject(dc, FONTS.get().1 as _);
            ui::text(dc, &address_text(&path), line(23, 42), pal.dim, DT_LEFT);
            SelectObject(dc, old);
            1
        }
        _ => DefWindowProcW(h, m, wp, lp),
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn every_word_must_be_in_the_path() {
        let tabs = [("Downloads".into(), r"C:\Users\Kei\Downloads".into()), ("src".into(), r"D:\Github\WinRust\src".into())];
        assert_eq!(super::filter(&tabs, "git src"), vec![1]);
        assert_eq!(super::filter(&tabs, ""), vec![0, 1]);
        assert!(super::filter(&tabs, "kei src").is_empty());
    }
}
