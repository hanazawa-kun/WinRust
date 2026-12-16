//! topbar: window cards with live DWM previews: the Alt+Tab grid and the previews above an app button (#92).
//! (split out of main.rs; shares its items through `super::*`)
use super::*;
use windows_sys::Win32::{
    Foundation::SIZE,
    Graphics::Dwm::{DWM_THUMBNAIL_PROPERTIES, DWM_TNP_RECTDESTINATION, DWM_TNP_SOURCECLIENTAREAONLY, DWM_TNP_VISIBLE, DwmQueryThumbnailSourceSize, DwmRegisterThumbnail, DwmUnregisterThumbnail, DwmUpdateThumbnailProperties},
};

/// Card size and spacing before scaling (sc()).
pub(crate) const CARD_W: i32 = 220;
pub(crate) const CARD_H: i32 = 160;
pub(crate) const GAP: i32 = 10;
const TITLE: i32 = 28;

/// `n` cards of `cw` x `ch` in rows that fit `aw` x `ah`: the rows are balanced, a short last row is centered, and the
/// cards shrink (down to a third) when there are too many. Returns the card rects from (0,0) and the total width / height.
pub(crate) fn grid(n: usize, aw: i32, ah: i32, cw: i32, ch: i32, gap: i32) -> (Vec<RECT>, i32, i32) {
    if n == 0 {
        return (vec![], 0, 0);
    }
    let mut s = 1.0f32;
    let (w, h, rows, cols) = loop {
        let (w, h) = ((cw as f32 * s) as i32, (ch as f32 * s) as i32);
        let fit = ((aw + gap) / (w + gap)).max(1) as usize;
        let rows = n.div_ceil(fit);
        if rows as i32 * (h + gap) - gap <= ah || s < 0.35 {
            break (w, h, rows, n.div_ceil(rows));
        }
        s *= 0.9;
    };
    let (tw, th) = (cols as i32 * (w + gap) - gap, rows as i32 * (h + gap) - gap);
    let mut out = Vec::with_capacity(n);
    for r in 0..rows {
        let count = cols.min(n - r * cols);
        let x0 = (tw - (count as i32 * (w + gap) - gap)) / 2;
        for c in 0..count {
            let (x, y) = (x0 + c as i32 * (w + gap), r as i32 * (h + gap));
            out.push(RECT { left: x, top: y, right: x + w, bottom: y + h });
        }
    }
    (out, tw, th)
}

/// The little × in a card's top right corner.
pub(crate) fn close_rect(r: &RECT) -> RECT {
    let s = sc(TITLE) - sc(8);
    RECT { left: r.right - s - sc(4), top: r.top + sc(4), right: r.right - sc(4), bottom: r.top + sc(4) + s }
}

/// Where the preview goes inside a card: under the title row.
fn preview_area(r: &RECT) -> RECT {
    RECT { left: r.left + sc(8), top: r.top + sc(TITLE), right: r.right - sc(8), bottom: r.bottom - sc(8) }
}

pub(crate) fn card_at(rects: &[RECT], x: i32, y: i32) -> Option<usize> {
    rects.iter().position(|r| x >= r.left && x < r.right && y >= r.top && y < r.bottom)
}

thread_local! {
    // Each popup owns copies of its icons until it is relaid out or closed.
    static CARD_ICONS: RefCell<HashMap<usize, Vec<HICON>>> = RefCell::new(HashMap::new());
}

unsafe fn load_card_icon(w: HWND) -> HICON {
    let exe = exe_of(w);
    // Generic hosts represent many unrelated applications; preserve the window's icon.
    let shell_icon = if exe.is_empty() || is_host(&exe) { null_mut() } else { item_icon(&exe, sc(48)) };
    if !shell_icon.is_null() { return shell_icon; }
    let window_icon = icon_of(w);
    if window_icon.is_null() { null_mut() } else { CopyIcon(window_icon) }
}

pub(crate) struct Thumbnail {
    id: isize,
    destination: RECT,
}

fn fit_thumbnail(area: RECT, src: SIZE) -> Option<RECT> {
    let (w, h) = (area.right - area.left, area.bottom - area.top);
    if w <= 0 || h <= 0 || src.cx <= 0 || src.cy <= 0 { return None; }
    let k = (w as f32 / src.cx as f32).min(h as f32 / src.cy as f32).min(1.0);
    let (dw, dh) = (((src.cx as f32 * k) as i32).max(1), ((src.cy as f32 * k) as i32).max(1));
    let (x, y) = (area.left + (w - dw) / 2, area.top + (h - dh) / 2);
    Some(RECT { left: x, top: y, right: x + dw, bottom: y + dh })
}

/// DWM may draw a live or retained frame over a card. A successful registration alone does not mean a frame exists.
pub(crate) unsafe fn register(host: HWND, wins: &[HWND], rects: &[RECT]) -> Vec<Option<Thumbnail>> {
    let icons = wins.iter().map(|&w| load_card_icon(w)).collect();
    CARD_ICONS.with_borrow_mut(|all| { all.insert(host as usize, icons); });
    wins.iter().zip(rects).map(|(&w, r)| {
        let mut affinity = WDA_NONE;
        if GetWindowDisplayAffinity(w, &mut affinity) != 0 && affinity != WDA_NONE { return None; }
        let mut id = 0isize;
        if DwmRegisterThumbnail(host, w, &mut id) != 0 { return None; }
        let mut src = SIZE { cx: 0, cy: 0 };
        let destination = (DwmQueryThumbnailSourceSize(id, &mut src) >= 0).then(|| fit_thumbnail(preview_area(r), src)).flatten();
        let Some(destination) = destination else {
            DwmUnregisterThumbnail(id);
            return None;
        };
        let p = DWM_THUMBNAIL_PROPERTIES {
            dwFlags: DWM_TNP_RECTDESTINATION | DWM_TNP_VISIBLE | DWM_TNP_SOURCECLIENTAREAONLY,
            rcDestination: destination,
            rcSource: zeroed(),
            opacity: 255,
            fVisible: 1,
            fSourceClientAreaOnly: 0,
        };
        if DwmUpdateThumbnailProperties(id, &p) < 0 {
            DwmUnregisterThumbnail(id);
            None
        } else {
            Some(Thumbnail { id, destination })
        }
    }).collect()
}

pub(crate) unsafe fn unregister(host: HWND, ids: &mut Vec<Option<Thumbnail>>) {
    if let Some(icons) = CARD_ICONS.with_borrow_mut(|all| all.remove(&(host as usize))) {
        for icon in icons { if !icon.is_null() { DestroyIcon(icon); } }
    }
    ids.drain(..).flatten().for_each(|thumb| {
        DwmUnregisterThumbnail(thumb.id);
    });
}

/// Paints the cards (background, title row with icon and close box, big icon where DWM shows no preview) of `host`.
/// `sel` gets the accent ring; a separately hovered Alt+Tab card also shows its close box.
pub(crate) unsafe fn paint(host: HWND, wins: &[HWND], rects: &[RECT], ids: &[Option<Thumbnail>], sel: Option<usize>, hover: Option<usize>) {
    let mut ps: PAINTSTRUCT = zeroed();
    let dc = BeginPaint(host, &mut ps);
    let mut r: RECT = zeroed();
    GetClientRect(host, &mut r);
    let Some(frame) = preview_material::Frame::new(host, dc, r, opt(Opt::PreviewGlass) != 0) else {
        EndPaint(host, &ps);
        return;
    };
    let mem = frame.dc();
    fill(mem, r, pal().line, sc(18));
    fill(mem, RECT { left: 1, top: 1, right: r.right - 1, bottom: r.bottom - 1 }, pal().bg, sc(18));
    let f = CreateFontW(-sc(12), 0, 0, 0, 400, 0, 0, 0, 1, 0, 0, 5, 0, wide(ui_face()).as_ptr());
    let of = SelectObject(mem, f);
    SetBkMode(mem, TRANSPARENT as i32);
    for (k, (&w, c)) in wins.iter().zip(rects).enumerate() {
        let on = sel == Some(k);
        let pointed = hover == Some(k);
        let inner = RECT { left: c.left + sc(2), top: c.top + sc(2), right: c.right - sc(2), bottom: c.bottom - sc(2) };
        if on {
            fill(mem, *c, pal().accent, sc(12));
        } else if pointed {
            fill(mem, *c, mix(pal().hover, pal().text, 0.25), sc(12));
            frame.opaque(*c, sc(12));
        } else {
            frame.opaque(inner, sc(10));
        }
        fill(mem, inner, if on { pal().active } else { pal().hover }, sc(10));
        let ic = CARD_ICONS.with_borrow(|all| all.get(&(host as usize)).and_then(|icons| icons.get(k)).copied().unwrap_or(null_mut()));
        let ic = if ic.is_null() { LoadIconW(null_mut(), IDI_APPLICATION) } else { ic };
        let t = sc(TITLE);
        DrawIconEx(mem, c.left + sc(8), c.top + (t - sc(16)) / 2, ic, sc(16), sc(16), 0, null_mut(), DI_NORMAL);
        let mut b = [0u16; 256];
        let n = GetWindowTextW(w, b.as_mut_ptr(), 256).max(0) as usize;
        let x = close_rect(c);
        text(mem, &String::from_utf16_lossy(&b[..n]), RECT { left: c.left + sc(30), top: c.top, right: x.left - sc(4), bottom: c.top + t }, pal().text, 0);
        if on || pointed {
            text(mem, "\u{2715}", x, pal().text, DT_CENTER);
        }
        // Some windows register a thumbnail without supplying pixels. Paint the large icon anyway,
        // entirely under the destination so a frame, when available, covers it without a second icon showing.
        let a = ids.get(k).and_then(Option::as_ref).map_or_else(|| preview_area(c), |thumb| thumb.destination);
        let s = sc(48).min(a.right - a.left).min(a.bottom - a.top);
        if s > 0 {
            DrawIconEx(mem, (a.left + a.right - s) / 2, (a.top + a.bottom - s) / 2, ic, s, s, 0, null_mut(), DI_NORMAL);
        }
    }
    SelectObject(mem, of);
    DeleteObject(f);
    frame.present(dc);
    EndPaint(host, &ps);
}

// ---------- previews above an app button ----------

thread_local! {
    pub(crate) static PVWND: Cell<HWND> = const { Cell::new(null_mut()) };
    static PV: RefCell<(Vec<HWND>, Vec<RECT>, Vec<Option<Thumbnail>>, Option<usize>)> = const { RefCell::new((Vec::new(), Vec::new(), Vec::new(), None)) };
    static PV_BTN: Cell<i32> = const { Cell::new(NONE) };
    static PV_AWAY: Cell<u64> = const { Cell::new(0) };
}

/// How long the pointer rests on a preview card before that window is peeked at full size (ms). Moving between cards while
/// a peek is up follows at once.
const PEEK_DELAY_MS: u32 = 400;
/// The dark ground of the peek: the other windows are out of the way, the previewed one is shown on it.
pub(crate) const PEEK_GROUND: u32 = 0x0014_1414;

thread_local! {
    /// The peek window: a borderless, click-through popup over the monitor's work area that shows one window live at its real size.
    pub(crate) static PEEKWND: Cell<HWND> = const { Cell::new(null_mut()) };
    static PEEK_ID: Cell<isize> = const { Cell::new(0) }; // its DWM thumbnail, 0 = none
    static PEEK_FOR: Cell<HWND> = const { Cell::new(null_mut()) };
}

/// What the peek may cover: the monitor of the previews, minus the strip the bar occupies (the bar stays in view).
unsafe fn peek_area(pv: HWND) -> Option<RECT> {
    let mut mi: MONITORINFO = zeroed();
    mi.cbSize = size_of::<MONITORINFO>() as u32;
    if GetMonitorInfoW(MonitorFromWindow(pv, MONITOR_DEFAULTTONEAREST), &mut mi) == 0 { return None; }
    let mut a = mi.rcMonitor;
    let bar = BAR.load(Relaxed) as HWND;
    let mut b: RECT = zeroed();
    if !bar.is_null() && IsWindowVisible(bar) != 0 && GetWindowRect(bar, &mut b) != 0 && b.right > a.left && b.left < a.right && b.bottom > a.top && b.top < a.bottom {
        let (bw, bh) = (b.right - b.left, b.bottom - b.top);
        if bw >= bh {
            // along the top or the bottom edge
            if (b.top + b.bottom) / 2 > (a.top + a.bottom) / 2 { a.bottom = a.bottom.min(b.top); } else { a.top = a.top.max(b.bottom); }
        } else if (b.left + b.right) / 2 > (a.left + a.right) / 2 {
            a.right = a.right.min(b.left);
        } else {
            a.left = a.left.max(b.right);
        }
    }
    (a.right - a.left > 0 && a.bottom - a.top > 0).then_some(a)
}

/// Where the peeked window is drawn inside the peek (client coordinates of `area`'s size): at its real place on the screen
/// like Windows' peek does; a minimized window, or one that is not on this monitor, is centered instead, as large as it is.
fn peek_destination(area: RECT, window: Option<RECT>, src: SIZE) -> Option<RECT> {
    let local = RECT { left: 0, top: 0, right: area.right - area.left, bottom: area.bottom - area.top };
    if src.cx <= 0 || src.cy <= 0 { return None; }
    if let Some(wr) = window {
        let seen = wr.right > area.left && wr.left < area.right && wr.bottom > area.top && wr.top < area.bottom;
        if seen {
            let (x, y) = (wr.left - area.left, wr.top - area.top);
            return Some(RECT { left: x, top: y, right: x + src.cx, bottom: y + src.cy });
        }
    }
    fit_thumbnail(local, src)
}

/// Shows `target` at full size over the desktop, below the previews and the bar. Nothing happens when the option is off or the
/// window cannot be shown (DWM has no picture of it).
pub(crate) unsafe fn show_peek(pv: HWND, target: HWND) {
    let pk = PEEKWND.get();
    if pk.is_null() || opt(Opt::NoPeek) != 0 || IsWindow(target) == 0 { return; }
    if PEEK_FOR.get() == target && IsWindowVisible(pk) != 0 { return; }
    let Some(area) = peek_area(pv) else { return };
    drop_peek_thumbnail();
    let (w, h) = (area.right - area.left, area.bottom - area.top);
    // behind the previews: they stay in front of the peek and keep the pointer
    SetWindowPos(pk, pv, area.left, area.top, w, h, SWP_NOACTIVATE | SWP_SHOWWINDOW);
    let mut id = 0isize;
    if DwmRegisterThumbnail(pk, target, &mut id) != 0 { hide_peek(); return; }
    let mut src = SIZE { cx: 0, cy: 0 };
    let mut wr: RECT = zeroed();
    let rect = (IsIconic(target) == 0 && GetWindowRect(target, &mut wr) != 0).then_some(wr);
    let dest = (DwmQueryThumbnailSourceSize(id, &mut src) >= 0).then(|| peek_destination(area, rect, src)).flatten();
    let Some(dest) = dest else {
        DwmUnregisterThumbnail(id);
        hide_peek();
        return;
    };
    let p = DWM_THUMBNAIL_PROPERTIES {
        dwFlags: DWM_TNP_RECTDESTINATION | DWM_TNP_VISIBLE | DWM_TNP_SOURCECLIENTAREAONLY,
        rcDestination: dest,
        rcSource: zeroed(),
        opacity: 255,
        fVisible: 1,
        fSourceClientAreaOnly: 0,
    };
    if DwmUpdateThumbnailProperties(id, &p) < 0 {
        DwmUnregisterThumbnail(id);
        hide_peek();
        return;
    }
    PEEK_ID.set(id);
    PEEK_FOR.set(target);
    InvalidateRect(pk, null(), 1);
}

unsafe fn drop_peek_thumbnail() {
    let id = PEEK_ID.replace(0);
    if id != 0 { DwmUnregisterThumbnail(id); }
}

pub(crate) unsafe fn hide_peek() {
    let pk = PEEKWND.get();
    if pk.is_null() { return; }
    drop_peek_thumbnail();
    PEEK_FOR.set(null_mut());
    if IsWindowVisible(pk) != 0 { ShowWindow(pk, SW_HIDE); }
}

pub(crate) unsafe extern "system" fn peek_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_NCHITTEST => HTTRANSPARENT as isize, // the pointer belongs to what is under it
        WM_MOUSEACTIVATE => MA_NOACTIVATE as isize,
        _ => DefWindowProcW(hwnd, msg, wp, lp),
    }
}

/// The pointer moved onto card `k` of the previews (None = onto no card): a peek is up already, it follows at once; otherwise
/// the pointer has to rest for a moment first, so just passing over the cards does not flash windows.
unsafe fn peek_hover(pv: HWND, k: Option<usize>) {
    KillTimer(pv, 2);
    let Some(k) = k else { return hide_peek() };
    let Some(w) = PV.with_borrow(|p| p.0.get(k).copied()) else { return };
    let pk = PEEKWND.get();
    if !pk.is_null() && IsWindowVisible(pk) != 0 { show_peek(pv, w) } else { SetTimer(pv, 2, PEEK_DELAY_MS, None); }
}

/// Shows the windows of app button `btn` as live previews above it. False when it has no windows (the caller shows the tip).
pub(crate) unsafe fn show_preview(btn: i32, cx: i32) -> bool {
    let wins: Vec<HWND> = BTNS.with_borrow(|b| b.get(btn as usize).map(|b| b.wins.clone()).unwrap_or_default()).into_iter().filter(|&w| IsWindow(w) != 0).collect();
    let pv = PVWND.get();
    if wins.is_empty() || pv.is_null() || btn <= 0 {
        return false;
    }
    PV_BTN.set(btn);
    PV_AWAY.set(0);
    layout(pv, wins, cx);
    SetTimer(pv, 1, 150, None); // hides it once the pointer has left both the button and the previews
    true
}

unsafe fn layout(pv: HWND, wins: Vec<HWND>, cx: i32) {
    let pad = sc(GAP);
    let (scw, sch) = (GetSystemMetrics(SM_CXSCREEN), GetSystemMetrics(SM_CYSCREEN));
    let (mut rects, tw, th) = grid(wins.len(), scw - sc(16) - 2 * pad, sch / 2, sc(CARD_W), sc(CARD_H), sc(GAP));
    rects.iter_mut().for_each(|r| *r = RECT { left: r.left + pad, top: r.top + pad, right: r.right + pad, bottom: r.bottom + pad });
    let (w, h) = (tw + 2 * pad, th + 2 * pad);
    hide_peek(); // the cards are laid out again: nothing is hovered
    let old = PV.take();
    let mut ids = old.2;
    unregister(pv, &mut ids);
    SetWindowRgn(pv, CreateRoundRectRgn(0, 0, w + 1, h + 1, rr(18), rr(18)), 1);
    if vert() {
        let y = (cx - h / 2).min(sch - h - sc(4)).max(sc(4));
        SetWindowPos(pv, HWND_TOPMOST, side_x(w), y, w, h, SWP_NOACTIVATE | SWP_SHOWWINDOW);
    } else {
        let x = (cx - w / 2).min(scw - w - sc(4)).max(sc(4));
        SetWindowPos(pv, HWND_TOPMOST, x, if at_top() { bar_h() - bar_off() + sc(6) } else { bar_top() + bar_off() - h - sc(6) }, w, h, SWP_NOACTIVATE | SWP_SHOWWINDOW);
    }
    let ids = register(pv, &wins, &rects);
    PV.set((wins, rects, ids, None));
    InvalidateRect(pv, null(), 0);
}

pub(crate) unsafe fn hide_preview() {
    let pv = PVWND.get();
    if pv.is_null() || IsWindowVisible(pv) == 0 {
        return;
    }
    KillTimer(pv, 1);
    KillTimer(pv, 2);
    hide_peek();
    ShowWindow(pv, SW_HIDE);
    let (_, _, mut ids, _) = PV.take();
    unregister(pv, &mut ids);
    PV_BTN.set(NONE);
}

pub(crate) unsafe extern "system" fn pv_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let (x, y) = ((lp & 0xffff) as i16 as i32, (lp >> 16) as i16 as i32);
    match msg {
        WM_PAINT => PV.with_borrow(|(w, r, ids, sel)| paint(hwnd, w, r, ids, *sel, None)),
        WM_MOUSEACTIVATE => return MA_NOACTIVATE as isize,
        WM_MOUSEMOVE => {
            let k = PV.with_borrow(|p| card_at(&p.1, x, y));
            if PV.with_borrow_mut(|p| std::mem::replace(&mut p.3, k)) != k {
                InvalidateRect(hwnd, null(), 0);
                peek_hover(hwnd, k);
            }
        }
        WM_LBUTTONUP | WM_MBUTTONUP => {
            let Some((k, w, r)) = PV.with_borrow(|p| card_at(&p.1, x, y).map(|k| (k, p.0[k], p.1[k]))) else { return 0 };
            let c = close_rect(&r);
            if msg == WM_MBUTTONUP || (x >= c.left && x < c.right && y >= c.top && y < c.bottom) {
                PostMessageW(w, WM_CLOSE, 0, 0);
                let mut rest = PV.with_borrow(|p| p.0.clone());
                rest.remove(k);
                if rest.is_empty() {
                    hide_preview();
                } else {
                    let mut wr: RECT = zeroed();
                    GetWindowRect(hwnd, &mut wr);
                    layout(hwnd, rest, if vert() { (wr.top + wr.bottom) / 2 } else { (wr.left + wr.right) / 2 });
                }
            } else {
                hide_preview();
                bring(w);
            }
        }
        WM_TIMER if wp == 2 => {
            KillTimer(hwnd, 2);
            // the pointer rested on a card: that window comes up at full size
            if let Some(w) = PV.with_borrow(|p| p.3.and_then(|k| p.0.get(k).copied())) { show_peek(hwnd, w); }
        }
        WM_TIMER if wp == 1 => {
            let mut pt = POINT { x: 0, y: 0 };
            GetCursorPos(&mut pt);
            let mut wr: RECT = zeroed();
            GetWindowRect(hwnd, &mut wr);
            let inside = pt.x >= wr.left && pt.x < wr.right && pt.y >= wr.top && pt.y < wr.bottom;
            if !inside {
                KillTimer(hwnd, 2);
                hide_peek(); // off the cards (back on the button, or away): the windows are as they were
            }
            if inside || HOT.get() == PV_BTN.get() {
                PV_AWAY.set(0);
            } else if PV_AWAY.get() == 0 {
                PV_AWAY.set(now_ms());
            } else if now_ms().saturating_sub(PV_AWAY.get()) > 300 {
                hide_preview(); // a short grace period: the pointer crosses the gap between the button and the previews
            }
        }
        _ => return DefWindowProcW(hwnd, msg, wp, lp),
    }
    0
}

#[cfg(test)]
mod tests {
    use super::{RECT, SIZE, fit_thumbnail, grid};

    #[test]
    fn native_frame_is_centered_and_can_hide_the_icon_underneath() {
        let area = RECT { left: 10, top: 28, right: 210, bottom: 128 };
        let skinny = fit_thumbnail(area, SIZE { cx: 30, cy: 300 }).unwrap();
        assert_eq!((skinny.left, skinny.top, skinny.right, skinny.bottom), (105, 28, 115, 128));
        assert!(fit_thumbnail(area, SIZE { cx: 0, cy: 0 }).is_none());
        let small = fit_thumbnail(area, SIZE { cx: 20, cy: 20 }).unwrap();
        assert_eq!((small.left, small.top, small.right, small.bottom), (100, 68, 120, 88));
    }

    #[test]
    fn closing_a_popup_releases_its_icon_copies() {
        unsafe {
            use super::*;
            let host = 1usize as HWND;
            let icon = CopyIcon(LoadIconW(null_mut(), IDI_APPLICATION));
            assert!(!icon.is_null());
            CARD_ICONS.with_borrow_mut(|all| { all.insert(host as usize, vec![icon]); });
            unregister(host, &mut Vec::new());
            assert!(CARD_ICONS.with_borrow(|all| !all.contains_key(&(host as usize))));
            let mut info: ICONINFO = zeroed();
            assert_eq!(GetIconInfo(icon, &mut info), 0);
        }
    }

    #[test]
    fn grid_balances_rows_and_centers_the_last_one() {
        // 5 cards of 100 in 350 px: at most 3 fit per row -> 2 rows of 3 + 2, the 2 centered under the 3
        let (r, tw, th) = grid(5, 350, 1000, 100, 50, 10);
        assert_eq!((tw, th), (320, 110));
        assert_eq!(r[0].left, 0);
        assert_eq!(r[3].left, 55);
        assert_eq!(r[4].top, 60);
    }

    #[test]
    fn grid_shrinks_cards_when_they_do_not_fit() {
        let (r, _, th) = grid(40, 500, 200, 100, 50, 10);
        assert_eq!(r.len(), 40);
        assert!(th <= 200, "{th}");
        assert!(r[0].right < 100);
    }

    #[test]
    fn grid_of_nothing_is_empty() {
        assert_eq!(grid(0, 100, 100, 10, 10, 1).0.len(), 0);
    }
}
