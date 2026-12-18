// rust-explorer [path] [--new-window] — file manager window (Explorer replacement).
// Virtual list (LVS_OWNERDATA, only visible rows are asked for text/icon), system icons, tabs,
// IFileOperation (recycle bin / undo / elevation prompts), real shell context menu with submenus, OLE drag and drop.
// Keys: Enter open, Backspace up, F2 rename, Del recycle, Ctrl+C/X/V copy/cut/paste, Ctrl+N new folder,
// Ctrl+T new tab, Ctrl+W close tab/window, Ctrl+Tab switch tabs, Ctrl+M thumbnails, Ctrl+L/F4 address bar,
// Ctrl+F or "? terms" in the bar = instant search through the rs service, right click / Menu key = shell context menu.
// Look: topbar's palette, painted tabs / toolbar / address pill and status line (src/ui.rs), dark title bar and list.
// Clipboard is the system one (Ctrl+C/X/V interoperate with Explorer). Also: Alt+Left/Right back/forward, Alt+Up up,
// Alt+Enter properties, F5 refresh, Ctrl+H hidden files, click a column header to sort, right click on empty space = folder menu,
// middle click on a folder = open it in a new tab.
// shortcuts: std::fs listing (not FindFirstFileEx large fetch), icons are extension-based (exe/lnk/ico/url/scr
// per file) and synchronous (thumbnails: one background thread, 96px, no disk cache), internal copy/cut clipboard, silent rename errors,
// search blocks the UI while it waits for the service (no async), the service pipe is admin-only so run as admin,
// drops always land in the current folder (not on a folder row), tabs remember the folder, and each folder remembers what was selected in it and where the list was scrolled.
// upgrade: each of those one at a time; then register as the folder-open handler.
// rust-explorer --desktop  - the desktop for rs-shell: borderless bottom-most color-keyed window with the Desktop folders
//   (user + public) as big icons over the wallpaper it paints itself (without explorer nothing else does): reads the BMP
//   that rs-shell converts into %LOCALAPPDATA%\rs-shell\wallpaper.bmp, "fill" style, scaled once at start.
//   shortcuts: wallpaper is loaded once (changing it needs a restart), icon labels are always white, no background menu /
//   drag-to-position / auto-arrange, items from the public desktop can't be renamed.
#![windows_subsystem = "windows"]
use std::{cell::RefCell, env, fs, os::windows::fs::MetadataExt, path::{Path, PathBuf}, ptr, sync::atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed}};
use winrust_common::{t, tf, THIS_PC, is_this_pc_address};
use windows_sys::Win32::{Foundation::*, Graphics::Gdi::{GetStockObject, InvalidateRect, ScreenToClient}, System::LibraryLoader::GetModuleHandleW, UI::{Controls::*, HiDpi::GetDpiForWindow, Input::KeyboardAndMouse::{GetCapture, GetKeyState, IsWindowEnabled, ReleaseCapture, SetCapture, SetFocus, VK_CONTROL, VK_LWIN, VK_MENU, VK_RWIN, VK_SHIFT}, Shell::*, WindowsAndMessaging::*}};

mod zipx; // our own ZIP engine (deflate, inflate, container)
mod jobs; // our own copier, ZIP packer, ZIP/7z unpacker (background, progress in the status line)
mod shellwin; // registers the window as a shell window: "Show in folder" from other apps selects the file
mod menu; // the folder's own menu, painted in our colours
mod preview; // the picture next to the pointer over pictures and videos
mod power; // the desktop's Alt+F4: shut down, restart, sleep, sign out
mod ui; // the look: palette, painted tabs / toolbar / address pill / status line, dark theme
mod pins;
mod settings; // thumbnail size, label lines, row height, restore-last-session; the saved tabs
mod folder_view; // the sort order and view each folder was left in
mod finder; // search on background threads, scoped to the tab's folder by default
mod tabio; // export / import of the tab paths as plain text
mod tabsearch; // Ctrl+P: find a tab by its full path
mod folder_thumb; // a folder in the thumbnail view shows up to four pictures from inside it
mod recycle; // rust-explorer --bin: the Recycle Bin window (restore, delete, empty) without Explorer
mod desk_icons; // high-DPI shell icons (SHIL_EXTRALARGE / SHIL_JUMBO) and drag ghost bitmaps
mod desk_alpha; // unified 32-bit ARGB dirty-rect desktop compositor (live wallpapers + static)

static DESKTOP: AtomicBool = AtomicBool::new(false);
fn desk() -> bool { DESKTOP.load(Relaxed) }
const CLR_NONE: isize = 0xFFFF_FFFF; // list background / text background: let the parent's wallpaper show through
thread_local! { static WALL: std::cell::Cell<(isize, i32, i32)> = const { std::cell::Cell::new((0, 0, 0)) }; } // (HBITMAP, w, h)
/// The virtual screen (every monitor): x, y, width, height. The desktop window covers it so each monitor gets its wallpaper.
fn virt() -> (i32, i32, i32, i32) {
    unsafe { (GetSystemMetrics(SM_XVIRTUALSCREEN), GetSystemMetrics(SM_YVIRTUALSCREEN), GetSystemMetrics(SM_CXVIRTUALSCREEN), GetSystemMetrics(SM_CYVIRTUALSCREEN)) }
}
/// The desktop's icon list covers every monitor (#125); the icons then keep to the monitors' areas (desk::Grid).
fn place_desk_list(list: HWND) {
    let (.., vw, vh) = virt();
    unsafe { MoveWindow(list, 0, 0, vw, vh, 1) };
    desk::relayout(list); // the bar's strips or a monitor changed
}
/// Renders the wallpaper for the current monitor layout (at start and when monitors change), freeing the old one.
fn reload_wall() {
    let (vx, vy, cw, ch) = virt();
    let old = WALL.replace((wall::load(vx, vy, cw, ch), cw, ch)).0;
    if old != 0 { unsafe { windows_sys::Win32::Graphics::Gdi::DeleteObject(old as _) }; }
}
thread_local! {
    static WALL_STAMP: std::cell::RefCell<Option<(Option<PathBuf>, Option<std::time::SystemTime>)>> = const { std::cell::RefCell::new(None) };
}
/// Repaints the desktop when the wallpaper was changed (#188). Without explorer a change is not always announced, so the
/// desktop's 2 s timer asks too. The first call only remembers what is there.
fn follow_wallpaper(h: HWND) {
    let now = winrust_common::wallpaper::stamp();
    if WALL_STAMP.replace(Some(now.clone())).is_some_and(|old| old != now) {
        winrust_common::wallpaper::bmp(true);
        reload_wall();
        unsafe { InvalidateRect(h, ptr::null(), 1) };
        let list = ST.with_borrow(|st| st.list);
        unsafe { desk_alpha::invalidate_wallpaper(list); InvalidateRect(list, ptr::null(), 1); }
    }
}
/// Where the file manager window was when it last closed: %APPDATA%\rust-explorer\window.txt, `max|normal left top right bottom`
/// (the restored rectangle, so un-maximizing goes back to the size it had).
fn place_file() -> PathBuf {
    PathBuf::from(env::var_os("APPDATA").unwrap_or_default()).join(r"rust-explorer\window.txt")
}
fn parse_place(s: &str) -> Option<(bool, RECT)> {
    let mut it = s.split_whitespace();
    let max = match it.next()? { "max" => true, "normal" => false, _ => return None };
    let n: Vec<i32> = it.map(str::parse).collect::<Result<_, _>>().ok()?;
    let [left, top, right, bottom] = n[..] else { return None };
    (right - left >= 200 && bottom - top >= 150).then_some((max, RECT { left, top, right, bottom })) // junk or a collapsed window: default size
}
fn save_place(h: HWND) {
    let mut wp: WINDOWPLACEMENT = unsafe { std::mem::zeroed() };
    wp.length = size_of::<WINDOWPLACEMENT>() as u32;
    if unsafe { GetWindowPlacement(h, &mut wp) } == 0 { return; }
    let r = wp.rcNormalPosition;
    let f = place_file();
    let _ = fs::create_dir_all(f.parent().unwrap_or(&f));
    let _ = fs::write(f, format!("{} {} {} {} {}", if wp.showCmd == SW_SHOWMAXIMIZED as u32 { "max" } else { "normal" }, r.left, r.top, r.right, r.bottom));
}
/// The last sort order of older versions: %APPDATA%\rust-explorer\sort.txt, read once as the first default sort.
fn sort_file() -> PathBuf { place_file().with_file_name("sort.txt") }
fn parse_sort(s: &str) -> Option<(usize, bool)> {
    let (c, a) = s.trim().split_once(' ')?;
    let c: usize = c.parse().ok()?;
    (c <= 3).then_some((c, a == "1"))
}
/// The saved place, if it is still on a monitor (one may have been unplugged since).
fn saved_place() -> Option<(bool, RECT)> {
    use windows_sys::Win32::Graphics::Gdi::{MONITOR_DEFAULTTONULL, MonitorFromRect};
    let (max, r) = parse_place(&fs::read_to_string(place_file()).ok()?)?;
    (!unsafe { MonitorFromRect(&r, MONITOR_DEFAULTTONULL) }.is_null()).then_some((max, r))
}
/// The bar's actual edge wins over a stale work area left by its previous position.
fn bar_strips(side: winrust_common::style::Side, theme: winrust_common::style::Style, autohide: bool, b: RECT, sh: i32) -> (i32, i32) {
    use winrust_common::style::{Side, Style};
    if autohide || (theme == Style::Dock && side == Side::Bottom) { return (0, 0); }
    if side == Side::Top || (side == Side::Bottom && theme == Style::Tiling) {
        (b.bottom.max(0), 0)
    } else if side == Side::Bottom {
        (0, (sh - b.top).max(0))
    } else {
        (0, 0)
    }
}

/// What the bar reserves at the top and bottom of the screen.
fn work_strips() -> (i32, i32) {
    let mut r: RECT = unsafe { std::mem::zeroed() };
    if unsafe { SystemParametersInfoW(SPI_GETWORKAREA, 0, &mut r as *mut _ as *mut _, 0) } == 0 { return (0, 0); }
    let sh = unsafe { GetSystemMetrics(SM_CYSCREEN) };
    let fallback = (r.top.max(0), (sh - r.bottom).max(0));
    let bar = unsafe { FindWindowW(w("topbar").as_ptr(), ptr::null()) };
    if bar.is_null() { return fallback; }
    use winrust_common::style;
    let mut b: RECT = unsafe { std::mem::zeroed() };
    if unsafe { GetWindowRect(bar, &mut b) } == 0 { return fallback; }
    bar_strips(style::side(), style::style(), style::autohide(), b, sh)
}
/// What a side bar covers on the left and right (#295).
fn desk_sides() -> (i32, i32) {
    use winrust_common::style::{self, Side};
    let bar = unsafe { FindWindowW(w("topbar").as_ptr(), ptr::null()) };
    let mut b: RECT = unsafe { std::mem::zeroed() };
    if bar.is_null() || style::autohide() || unsafe { GetWindowRect(bar, &mut b) } == 0 { return (0, 0); }
    match style::side() {
        Side::Left => (b.right.max(0), 0),
        Side::Right => (0, (unsafe { GetSystemMetrics(SM_CXSCREEN) } - b.left).max(0)),
        _ => (0, 0),
    }
}
/// Margins of the desktop's icon list, from the bar's real size: its reserved strip (any height, top or bottom).
/// The dock style reserves nothing but floats over the bottom edge, so it gets a fixed gap while topbar runs.
fn desk_top() -> i32 { work_strips().0 + ui::sc(8) }
fn desk_bottom() -> i32 {
    let (top, reserved) = work_strips();
    if reserved > 0 { return reserved + ui::sc(4); }
    if top > 0 { return 0; } // a top bar leaves the bottom edge available for desktop icons
    let bar_up = unsafe { !FindWindowW(w("topbar").as_ptr(), ptr::null()).is_null() };
    if bar_up && winrust_common::style::style() == winrust_common::style::Style::Dock { ui::sc(52) } else { ui::sc(8) }
}
/// Edge of a thumbnail in px (View menu, Ctrl + wheel, Settings).
fn thumb() -> i32 { settings::thumb_size() }
const WM_THUMB: u32 = WM_APP + 2; // worker -> UI: wp = Box<ThumbDone>
/// What a thumbnail worker hands back. `bmp` is an HBITMAP the UI thread deletes (0: no picture could be made).
struct ThumbDone { era: u32, row: usize, path: PathBuf, time: u64, size: u64, edge: i32, bmp: isize }
static GEN: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0); // bumped on every new listing; stale thumbnails are dropped
thread_local! {
    /// Thumbnails already made: path -> (image-list index, write time, size). It outlives the folder, so coming back to a
    /// folder or a tab shows its pictures at once instead of asking the shell again.
    static THUMB_CACHE: RefCell<std::collections::HashMap<PathBuf, (i32, u64, u64)>> = RefCell::new(std::collections::HashMap::new());
    /// Where each folder was scrolled to when it was left (the top row of the details view).
    static TOPS: RefCell<Lru<usize>> = RefCell::new(Lru::new(400));
    static SELS: RefCell<Lru<SelMemo>> = RefCell::new(Lru::new(400)); // what each folder had selected when it was left
    /// Set by a tab switch for the `load` that follows: the folder is not "arrived at" from the one shown before (no Up
    /// inference), and the tab's own memory (`TAB_WANT`) wins over the memory of the folder, which other tabs share.
    static TAB_SWITCH: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static TAB_WANT: RefCell<Option<TabMem>> = const { RefCell::new(None) };
    /// The selection the next reload of the same folder must show (a renamed file: its new name), instead of the one it had.
    static PENDING_SEL: RefCell<Option<SelMemo>> = const { RefCell::new(None) };
    /// Set while the selection is being changed by our own code (or fixed): the change notifications are not answered again.
    static SEL_GUARD: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// The row that had the focus at the last change of a grouped list: tells which way a key moved over a heading.
    static LAST_FOCUS: std::cell::Cell<isize> = const { std::cell::Cell::new(-1) };
}
const WM_GO: u32 = WM_APP + 1; // address bar: Enter (wp 13) / Esc (wp 27)
static EDIT_OLD: std::sync::atomic::AtomicIsize = std::sync::atomic::AtomicIsize::new(0);
static LABEL_OLD: std::sync::atomic::AtomicIsize = std::sync::atomic::AtomicIsize::new(0); // the rename box (only one exists at a time)

/// The Recycle Bin's shell address: the name of its row on the desktop.
const BIN: &str = "::{645FF040-5081-101B-9F08-00AA002F954E}";
fn is_bin(p: &std::path::Path) -> bool { p.file_name().is_some_and(|n| n == BIN) }
/// Whether the bin holds anything: 0 not known yet, 1 empty, 2 full. Asked off the UI thread (a big bin is slow to count).
static BIN_FULL: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);
static BIN_ASKING: AtomicBool = AtomicBool::new(false);
thread_local! { static BIN_SHOWN: std::cell::Cell<u8> = const { std::cell::Cell::new(0) }; }
/// The desktop's 2 s timer: the bin icon turns empty / full when its contents change, whoever emptied or filled it.
fn follow_bin(list: HWND) {
    if !BIN_ASKING.swap(true, Relaxed) {
        std::thread::spawn(|| {
            use windows_sys::Win32::UI::Shell::{SHQUERYRBINFO, SHQueryRecycleBinW};
            let mut q = SHQUERYRBINFO { cbSize: size_of::<SHQUERYRBINFO>() as u32, i64Size: 0, i64NumItems: 0 };
            if unsafe { SHQueryRecycleBinW(ptr::null(), &mut q) } >= 0 { BIN_FULL.store(if q.i64NumItems > 0 { 2 } else { 1 }, Relaxed); }
            BIN_ASKING.store(false, Relaxed);
        });
    }
    let now = BIN_FULL.load(Relaxed);
    if now == 0 || BIN_SHOWN.replace(now) == now { return; }
    let i = ST.with_borrow_mut(|st| st.rows.iter_mut().position(|r| r.name == BIN).inspect(|&i| st.rows[i].icon = -1));
    if let Some(i) = i {
        put(list, LVM_REDRAWITEMS, i, i as isize);
        unsafe { desk_alpha::request_render(list) };
    }
}
/// What a folder had selected (names, in list order) and focused when it was left.
#[derive(Clone, Default, Debug, PartialEq)]
struct SelMemo { names: Vec<String>, focus: Option<String>, all: bool, at: Option<usize> } // all: every file row was selected (Ctrl+A): no names kept; at: row index of the focus (the neighbour is focused when the file is gone)

/// What one tab had in view when it was left: its folder, what was selected and focused there, the top row. Two tabs on the
/// same folder each keep their own.
#[derive(Clone, Debug)]
struct TabMem { dir: PathBuf, sel: SelMemo, top: usize }

/// One key per folder however it was typed: Windows paths ignore case, and "C:\\a\\" is "C:\\a".
fn mem_key(p: &Path) -> String { p.to_string_lossy().trim_end_matches('\\').to_lowercase() }
fn same_dir(a: &Path, b: &Path) -> bool { mem_key(a) == mem_key(b) }

/// A map that drops the entry used longest ago when it is full (a full memory used to be wiped whole, taking the folder
/// just left with it).
struct Lru<V> { map: std::collections::HashMap<String, (u64, V)>, tick: u64, cap: usize }
impl<V: Clone> Lru<V> {
    fn new(cap: usize) -> Self { Lru { map: Default::default(), tick: 0, cap } }
    fn get(&self, k: &str) -> Option<V> { self.map.get(k).map(|(_, v)| v.clone()) }
    fn put(&mut self, k: String, v: V) {
        self.tick += 1;
        self.map.insert(k, (self.tick, v));
        if self.map.len() > self.cap {
            if let Some(old) = self.map.iter().min_by_key(|(_, (t, _))| *t).map(|(k, _)| k.clone()) { self.map.remove(&old); }
        }
    }
    fn remove(&mut self, k: &str) { self.map.remove(k); }
}
struct Row { name: String, dir: bool, size: u64, time: u64, icon: i32, thumb: i32, hdr: bool } // time: FILETIME ticks; thumb: -2 not asked, -1 asked, >=0 image-list index

/// Back / forward trail of visited folders (one for the whole window, not per tab).
#[derive(Default)]
struct Hist { v: Vec<PathBuf>, pos: usize }
impl Hist {
    fn visit(&mut self, p: PathBuf) {
        if self.v.get(self.pos) == Some(&p) { return; }
        self.v.truncate(self.pos + usize::from(!self.v.is_empty())); // a new visit drops the forward trail
        self.v.push(p);
        self.pos = self.v.len() - 1;
    }
    fn back(&mut self) -> Option<PathBuf> { if self.pos > 0 { self.pos -= 1; Some(self.v[self.pos].clone()) } else { None } }
    fn forward(&mut self) -> Option<PathBuf> { if self.pos + 1 < self.v.len() { self.pos += 1; Some(self.v[self.pos].clone()) } else { None } }
}

struct State { list: HWND, tab: HWND, edit: HWND, dir: PathBuf, rows: Vec<Row>, thumbs: bool, himl: isize, tabs: Vec<PathBuf>, active: usize, hist: Hist, mem: Vec<Option<TabMem>> } // mem: one entry per tab, in step with `tabs`
thread_local! {
    static ST: RefCell<State> = RefCell::new(State { list: 0 as _, tab: 0 as _, edit: 0 as _, dir: PathBuf::new(), rows: vec![], thumbs: false, himl: 0, tabs: vec![], active: 0, hist: Hist { v: vec![], pos: 0 }, mem: vec![] });
}
static SORT_COL: AtomicUsize = AtomicUsize::new(0); // 0 name, 1 size, 2 modified
static SORT_ASC: AtomicBool = AtomicBool::new(true);
static NAV: AtomicBool = AtomicBool::new(false); // loading from the back / forward trail: do not record it again
const WM_NAV: u32 = WM_APP + 3; // wp: 1 back, 2 forward, 3 properties, 4 up (sent from the message loop for Alt+key)
const WM_DESKCHANGED: u32 = WM_APP + 9; // something appeared or vanished on the desktop
/// The desktop follows its folders without F5 (#286).
fn watch_desktop(hw: isize) {
    use windows_sys::Win32::Storage::FileSystem::*;
    use windows_sys::Win32::System::Threading::{INFINITE, WaitForSingleObject};
    for dir in sh::desktop_dirs() {
        std::thread::spawn(move || unsafe {
            let c = FindFirstChangeNotificationW(w(&dir.to_string_lossy()).as_ptr(), 0, FILE_NOTIFY_CHANGE_FILE_NAME | FILE_NOTIFY_CHANGE_DIR_NAME);
            if c == INVALID_HANDLE_VALUE { return; }
            while WaitForSingleObject(c, INFINITE) == 0 {
                PostMessageW(hw as HWND, WM_DESKCHANGED, 0, 0);
                if FindNextChangeNotification(c) == 0 { break; }
            }
        });
    }
}
const WM_DIRSIZE: u32 = WM_APP + 7; // folder-size worker -> UI: wp = Box<(era, folder name, bytes)> (#147)
const WM_SELECT: u32 = WM_APP + 8; // wp = Box<String>: the row to select once the window is up (started with /select)
const WM_TAB: u32 = WM_APP + 10; // wp = Box<String>: "folder\0file to select" from another rust-explorer that gave way to this window
const TAB_MAGIC: usize = 0x5258_5441; // WM_COPYDATA's dwData for it
const WM_FOUND: u32 = WM_APP + 11; // search threads -> UI: wp = Box<finder::Batch>
const WM_JOB: u32 = WM_APP + 5; // jobs.rs worker finished: wp = Box<Option<String>> (the error, if any)

fn row(name: String, m: Option<&fs::Metadata>) -> Row {
    Row { name, dir: m.is_some_and(|m| m.is_dir()), size: m.map_or(0, |m| m.len()), time: m.map_or(0, |m| m.last_write_time()), icon: -1, thumb: -2, hdr: false }
}

/// Names in natural order, the way Explorer lists them: a run of digits counts by its value, so "file2" comes before
/// "file10" (plain text order puts "file10" first). Letters compare without case; "a1" and "a01" are equal in value and the
/// shorter spelling goes first, so the order is still total and stable. Callers pass names already lowercased.
fn natural_cmp(a: &str, b: &str) -> std::cmp::Ordering {
    use std::cmp::Ordering::{Equal, Greater, Less};
    fn digits(it: &mut std::iter::Peekable<std::str::Chars>) -> String {
        let mut run = String::new();
        while let Some(&c) = it.peek() { if c.is_ascii_digit() { run.push(c); it.next(); } else { break; } }
        run
    }
    let (mut x, mut y) = (a.chars().peekable(), b.chars().peekable());
    loop {
        match (x.peek().copied(), y.peek().copied()) {
            (None, None) => return Equal,
            (None, Some(_)) => return Less,
            (Some(_), None) => return Greater,
            (Some(p), Some(q)) if p.is_ascii_digit() && q.is_ascii_digit() => {
                let (da, db) = (digits(&mut x), digits(&mut y));
                let (ta, tb) = (da.trim_start_matches('0'), db.trim_start_matches('0'));
                // more digits = bigger number (no leading zeros left), then digit by digit
                let o = ta.len().cmp(&tb.len()).then_with(|| ta.cmp(tb)).then_with(|| da.len().cmp(&db.len()));
                if o != Equal { return o; }
            }
            (Some(p), Some(q)) => {
                if p != q { return p.cmp(&q); }
                x.next();
                y.next();
            }
        }
    }
}

/// Folders first (unless "Folders first" is off in the folder's menu, #162); inside each group by the column (0 name, 1 size, 2 modified), ties by name.
/// Names sort naturally (file2 before file10) unless that is switched off in the Sort menu.
fn sort_rows(rows: &mut [Row], col: usize, asc: bool) {
    let key = |r: &Row| r.name.rsplit('\\').next().unwrap_or("").to_lowercase();
    let natural = settings::natural_sort();
    let by_name = |a: &str, b: &str| if natural { natural_cmp(a, b) } else { a.cmp(b) };
    let mixed = !desk() && mixed_marker().exists();
    rows.sort_by(|a, b| {
        let (ka, kb) = (key(a), key(b));
        let o = match col { 1 => a.time.cmp(&b.time), 2 => type_text(&a.name, a.dir).cmp(&type_text(&b.name, b.dir)), 3 => a.size.cmp(&b.size), _ => by_name(&ka, &kb) };
        let dirs = if mixed { std::cmp::Ordering::Equal } else { (!a.dir).cmp(&!b.dir) };
        dirs.then(if asc { o } else { o.reverse() }).then_with(|| by_name(&ka, &kb))
    });
    // grouped by date: the groups are contiguous (the stable sort keeps the order above inside each one)
    if group_on() { bucket_refresh(); rows.sort_by_cached_key(|r| bucket(r.time)); }
}

// ---------- grouping by date ("Group by date" in the folder's menu): Today, Yesterday, Earlier this week, ... ----------

const DAY: i64 = 864_000_000_000; // FILETIME ticks per day
/// The date headings of "Group by date", in bucket order: shown above the rows of each group.
fn bucket_name(i: usize) -> &'static str {
    [
        t!("Сегодня", "Today", ja: "今日", pt: "Hoje", zh: "今天", es: "Hoy", de: "Heute", fr: "Aujourd’hui", tr: "Bugün", tw: "今天"),
        t!("Вчера", "Yesterday", ja: "昨日", pt: "Ontem", zh: "昨天", es: "Ayer", de: "Gestern", fr: "Hier", tr: "Dün", tw: "昨天"),
        t!("Ранее на этой неделе", "Earlier this week", ja: "今週", pt: "No início desta semana", zh: "本周早些时候", es: "Anteriormente esta semana", de: "Früher in dieser Woche", fr: "Plus tôt cette semaine", tr: "Bu hafta", tw: "本週較早"),
        t!("На прошлой неделе", "Last week", ja: "先週", pt: "Semana passada", zh: "上周", es: "La semana pasada", de: "Letzte Woche", fr: "La semaine dernière", tr: "Geçen hafta", tw: "上週"),
        t!("Ранее в этом месяце", "Earlier this month", ja: "今月", pt: "No início deste mês", zh: "本月早些时候", es: "Anteriormente este mes", de: "Früher in diesem Monat", fr: "Plus tôt ce mois-ci", tr: "Bu ay", tw: "本月較早"),
        t!("В прошлом месяце", "Last month", ja: "先月", pt: "Mês passado", zh: "上个月", es: "El mes pasado", de: "Letzter Monat", fr: "Le mois dernier", tr: "Geçen ay", tw: "上個月"),
        t!("Ранее в этом году", "Earlier this year", ja: "今年", pt: "No início deste ano", zh: "今年早些时候", es: "Anteriormente este año", de: "Früher in diesem Jahr", fr: "Plus tôt cette année", tr: "Bu yıl", tw: "今年較早"),
        t!("Давно", "A long time ago", ja: "ずっと前", pt: "Há muito tempo", zh: "很久以前", es: "Hace mucho tiempo", de: "Vor langer Zeit", fr: "Il y a longtemps", tr: "Uzun zaman önce", tw: "很久以前"),
    ][i]
}

thread_local! {
    static BCTX: std::cell::Cell<(i64, i64)> = const { std::cell::Cell::new((0, 0)) }; // (today's local day number, local - UTC in ticks)
}

/// The file is there = the option is on.
fn flip_marker(k: &Path) {
    if k.exists() { let _ = fs::remove_file(k); } else { if let Some(d) = k.parent() { let _ = fs::create_dir_all(d); } let _ = fs::write(k, "1"); }
}
/// One window, every folder a tab of it (#313).
fn single_marker() -> PathBuf { mixed_marker().with_file_name("single-window") }
fn mixed_marker() -> PathBuf { PathBuf::from(env::var_os("APPDATA").unwrap_or_default()).join("rust-explorer").join("folders-mixed") }
fn group_marker() -> PathBuf { PathBuf::from(env::var_os("APPDATA").unwrap_or_default()).join(r"rust-explorer\group-by-date") }
static THUMBS: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false); // thumbnail view: no headings
// tests list folders as they are: the "Group by date" of whoever runs them would add headings and reorder the rows
fn group_on() -> bool { !cfg!(test) && !desk() && !THUMBS.load(Relaxed) && group_marker().exists() }

/// Takes "now" and the time zone offset once, so bucket() is plain arithmetic while a folder is sorted and painted.
fn bucket_refresh() {
    use windows_sys::Win32::{Foundation::FILETIME, Storage::FileSystem::FileTimeToLocalFileTime};
    let now = (std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos() / 100) as i64) + 116_444_736_000_000_000;
    let (utc, mut local) = (FILETIME { dwLowDateTime: now as u32, dwHighDateTime: (now >> 32) as u32 }, FILETIME { dwLowDateTime: 0, dwHighDateTime: 0 });
    let off = if unsafe { FileTimeToLocalFileTime(&utc, &mut local) } != 0 { ((local.dwHighDateTime as i64) << 32 | local.dwLowDateTime as i64) - now } else { 0 };
    BCTX.set(((now + off) / DAY, off));
}

/// Index into BUCKETS of a FILETIME (UTC ticks).
fn bucket(time: u64) -> i32 {
    let (today, off) = BCTX.get();
    match today - (time as i64 + off) / DAY {
        i64::MIN..=0 => 0,
        1 => 1,
        2..=6 => 2,
        7..=13 => 3,
        14..=29 => 4,
        30..=59 => 5,
        60..=364 => 6,
        _ => 7,
    }
}

/// A heading row ("Today", ...) before the first row of each date group. Its name starts with '?', which no file can have.
fn add_headers(rows: &mut Vec<Row>) {
    if !group_on() { return; }
    bucket_refresh();
    let mut out = Vec::with_capacity(rows.len() + 8);
    let mut last = -1;
    for r in rows.drain(..) {
        let b = bucket(r.time);
        if b != last {
            last = b;
            out.push(Row { name: format!("?{}", bucket_name(b as usize)), dir: false, size: 0, time: 0, icon: -1, thumb: -1, hdr: true });
        }
        out.push(r);
    }
    *rows = out;
}

/// Explorer's "Type" column in short form: "File folder", "TXT file", "File".
fn type_text(name: &str, dir: bool) -> String {
    if dir { return t!("Папка с файлами", "File folder", ja: "ファイル フォルダー", pt: "Pasta de arquivos", zh: "文件夹", es: "Carpeta de archivos", de: "Dateiordner", fr: "Dossier", tr: "Dosya klasörü", tw: "檔案資料夾").into(); }
    let file = name.rsplit('\\').next().unwrap_or(name);
    match file.rsplit_once('.') { Some((stem, e)) if !stem.is_empty() && !e.is_empty() => tf!("Файл {}", "{} file", ja: "{} ファイル", pt: "Arquivo {}", zh: "{} 文件", es: "Archivo {}", de: "{}-Datei", fr: "{} fichier", tr: "{} dosyası", tw: "{} 檔案", e.to_uppercase()), _ => t!("Файл", "File", ja: "ファイル", pt: "Arquivo", zh: "文件", es: "Archivo", de: "Datei", fr: "Fichier", tr: "Dosya", tw: "檔案").into() }
}

/// Explorer shows file sizes in KB; the bigger ones read better in MB / GB.
fn size_text(b: u64) -> String {
    const MB: u64 = 1 << 20;
    if b < MB { format!("{} KB", b.div_ceil(1024)) } else if b < 1 << 30 { format!("{:.1} MB", b as f64 / MB as f64) } else { format!("{:.2} GB", b as f64 / (1u64 << 30) as f64) }
}

fn date_text(ft: u64) -> String {
    use windows_sys::Win32::{Foundation::{FILETIME, SYSTEMTIME}, System::Time::{FileTimeToSystemTime, SystemTimeToTzSpecificLocalTime}};
    if ft == 0 { return String::new(); }
    unsafe {
        let f = FILETIME { dwLowDateTime: ft as u32, dwHighDateTime: (ft >> 32) as u32 };
        let (mut u, mut l): (SYSTEMTIME, SYSTEMTIME) = (std::mem::zeroed(), std::mem::zeroed());
        if FileTimeToSystemTime(&f, &mut u) == 0 || SystemTimeToTzSpecificLocalTime(ptr::null(), &u, &mut l) == 0 { return String::new(); }
        format!("{:04}-{:02}-{:02} {:02}:{:02}", l.wYear, l.wMonth, l.wDay, l.wHour, l.wMinute)
    }
}

/// Our own tools installed by the launcher (photoview): the exe in Program Files, None when not installed.
fn tool(name: &str) -> Option<PathBuf> {
    let p = PathBuf::from(env::var_os("ProgramFiles")?).join(name).join(format!("{name}.exe"));
    p.is_file().then_some(p)
}

/// Same list as photoview's EXTS.
/// Windows' "single-click to open an item" folder option (#139): a click opens, a click on empty space goes up.
fn single_click() -> bool {
    let mut f: SHELLFLAGSTATE = unsafe { std::mem::zeroed() };
    unsafe { SHGetSettings(&mut f, SSF_DOUBLECLICKINWEBVIEW) };
    f._bitfield & 0x20 == 0 // fDoubleClickInWebView, the 6th flag
}

fn is_pic(p: &std::path::Path) -> bool {
    p.extension().and_then(|e| e.to_str()).is_some_and(|e| ["jpg", "jpeg", "jfif", "png", "bmp", "gif", "tif", "tiff", "webp", "heic", "avif"].contains(&e.to_ascii_lowercase().as_str()))
}

/// Did the user pick a program for this file type in Windows ("Open with" > "Always", or an app that made itself the
/// default for this user)? Then that program must win over rust-explorer's own viewers.
fn user_picked_app(ext: &str) -> bool {
    use windows_sys::Win32::System::Registry::{HKEY_CURRENT_USER, RRF_RT_REG_SZ, RegGetValueW};
    if ext.is_empty() || ext.len() > 32 || ext.contains(['\\', '/']) { return false; }
    let has = |sub: String, value: Option<&str>| -> bool {
        let (sub, val) = (w(&sub), value.map(w));
        let mut size = 0u32;
        // only the existence matters: a value that is there answers (the size of it comes back, the data is not asked for)
        unsafe { RegGetValueW(HKEY_CURRENT_USER, sub.as_ptr(), val.as_ref().map_or(ptr::null(), |v| v.as_ptr()), RRF_RT_REG_SZ, ptr::null_mut(), ptr::null_mut(), &mut size) == 0 }
    };
    has(format!(r"Software\Microsoft\Windows\CurrentVersion\Explorer\FileExts\.{ext}\UserChoice"), Some("ProgId"))
        || has(format!(r"Software\Classes\.{ext}"), None)
}

/// Does rust-explorer open this file itself (the photo viewer for pictures, a .zip as a folder) instead of the program
/// Windows has for it? Settings > "Open pictures and .zip with": Auto (the default) lets the program the user chose in
/// Windows win and uses the built-in viewer only when nothing was chosen; Windows default always hands it to Windows;
/// Built-in always uses ours.
fn open_builtin(p: &Path) -> bool {
    match settings::open_mode() {
        settings::OpenMode::System => false,
        settings::OpenMode::Builtin => true,
        settings::OpenMode::Auto => p.extension().and_then(|e| e.to_str()).is_none_or(|e| !user_picked_app(e)),
    }
}

fn properties(path: &PathBuf) {
    let (f, v) = (w(&path.to_string_lossy()), w("properties"));
    let mut sei: SHELLEXECUTEINFOW = unsafe { std::mem::zeroed() };
    sei.cbSize = size_of::<SHELLEXECUTEINFOW>() as u32;
    sei.fMask = 0x0C; // SEE_MASK_INVOKEIDLIST
    sei.lpVerb = v.as_ptr(); sei.lpFile = f.as_ptr(); sei.nShow = SW_SHOW;
    unsafe { ShellExecuteExW(&mut sei) };
}

/// New folder / new empty file with a free name ("New folder", "New folder (2)", ...); returns the name it got.
fn new_entry(dir: &PathBuf, base: &str, folder: bool) -> Option<String> {
    if zipx::split_zip(dir).is_some() { return None; }
    let (stem, ext) = match base.rsplit_once('.') { Some((s, e)) if !folder => (s.to_string(), format!(".{e}")), _ => (base.to_string(), String::new()) };
    let path = (1..).map(|n| dir.join(if n == 1 { base.to_string() } else { format!("{stem} ({n}){ext}") })).find(|p| !p.exists());
    let p = path?;
    if folder { fs::create_dir(&p) } else { fs::File::create(&p).map(drop) }.ok()?;
    p.file_name().map(|n| n.to_string_lossy().into_owned())
}

/// After the reload that shows it: selects the new entry `name` and opens the name box on it, as Explorer does.
fn rename_new(name: Option<String>) {
    let Some(name) = name else { return };
    select_row(&name);
    let (list, i) = ST.with_borrow(|st| (st.list, st.rows.iter().position(|r| r.name.eq_ignore_ascii_case(&name))));
    if let Some(i) = i { unsafe { SetFocus(list); } put(list, LVM_EDITLABELW, i, 0); }
}

/// Pastes what is on the system clipboard (files copied or cut here or in any other file manager).
/// Copies and moves to another drive run in our own copier (jobs.rs: parallel on SSDs, unbuffered for big files); moves on the
/// same drive (a rename), shell items, and folders that need elevation go through the shell.
fn paste(h: HWND, dir: &PathBuf) {
    if zipx::split_zip(dir).is_some() { return; } // an archive is read-only here
    // shortcut: "cut" on a phone pastes as a copy, the originals stay
    let Some((paths, cut)) = sh::clip_get() else { let _ = sh::paste_items(h, dir); return };
    // a name already in `dir` goes to the shell, which asks what to do with it; our copier would only rename (#433)
    let fast = jobs::can_fast_copy(&paths, dir) && !(cut && paths.iter().all(|p| jobs::same_volume(p, dir))) && !jobs::clashes(&paths, dir) && jobs::writable(dir);
    if fast && !jobs::busy() {
        jobs::copy(h as isize, paths, dir.clone(), cut);
    } else {
        let _ = sh::fileop(h, if cut { sh::Op::Move } else { sh::Op::Copy }, &paths, dir);
    }
    if cut { sh::clip_clear(); }
}

const MENU_ZIP: u32 = 0x9001;
const MENU_EXTRACT: u32 = 0x9002;
const MENU_PIN: u32 = 0x9003;
const MENU_RENAME: u32 = 0x9004;
const MENU_CMD: u32 = 0x9005;
const MENU_TERM: u32 = 0x9006;
const MENU_CODE: u32 = 0x9007;
const MENU_CMD_ADMIN: u32 = 0x9008;
const MENU_PS_ADMIN: u32 = 0x9009;
const MENU_NEWTAB: u32 = 0x900A; // "Open in New Tab", always the topmost entry of a folder's menu

/// True while the window shows the inside of a .zip: read-only, its rows are no files on disk.
fn in_zip() -> bool { zipx::split_zip(&cur_dir()).is_some() }

fn warn(h: HWND, text: &str) {
    unsafe { MessageBoxW(h, w(text).as_ptr(), w("WinRust Explorer").as_ptr(), MB_ICONWARNING) };
}

/// (archive, archive paths) when every one of `paths` is something inside one and the same .zip.
fn zip_names(paths: &[PathBuf]) -> Option<(PathBuf, Vec<String>)> {
    let mut arc = None;
    let mut names = vec![];
    for p in paths {
        let (a, inner) = zipx::split_zip(p).filter(|(_, i)| !i.is_empty())?;
        if arc.get_or_insert_with(|| a.clone()) != &a { return None; }
        names.push(inner);
    }
    Some((arc?, names))
}

/// Things from an archive as real files in a temp folder: the clipboard, drag and "open with" need files on disk. One path per name.
/// Folders of earlier days are cleaned up here.
fn materialize(arc: &Path, names: &[String]) -> Result<Vec<PathBuf>, String> {
    static N: AtomicUsize = AtomicUsize::new(0);
    let root = env::temp_dir().join("WinRust-zip");
    for e in fs::read_dir(&root).into_iter().flatten().flatten() {
        if e.metadata().and_then(|m| m.modified()).ok().and_then(|t| t.elapsed().ok()).is_some_and(|a| a > std::time::Duration::from_secs(86_400)) {
            let _ = fs::remove_dir_all(e.path());
        }
    }
    let out = root.join(format!("{}-{}", std::process::id(), N.fetch_add(1, Relaxed)));
    zipx::extract_some(arc, names, &out)?;
    Ok(names.iter().map(|n| out.join(n.rsplit('/').next().unwrap_or(n))).collect())
}

/// `paths` as files on disk: unchanged, or taken out of the archive they are in first.
fn real_paths(paths: &[PathBuf]) -> Result<Vec<PathBuf>, String> {
    match zip_names(paths) {
        Some((arc, names)) => materialize(&arc, &names),
        None => Ok(paths.to_vec()),
    }
}

/// Enter / double click on a row.
unsafe fn activate(h: HWND, p: PathBuf, is_dir: bool) {
    // a file inside a zip: a real copy in the temp folder first
    let p = match zip_names(std::slice::from_ref(&p)) {
        Some((arc, names)) if !is_dir => match materialize(&arc, &names) {
            Ok(mut v) => v.remove(0),
            Err(e) => return warn(h, &e),
        },
        _ => p,
    };
    if is_bin(&p) { let _ = std::process::Command::new(env::current_exe().unwrap_or_default()).arg("--bin").spawn(); }
    else if is_dir && desk() { let _ = std::process::Command::new(env::current_exe().unwrap_or_default()).arg(p).spawn(); }
    else if is_dir { load(h, p) }
    else if sh::is_portable(&p) { let _ = sh::open_portable(h, &p); } // a file on a phone: the shell copies it out and opens it
    else if p.extension().is_some_and(|e| e.eq_ignore_ascii_case("zip")) && p.is_file() && open_builtin(&p) { load(h, p) } // a zip opens like a folder (unless the user chose another program, see open_builtin); "Extract here" is in its menu
    else if let Some(exe) = tool("photoview").filter(|_| is_pic(&p) && open_builtin(&p)) { let _ = std::process::Command::new(exe).arg(&p).spawn(); }
    else {
        // like Explorer: the exe starts in its own folder (games look for files next to it)
        let dir = p.parent().map(|d| w(&d.to_string_lossy()));
        let before = sh::top_windows();
        unsafe { ShellExecuteW(h, ptr::null(), w(&p.to_string_lossy()).as_ptr(), ptr::null(), dir.as_ref().map_or(ptr::null(), |d| d.as_ptr()), SW_SHOWNORMAL) };
        // an unassociated file makes Windows show its "How do you want to open this file?" chooser, which lands partly off
        // screen without Explorer as the shell (#191): pull it back in, as the context menu's own dialogs already are
        sh::keep_on_screen(before);
    }
}

/// The menu for rows inside a zip. They are no shell items, so this is a small menu of our own.
fn zip_menu(h: HWND, paths: &[PathBuf]) {
    let id = unsafe {
        let m = CreatePopupMenu();
        let items = [
            (1usize, t!("Открыть", "Open", ja: "開く", pt: "Abrir", zh: "打开", es: "Abrir", de: "Öffnen", fr: "Ouvrir", tr: "Aç", tw: "開啟", ko: "열기")),
            (2, t!("Копировать", "Copy", ja: "コピー", pt: "Copiar", zh: "复制", es: "Copia", de: "Kopieren", fr: "Copie", tr: "Kopyala", tw: "複製")),
            (3, t!("Извлечь сюда", "Extract here", ja: "ここに展開", pt: "Extrair aqui", zh: "解压到此处", es: "Extraer aquí", de: "Hier entpacken", fr: "Extraire ici", tr: "Buraya çıkar", tw: "解壓縮至此處")),
        ];
        for (i, lbl) in items { AppendMenuW(m, MF_STRING, i, w(lbl).as_ptr()); }
        let mut pt: POINT = std::mem::zeroed();
        GetCursorPos(&mut pt);
        let id = TrackPopupMenu(m, TPM_RETURNCMD | TPM_RIGHTBUTTON, pt.x, pt.y, 0, h, ptr::null());
        DestroyMenu(m);
        id
    };
    let Some((arc, names)) = zip_names(paths) else { return };
    match id {
        1 => if let [p] = paths {
            let is_dir = ST.with_borrow(|st| st.rows.iter().any(|r| r.dir && st.dir.join(&r.name) == *p));
            unsafe { activate(h, p.clone(), is_dir) };
        },
        2 => match materialize(&arc, &names) {
            Ok(v) => { let _ = sh::clip_set(h, &v, false); }
            Err(e) => warn(h, &e),
        },
        3 => {
            // next to the archive, in a new folder named after it; no progress yet (shortcut: fire and forget)
            let (Some(parent), Some(stem)) = (arc.parent(), arc.file_stem()) else { return };
            let out = jobs::free_name(parent, &stem.to_string_lossy(), true);
            std::thread::spawn(move || _ = zipx::extract_some(&arc, &names, &out));
        }
        _ => {}
    }
}

/// Opens a command prompt in `dir`.
fn open_cmd(dir: &Path) {
    let comspec = env::var_os("COMSPEC").unwrap_or_else(|| "cmd.exe".into());
    let _ = std::process::Command::new(comspec).current_dir(dir).spawn();
}

/// A folder on disk a console can start in: not the Recycle Bin, a phone or the inside of an archive.
fn console_dir(dir: &Path) -> bool { dir.is_absolute() && dir.is_dir() && zipx::split_zip(dir).is_none() && !sh::is_portable(&dir.to_path_buf()) }

/// cmd's arguments to start in `dir`. Inside quotes only `%` still means something to cmd (file names cannot hold `"`):
/// each one goes outside the quotes as `^%`, so a folder named `%x%` is not expanded; /V:OFF keeps `!` plain.
fn cmd_args(dir: &str) -> String { format!("/V:OFF /k pushd \"{}\"", dir.replace('%', "\"^%\"")) }

/// PowerShell's command to go to `dir`: a single-quoted literal path, PowerShell's four single-quote characters doubled.
fn ps_cd(dir: &str) -> String {
    let q: String = dir.chars().flat_map(|c| if matches!(c, '\'' | '\u{2018}' | '\u{2019}' | '\u{201A}' | '\u{201B}') { vec![c, c] } else { vec![c] }).collect();
    format!("Set-Location -LiteralPath '{q}'")
}

/// cmd or Windows PowerShell as administrator in `dir` (UAC asks), by full path from System32. An elevated System32
/// program starts in System32 whatever folder is asked for, so the folder goes in its arguments.
fn open_admin(h: HWND, dir: &Path, ps: bool) {
    let mut sys = [0u16; 260];
    let n = unsafe { windows_sys::Win32::System::SystemInformation::GetSystemDirectoryW(sys.as_mut_ptr(), 260) } as usize;
    if n == 0 || n >= sys.len() { return; }
    let sys = PathBuf::from(String::from_utf16_lossy(&sys[..n]));
    let d = dir.to_string_lossy();
    let (exe, args) = if ps { (sys.join(r"WindowsPowerShell\v1.0\powershell.exe"), format!("-NoExit -Command \"{}\"", ps_cd(&d))) } else { (sys.join("cmd.exe"), cmd_args(&d)) };
    let (f, a, v, cwd) = (w(&exe.to_string_lossy()), w(&args), w("runas"), w(&d));
    let mut sei: SHELLEXECUTEINFOW = unsafe { std::mem::zeroed() };
    sei.cbSize = size_of::<SHELLEXECUTEINFOW>() as u32;
    sei.hwnd = h;
    sei.lpVerb = v.as_ptr(); sei.lpFile = f.as_ptr(); sei.lpParameters = a.as_ptr(); sei.lpDirectory = cwd.as_ptr(); sei.nShow = SW_SHOWNORMAL;
    unsafe { ShellExecuteExW(&mut sei) }; // "No" in the prompt: nothing opens, nothing to report
}

fn cmd_admin_label() -> &'static str { t!("Открыть cmd от имени администратора", "Open cmd as administrator", ja: "管理者としてコマンド プロンプトを開く", pt: "Abrir cmd como administrador", zh: "以管理员身份打开命令提示符", es: "Abrir cmd como administrador", de: "cmd als Administrator öffnen", fr: "Ouvrir l’invite de commandes en tant qu’administrateur", tr: "cmd'yi yönetici olarak aç", tw: "以系統管理員身分開啟命令提示字元") }
fn ps_admin_label() -> &'static str { t!("Открыть PowerShell от имени администратора", "Open PowerShell as administrator", ja: "管理者として PowerShell を開く", pt: "Abrir PowerShell como administrador", zh: "以管理员身份打开 PowerShell", es: "Abrir PowerShell como administrador", de: "PowerShell als Administrator öffnen", fr: "Ouvrir PowerShell en tant qu’administrateur", tr: "PowerShell'i yönetici olarak aç", tw: "以系統管理員身分開啟 PowerShell") }

fn wt() -> Option<PathBuf> {
    Some(PathBuf::from(env::var_os("LOCALAPPDATA")?).join(r"Microsoft\WindowsApps\wt.exe")).filter(|p| p.symlink_metadata().is_ok()) // an app alias: is_file() is false for it
}

/// Visual Studio Code, installed for this user or for everybody.
fn code() -> Option<PathBuf> {
    [("LOCALAPPDATA", r"Programs\Microsoft VS Code\Code.exe"), ("ProgramFiles", r"Microsoft VS Code\Code.exe")]
        .into_iter()
        .find_map(|(v, sub)| Some(PathBuf::from(env::var_os(v)?).join(sub)).filter(|p| p.is_file()))
}

fn term_label() -> &'static str { t!("Открыть в Терминале", "Open in Terminal", ja: "ターミナルで開く", pt: "Abrir no Terminal", zh: "在终端中打开", es: "Abrir en Terminal", de: "In Terminal öffnen", fr: "Ouvrir dans le terminal", tr: "Terminal'de aç", tw: "在終端機中開啟") }
fn code_label() -> &'static str { t!("Открыть в VS Code", "Open in VS Code", ja: "VS Code で開く", pt: "Abrir no VS Code", zh: "在 VS Code 中打开", es: "Abrir en VS Code", de: "In VS Code öffnen", fr: "Ouvrir dans VS Code", tr: "VS Code'da aç", tw: "在 VS Code 中開啟") }

fn open_term(dir: &Path) {
    // "-d ." and not the path: wt reads a ";" in it as the next command
    if let Some(exe) = wt() { let _ = std::process::Command::new(exe).args(["-d", "."]).current_dir(dir).spawn(); }
}

fn open_code(what: &Path) {
    if let Some(exe) = code() { let _ = std::process::Command::new(exe).arg(what).spawn(); }
}

/// The shell menu for the selection, with our "Compress to ZIP" / "Extract here" on top.
fn item_menu(h: HWND, dir: &Path, paths: &[PathBuf], at: Option<POINT>) {
    if zipx::split_zip(dir).is_some() { return zip_menu(h, paths); }
    let mut extra = vec![
        (MENU_CMD, t!("Открыть командную строку здесь", "Open cmd here", ja: "ここでコマンド プロンプトを開く", pt: "Abrir cmd aqui", zh: "在此处打开命令提示符", es: "Abrir cmd aquí", de: "Eingabeaufforderung hier öffnen", fr: "Ouvrir l’invite de commandes ici", tr: "cmd'yi burada aç", tw: "在此處開啟命令提示字元")),
        (MENU_ZIP, t!("Сжать в ZIP", "Compress to ZIP", ja: "ZIP に圧縮", pt: "Compactar em ZIP", zh: "压缩为 ZIP", es: "Comprimir en ZIP", de: "In ZIP-Datei komprimieren", fr: "Compresser en ZIP", tr: "ZIP olarak sıkıştır", tw: "壓縮為 ZIP")),
    ];
    if code().is_some() && paths.len() == 1 { extra.insert(1, (MENU_CODE, code_label())); }
    if wt().is_some() { extra.insert(1, (MENU_TERM, term_label())); }
    let here = match paths { [p] if p.is_dir() => p.as_path(), _ => dir };
    if console_dir(here) { extra.splice(1..1, [(MENU_CMD_ADMIN, cmd_admin_label()), (MENU_PS_ADMIN, ps_admin_label())]); }
    if paths.iter().all(|p| p.is_file() && jobs::is_archive(p)) {
        extra.insert(0, (MENU_EXTRACT, t!("Извлечь сюда", "Extract here", ja: "ここに展開", pt: "Extrair aqui", zh: "解压到此处", es: "Extraer aquí", de: "Hier entpacken", fr: "Extraire ici", tr: "Buraya çıkar", tw: "解壓縮至此處")));
    }
    // the shell menu has no Rename here (it needs the shell's own folder view to answer it): the same edit box as F2
    if paths.len() == 1 { extra.push((MENU_RENAME, t!("Переименовать", "Rename", ja: "名前の変更", pt: "Renomear", zh: "重命名", es: "Cambiar nombre", de: "Umbenennen", fr: "Renommer", tr: "Yeniden adlandır", tw: "重新命名", ko: "이름 바꾸기"))); }
    let pin = match paths { [path] => ui::pin_action(path), _ => None };
    if let Some(action) = pin { extra.push((MENU_PIN, action.label())); }
    let folders: Vec<PathBuf> = if desk() { vec![] } else { paths.iter().filter(|p| p.is_dir()).cloned().collect() };
    let newtab = (!folders.is_empty() && folders.len() == paths.len()).then(|| (MENU_NEWTAB, newtab_label()));
    let extra: Vec<(u32, &str)> = if jobs::busy() || paths.iter().any(sh::is_portable) { vec![] } else { extra };
    let mut shown: Vec<(u32, &str)> = Vec::new();
    shown.extend(newtab); // topmost, above everything else
    shown.extend(extra);
    let picked = sh::show(h, paths, &shown, at);
    match picked {
        Ok(sh::MenuChoice::Custom(MENU_NEWTAB)) => open_in_new_tab(h, &folders),
        Ok(sh::MenuChoice::Custom(MENU_CMD)) => open_cmd(here),
        Ok(sh::MenuChoice::Custom(MENU_TERM)) => open_term(here),
        Ok(sh::MenuChoice::Custom(MENU_CMD_ADMIN)) => open_admin(h, here, false),
        Ok(sh::MenuChoice::Custom(MENU_PS_ADMIN)) => open_admin(h, here, true),
        Ok(sh::MenuChoice::Custom(MENU_CODE)) => open_code(&paths[0]),
        Ok(sh::MenuChoice::Custom(MENU_PIN)) => { if let Some(action) = pin { edit_pin(h, &paths[0], action); } }
        Ok(sh::MenuChoice::Custom(MENU_RENAME)) => unsafe {
            let (list, ..) = selected();
            let i = put(list, LVM_GETNEXTITEM, usize::MAX, LVNI_SELECTED as isize);
            if i >= 0 {
                SetFocus(list);
                put(list, LVM_EDITLABELW, i as usize, 0);
            }
        },
        Ok(sh::MenuChoice::Custom(MENU_ZIP)) => {
            let base = if paths.len() == 1 { paths[0].file_stem().unwrap_or_default().to_string_lossy().into_owned() } else { dir.file_name().map_or("Archive".into(), |n| n.to_string_lossy().into_owned()) };
            let dest = jobs::free_name(dir, &format!("{base}.zip"), false);
            jobs::zip(h as isize, paths.to_vec(), dest);
        }
        Ok(sh::MenuChoice::Custom(MENU_EXTRACT)) => _ = jobs::extract(h as isize, paths.to_vec(), dir.to_path_buf()),
        Ok(sh::MenuChoice::Dismissed) | Err(_) if desk() => {}, // keep the desktop selection when no command ran
        Ok(sh::MenuChoice::Dismissed) | Err(_) if desk() => {} // keep the desktop selection when no command ran
        _ => reload(h),
    }
}

fn edit_pin(h: HWND, path: &Path, action: pins::Action) {
    if let Err(e) = ui::save_pin(path, action) {
        warn(h, &tf!("Не удалось сохранить быстрый доступ: {}", "Couldn't save Quick access: {}", ja: "クイック アクセスを保存できませんでした: {}", pt: "Não foi possível salvar o Acesso rápido: {}", zh: "无法保存快速访问：{}", e));
        return;
    }
    ui::nav_refresh_pins();
    let message = pins::changed_msg();
    if message != 0 { unsafe { PostMessageW(HWND_BROADCAST, message, h as usize, 0); } }
}

fn nav_menu(h: HWND, path: PathBuf, pinned_row: bool, at: POINT) {
    if sh::is_portable(&path) { return; }
    let mut extra: Vec<(u32, &str)> = Vec::new();
    if !desk() && path.is_dir() { extra.push((MENU_NEWTAB, newtab_label())); }
    if pinned_row { extra.push((MENU_PIN, pins::Action::Unpin.label())); }
    match sh::show(h, std::slice::from_ref(&path), &extra, pinned_row.then_some(at)) {
        Ok(sh::MenuChoice::Custom(MENU_PIN)) => edit_pin(h, &path, pins::Action::Unpin),
        Ok(sh::MenuChoice::Custom(MENU_NEWTAB)) => open_in_new_tab(h, &[path]),
        Ok(_) => ui::nav_refresh(), // e.g. a drive was ejected
        Err(_) if pinned_row => unsafe {
            // The Shell may not have a menu for a disconnected folder. Its shortcut can still be removed.
            let menu = CreatePopupMenu();
            AppendMenuW(menu, MF_STRING, MENU_PIN as usize, w(pins::Action::Unpin.label()).as_ptr());
            let picked = TrackPopupMenu(menu, TPM_RETURNCMD | TPM_RIGHTBUTTON, at.x, at.y, 0, h, ptr::null());
            DestroyMenu(menu);
            if picked == MENU_PIN as i32 { edit_pin(h, &path, pins::Action::Unpin); }
        },
        _ => {}
    }
}

/// "Hide desktop icons" is a marker file, so it survives restarts.
fn icons_marker() -> PathBuf { PathBuf::from(env::var_os("APPDATA").unwrap_or_default()).join(r"WinRust\desktop-icons-hidden.txt") }
fn small_marker() -> PathBuf { icons_marker().with_file_name("small-icons") }
fn desktop_menu_theme() -> PathBuf { icons_marker().with_file_name("desktop-menu-theme.txt") }
fn desktop_scale_file() -> PathBuf { icons_marker().with_file_name("desktop-scale.txt") }
fn desktop_scale() -> u32 {
    fs::read_to_string(desktop_scale_file()).ok().and_then(|s| s.trim().parse::<u32>().ok())
        .filter(|v| [75, 85, 100, 125].contains(v))
        .unwrap_or(if small_marker().exists() { 75 } else { 100 })
}
/// Fit one more usable row when the remaining desktop height is nearly a full icon cell.
fn desktop_row_spacing(height: i32, desired: i32) -> i32 {
    if height <= 0 || desired <= 0 { return desired; }
    let rows = (height + desired - 1) / desired;
    let fitted = height / rows;
    if fitted * 5 >= desired * 4 { fitted } else { desired }
}
fn set_desktop_spacing(list: HWND) -> bool {
    let scale = desktop_scale() as i32;
    let (cx, desired_cy) = ((88 * scale + 50) / 100, (96 * scale + 50) / 100);
    // the list spans every monitor (#125): rows are fitted to the primary monitor's free height, where desk::Grid starts
    let height = (unsafe { GetSystemMetrics(SM_CYSCREEN) }) - desk_top() - desk_bottom();
    let cy = desktop_row_spacing(height, ui::sc(desired_cy));
    let want = ((cy as isize) << 16) | ui::sc(cx) as isize;
    if put(list, LVM_GETITEMSPACING, 0, 0) == want { return false; }
    put(list, LVM_SETICONSPACING, 0, want);
    true
}
thread_local! {
    static DESK_IL: std::cell::Cell<isize> = const { std::cell::Cell::new(0) };
    static DESK_FONT: std::cell::Cell<isize> = const { std::cell::Cell::new(0) };
    static DESK_ICON_MAP: std::cell::RefCell<std::collections::HashMap<i32, i32>> = std::cell::RefCell::new(std::collections::HashMap::new());
}
/// Resize an icon from the high-DPI shell list (SHIL_EXTRALARGE / SHIL_JUMBO) into the desktop's image list.
#[allow(unsafe_op_in_unsafe_fn)]
unsafe fn desktop_icon(system_index: i32) -> i32 {
    if system_index < 0 { return I_IMAGENONE; }
    if let Some(index) = DESK_ICON_MAP.with_borrow(|map| map.get(&system_index).copied()) { return index; }
    let px = ui::sc((32 * desktop_scale() as i32 + 50) / 100).max(1);
    let mut icon = desk_icons::build_hd_hicon(system_index, px);
    if icon.is_null() {
        let mut fi: SHFILEINFOW = std::mem::zeroed();
        let source = SHGetFileInfoW(w("C:\\").as_ptr(), 0, &mut fi, size_of::<SHFILEINFOW>() as u32, SHGFI_SYSICONINDEX | SHGFI_LARGEICON);
        let raw = ImageList_GetIcon(source as _, system_index, ILD_NORMAL as u32);
        if raw.is_null() { return I_IMAGENONE; }
        let resized = CopyImage(raw as _, IMAGE_ICON, px, px, 0) as HICON;
        if !resized.is_null() { DestroyIcon(raw); icon = resized; } else { icon = raw; }
    }
    let index = ImageList_ReplaceIcon(DESK_IL.get() as _, -1, icon);
    DestroyIcon(icon);
    if index >= 0 { DESK_ICON_MAP.with_borrow_mut(|map| { map.insert(system_index, index); }); }
    index
}
/// Change desktop icons, labels, and grid spacing together. The regular file manager keeps its own scale.
#[allow(unsafe_op_in_unsafe_fn)]
unsafe fn apply_icon_size(list: HWND) {
    let scale = desktop_scale() as i32;
    let px = ui::sc((32 * scale + 50) / 100).max(1);
    desk_icons::clear_cache(px);
    desk_alpha::clear_label_cache();
    let il = ImageList_Create(px, px, ILC_COLOR32 | ILC_MASK, 64, 64);
    if il == 0 { return; }
    let old = DESK_IL.replace(il as isize);
    DESK_ICON_MAP.with_borrow_mut(|map| map.clear());
    put(list, LVM_SETIMAGELIST, LVSIL_NORMAL as usize, il as isize);
    if old != 0 { ImageList_Destroy(old as _); }
    set_desktop_spacing(list);
    let font = windows_sys::Win32::Graphics::Gdi::CreateFontW(-ui::sc((13 * scale + 50) / 100), 0, 0, 0, 400, 0, 0, 0, 1, 0, 0, 4, 0, w(ui::ui_face()).as_ptr());
    put(list, WM_SETFONT, font as usize, 1);
    let old_font = DESK_FONT.replace(font as isize);
    if old_font != 0 { windows_sys::Win32::Graphics::Gdi::DeleteObject(old_font as _); }
    desk_alpha::request_render(list);
}
fn icons_hidden() -> bool { icons_marker().exists() }
fn set_icons_hidden(hide: bool) {
    let m = icons_marker();
    if hide { if let Some(d) = m.parent() { let _ = fs::create_dir_all(d); } let _ = fs::write(&m, "1"); } else { let _ = fs::remove_file(&m); }
    let list = ST.with_borrow(|st| st.list);
    unsafe { ShowWindow(list, if hide { SW_HIDE } else { SW_SHOW }); if !hide { desk_alpha::request_render(list); } }
}

/// Right click on empty space: the folder's own menu.
#[allow(unsafe_op_in_unsafe_fn)]
unsafe fn bg_menu(h: HWND, at: Option<POINT>) {
    if this_pc(&cur_dir()) {
        let menu = CreatePopupMenu();
        menu::item(menu, 1, "\u{E72C}", t!("Обновить", "Refresh", ja: "最新の情報に更新", pt: "Atualizar", zh: "刷新", es: "Actualizar", de: "Aktualisieren", fr: "Actualiser", tr: "Yenile", tw: "重新整理"), false);
        menu::item(menu, 91, "\u{E721}", search_tabs_label(), false); // used often: not tucked away in a submenu
        menu::item(menu, MENU_SETTINGS as usize, "\u{E713}", settings_label(), false); // one click, no submenu
        let id = menu::track(h, menu);
        if id == 1 { ui::nav_refresh(); reload(h); } else if id == MENU_SETTINGS { settings_popup(h); } else if (50..=SETTINGS_LAST).contains(&id) { settings_action(h, id); }
        return;
    }
    let m = CreatePopupMenu();
    menu::item(m, 1, "\u{E8F4}", t!("Новая папка", "New folder", ja: "新しいフォルダー", pt: "Nova pasta", zh: "新建文件夹", es: "Nueva carpeta", de: "Neuer Ordner", fr: "Nouveau dossier", tr: "Yeni klasör", tw: "新增資料夾"), false);
    menu::item(m, 2, "\u{E8A5}", t!("Новый текстовый файл", "New text file", ja: "新しいテキスト ドキュメント", pt: "Novo arquivo de texto", zh: "新建文本文件", es: "Nuevo archivo de texto", de: "Neue Textdatei", fr: "Nouveau fichier texte", tr: "Yeni metin dosyası", tw: "新增文字檔"), false);
    let paste_lbl = t!("Вставить", "Paste", ja: "貼り付け", pt: "Colar", zh: "粘贴", es: "Pegar", de: "Einfügen", fr: "Coller", tr: "Yapıştır", tw: "貼上");
    if sh::can_paste() { menu::item(m, 3, "\u{E77F}", paste_lbl, false); } else { menu::item_off(m, 3, "\u{E77F}", paste_lbl); }
    if console_dir(&cur_dir()) {
        menu::item(m, 17, "\u{E756}", t!("Открыть командную строку здесь", "Open cmd here", ja: "ここでコマンド プロンプトを開く", pt: "Abrir cmd aqui", zh: "在此处打开命令提示符", es: "Abrir cmd aquí", de: "Eingabeaufforderung hier öffnen", fr: "Ouvrir l’invite de commandes ici", tr: "cmd'yi burada aç", tw: "在此處開啟命令提示字元"), false);
        menu::item(m, 33, "\u{E7EF}", cmd_admin_label(), false);
        menu::item(m, 34, "\u{E7EF}", ps_admin_label(), false);
        if wt().is_some() { menu::item(m, 18, "\u{E756}", term_label(), false); }
        if code().is_some() { menu::item(m, 19, "\u{E943}", code_label(), false); }
    }
    menu::sep(m);
    if !desk() {
        let sort = CreatePopupMenu();
        let (col, asc) = (SORT_COL.load(Relaxed), SORT_ASC.load(Relaxed));
        // columns of sort_rows: 0 name, 1 modified, 2 type, 3 size
        let cols = [
            (0usize, "\u{E8D2}", t!("По имени", "Name", ja: "名前", pt: "Nome", zh: "名称", es: "Nombre", fr: "Nom", tr: "Ad", tw: "名稱")),
            (1, "\u{E787}", t!("По дате изменения", "Date modified", ja: "更新日時", pt: "Data de modificação", zh: "修改日期", es: "Fecha de modificación", de: "Änderungsdatum", fr: "Date de modification", tr: "Değiştirilme tarihi", tw: "修改日期")),
            (2, "\u{E7C3}", t!("По типу", "Type", ja: "種類", pt: "Tipo", zh: "类型", es: "Tipo", de: "Typ", tr: "Tür", tw: "類型")),
            (3, "\u{E9D9}", t!("По размеру", "Size", ja: "サイズ", pt: "Tamanho", zh: "大小", es: "Tamaño", de: "Größe", fr: "Taille", tr: "Boyut", tw: "大小")),
        ];
        for (c, glyph, lbl) in cols { menu::item(sort, 20 + c, glyph, lbl, col == c); }
        menu::sep(sort);
        menu::item(sort, 30, "\u{E74A}", t!("По возрастанию", "Ascending", ja: "昇順", pt: "Crescente", zh: "升序", es: "Ascendente", de: "Aufsteigend", fr: "Croissant", tr: "Artan", tw: "遞增"), asc);
        menu::item(sort, 31, "\u{E74B}", t!("По убыванию", "Descending", ja: "降順", pt: "Decrescente", zh: "降序", es: "Descendente", de: "Absteigend", fr: "Décroissant", tr: "Azalan", tw: "遞減"), !asc);
        menu::sep(sort);
        menu::item(sort, 68, "\u{E8D2}", natural_label(), settings::natural_sort());
        menu::item(sort, 14, "\u{E8B7}", t!("Папки сверху", "Folders first", ja: "フォルダーを先頭に表示", pt: "Pastas primeiro", zh: "文件夹优先", es: "Carpetas primero", de: "Ordner zuerst", fr: "Dossiers en premier", tr: "Önce klasörler", tw: "資料夾優先"), !mixed_marker().exists());
        menu::submenu(m, "\u{E8CB}", t!("Сортировка", "Sort by", ja: "並べ替え", pt: "Classificar por", zh: "排序方式", es: "Ordenar por", de: "Sortieren nach", fr: "Trier par", tr: "Sırala", tw: "排序方式"), sort);
        menu::item(m, 15, "\u{E91B}", t!("Предпросмотр при наведении", "Preview on hover", ja: "ポイントしてプレビュー", pt: "Pré-visualizar ao passar o mouse", zh: "悬停预览", es: "Vista previa al pasar el ratón", de: "Vorschau beim Zeigen", fr: "Aperçu au survol", tr: "Üzerine gelince önizle", tw: "游標懸停預覽"), !preview::off_marker().exists());
        // the same switch as Ctrl+H, here because nobody finds the shortcut (#264)
        menu::item(m, 16, "\u{E7B3}", t!("Скрытые элементы", "Hidden items", ja: "隠しファイル", pt: "Itens ocultos", zh: "隐藏的项目", es: "Elementos ocultos", de: "Ausgeblendete Elemente", fr: "Éléments masqués", tr: "Gizli öğeler", tw: "隱藏的項目"), settings::show_hidden());
        menu::item(m, 13, "\u{E81C}", t!("Группировать по дате", "Group by date", ja: "日付でグループ化", pt: "Agrupar por data", zh: "按日期分组", es: "Agrupar por fecha", de: "Nach Datum gruppieren", fr: "Grouper par date", tr: "Tarihe göre grupla", tw: "依日期分組"), group_on());
        menu::item(m, 32, "\u{E737}", t!("Все папки в одном окне", "All folders in one window", ja: "すべてのフォルダーを 1 つのウィンドウで", pt: "Todas as pastas em uma janela", zh: "所有文件夹使用同一窗口", es: "Todas las carpetas en una ventana", de: "Alle Ordner in einem Fenster", fr: "Tous les dossiers dans une seule fenêtre", tr: "Tüm klasörler tek pencerede", tw: "所有資料夾使用同一視窗"), single_marker().exists());
        menu::item(m, 91, "\u{E721}", search_tabs_label(), false); // used often: not tucked away in a submenu
        menu::sep(m);
        menu::item(m, MENU_SETTINGS as usize, "\u{E713}", settings_label(), false); // one click (also the gear in the toolbar, Ctrl+,)
    } else {
        menu::item(m, 8, "\u{E8D2}", t!("Упорядочить значки по имени", "Sort icons by name", ja: "名前順にアイコンを並べ替え", pt: "Classificar ícones por nome", zh: "按名称排列图标", es: "Ordenar íconos por nombre", de: "Symbole nach Name sortieren", fr: "Trier les icônes par nom", tr: "Simgeleri ada göre sırala", tw: "依名稱排列圖示"), false);
        menu::item(m, 9, "\u{E787}", t!("Упорядочить значки по дате", "Sort icons by date", ja: "日付順にアイコンを並べ替え", pt: "Classificar ícones por data", zh: "按日期排列图标", es: "Ordenar íconos por fecha", de: "Symbole nach Datum sortieren", fr: "Trier les icônes par date", tr: "Simgeleri tarihe göre sırala", tw: "依日期排列圖示"), false);
        menu::item(m, 10, "\u{E9D9}", t!("Упорядочить значки по размеру", "Sort icons by size", ja: "サイズ順にアイコンを並べ替え", pt: "Classificar ícones por tamanho", zh: "按大小排列图标", es: "Ordenar íconos por tamaño", de: "Symbole nach Größe sortieren", fr: "Trier les icônes par taille", tr: "Simgeleri boyuta göre sırala", tw: "依大小排列圖示"), false);
        menu::item(m, 11, "\u{E80A}", t!("Выровнять значки", "Arrange icons", ja: "アイコンの整列", pt: "Alinhar ícones", zh: "排列图标", es: "Organizar íconos", de: "Symbole anordnen", fr: "Organiser les icônes", tr: "Simgeleri düzenle", tw: "排列圖示"), false);
        let sizes = CreatePopupMenu();
        for (id, size) in [(40usize, 75), (41, 85), (42, 100), (43, 125)] {
            menu::item(sizes, id, "\u{E8A9}", &format!("{size}%"), desktop_scale() == size);
        }
        menu::submenu(m, "\u{E8A9}", t!("Размер рабочего стола (значки и текст)", "Desktop size (icons and text)", ja: "デスクトップのサイズ (アイコンと文字)", pt: "Tamanho da área de trabalho (ícones e texto)", zh: "桌面大小（图标和文字）", es: "Tamaño del escritorio (iconos y texto)", de: "Desktopgröße (Symbole und Text)", fr: "Taille du bureau (icônes et texte)", tr: "Masaüstü boyutu (simge ve metin)", tw: "桌面大小（圖示與文字）"), sizes);
        let lbl = if desktop_scale() < 100 { t!("Крупные значки", "Large icons", ja: "大きいアイコン", pt: "Ícones grandes", zh: "大图标", es: "Íconos grandes", de: "Große Symbole", fr: "Grandes icônes", tr: "Büyük simgeler", tw: "大圖示") } else { t!("Мелкие значки", "Small icons", ja: "小さいアイコン", pt: "Ícones pequenos", zh: "小图标", es: "Íconos pequeños", de: "Kleine Symbole", fr: "Petites icônes", tr: "Küçük simgeler", tw: "小圖示") };
        menu::item(m, 12, "\u{E8A9}", lbl, false);
        let lbl = if icons_hidden() { t!("Показать значки рабочего стола", "Show desktop icons", ja: "デスクトップ アイコンを表示", pt: "Mostrar ícones da área de trabalho", zh: "显示桌面图标", es: "Mostrar íconos del escritorio", de: "Desktopsymbole anzeigen", fr: "Afficher les icônes du bureau", tr: "Masaüstü simgelerini göster", tw: "顯示桌面圖示") } else { t!("Скрыть значки рабочего стола", "Hide desktop icons", ja: "デスクトップ アイコンを非表示", pt: "Ocultar ícones da área de trabalho", zh: "隐藏桌面图标", es: "Ocultar íconos del escritorio", de: "Desktopsymbole ausblenden", fr: "Masquer les icônes du bureau", tr: "Masaüstü simgelerini gizle", tw: "隱藏桌面圖示") };
        menu::item(m, 7, "\u{E7B3}", lbl, false);
        menu::item(m, 44, "\u{E790}", t!("Стиль WinRust для меню значков", "Use WinRust theme for icon menus",
            ja: "アイコンのメニューに WinRust テーマを使う", pt: "Usar o tema WinRust nos menus dos ícones",
            zh: "图标右键菜单使用 WinRust 主题"), desktop_menu_theme().exists());
        menu::sep(m);
        menu::item(m, 35, "\u{E7F4}", t!("Параметры экрана", "Display settings", ja: "ディスプレイ設定", pt: "Configurações de exibição", zh: "显示设置", es: "Configuración de pantalla", de: "Anzeigeeinstellungen", fr: "Paramètres d’affichage", tr: "Ekran ayarları", tw: "顯示設定"), false);
        menu::item(m, 36, "\u{E771}", t!("Персонализация", "Personalize", ja: "個人用設定", pt: "Personalizar", zh: "个性化", es: "Personalizar", de: "Anpassen", fr: "Personnaliser", tr: "Kişiselleştir", tw: "個人化"), false);
    }
    menu::sep(m);
    menu::item(m, 4, "\u{E72C}", t!("Обновить", "Refresh", ja: "最新の情報に更新", pt: "Atualizar", zh: "刷新", es: "Actualizar", de: "Aktualisieren", fr: "Actualiser", tr: "Yenile", tw: "重新整理"), false);
    // in its own folder: Program Files\wiztree\wiztree.exe may be the real WizTree (#410)
    let disk = env::var_os("ProgramFiles").map(|p| PathBuf::from(p).join(r"winrust-disk\wiztree.exe")).filter(|p| p.is_file());
    if disk.is_some() { menu::item(m, 6, "\u{EDA2}", t!("Занятое место (WinRust Disk)", "Disk usage (WinRust Disk)", ja: "ディスク使用量 (WinRust Disk)", pt: "Uso do disco (WinRust Disk)", zh: "磁盘占用（WinRust Disk）", es: "Uso del disco (WinRust Disk)", de: "Speicherbelegung (WinRust Disk)", fr: "Utilisation du disque (WinRust Disk)", tr: "Disk kullanımı (WinRust Disk)", tw: "磁碟使用量（WinRust Disk）"), false); }
    menu::item(m, 5, "\u{E946}", t!("Свойства", "Properties", ja: "プロパティ", pt: "Propriedades", zh: "属性", es: "Propiedades", de: "Eigenschaften", fr: "Propriétés", tr: "Özellikler", tw: "內容"), false);
    let id = menu::track_at(h, m, at);
    let dir = cur_dir();
    match id {
        7 => return set_icons_hidden(!icons_hidden()), // the list is still filled: no reload (#267)
        44 => return flip_marker(&desktop_menu_theme()),
        16 => settings::set_show_hidden(!settings::show_hidden()), // the reload below lists them
        17 => open_cmd(&dir),
        33 | 34 => return open_admin(h, &dir, id == 34),
        35 => return winrust_common::settings::open("ms-settings:display"),
        36 => return winrust_common::settings::open("ms-settings:personalization"),
        MENU_SETTINGS => return settings_popup(h),
        50..=SETTINGS_LAST => return settings_action(h, id),
        20..=23 => SORT_COL.store(id as usize - 20, Relaxed), // the reload below sorts again
        30 | 31 => SORT_ASC.store(id == 30, Relaxed),
        13 => flip_marker(&group_marker()),
        14 => flip_marker(&mixed_marker()),
        15 => flip_marker(&preview::off_marker()),
        18 => open_term(&dir),
        19 => open_code(&dir),
        32 => flip_marker(&single_marker()),
        40..=43 => { // keep saved icon positions, mapped to the new grid
            let size = [75, 85, 100, 125][id as usize - 40];
            let k = desktop_scale_file();
            if let Some(parent) = k.parent() { let _ = fs::create_dir_all(parent); }
            let _ = fs::write(k, size.to_string());
            apply_icon_size(ST.with_borrow(|st| st.list));
        }
        12 => { // the grid changes with the size: icons are laid out again
            let size = if desktop_scale() < 100 { 100 } else { 75 };
            let k = desktop_scale_file();
            if let Some(parent) = k.parent() { let _ = fs::create_dir_all(parent); }
            let _ = fs::write(k, size.to_string());
            apply_icon_size(ST.with_borrow(|st| st.list));
        }
        8..=11 => { // the saved cells are dropped: reload lays every icon out again, down the columns in sort order
            if id != 11 { SORT_COL.store([0, 1, 3][id as usize - 8], Relaxed); SORT_ASC.store(true, Relaxed); }
            let _ = fs::remove_file(desk::pos_file());
        }
        6 => { // wiztree takes the drive letter and asks for admin rights itself
            let drive: String = dir.to_string_lossy().chars().take(2).collect();
            if let Some(exe) = disk { let _ = std::process::Command::new(exe).arg(drive).spawn(); }
        }
        1 | 2 => {
            let made = if id == 1 { new_entry(&dir, t!("Новая папка", "New folder", ja: "新しいフォルダー", pt: "Nova pasta", zh: "新建文件夹", es: "Nueva carpeta", de: "Neuer Ordner", fr: "Nouveau dossier", tr: "Yeni klasör", tw: "新增資料夾"), true) }
                else { new_entry(&dir, t!("Новый текстовый документ.txt", "New text document.txt", ja: "新しいテキスト ドキュメント.txt", pt: "Novo documento de texto.txt", zh: "新建文本文档.txt", es: "Nuevo documento de texto.txt", de: "Neues Textdokument.txt", fr: "Nouveau document texte.txt", tr: "Yeni metin belgesi.txt", tw: "新增文字文件.txt"), false) };
            reload(h);
            rename_new(made);
            return;
        }
        3 => paste(h, &dir),
        5 => properties(&dir),
        _ => {}
    }
    if matches!(id, 20..=23 | 30 | 31) { remember_view(); } // before the reload, which reads it back
    if id != 0 { reload(h); }
}

/// Command line -> (folder to open, file to select there). Understands `/select,"C:\a\b.txt"` (what browsers and other
/// apps pass for "show in folder"), a plain folder, or a plain file path (its folder, file selected).
/// (None when the command line names no place at all: only flags such as `--new-window` or `/e`.)
fn parse_start_target_opt(args: impl Iterator<Item = String>) -> Option<(PathBuf, Option<String>)> {
    let mut explicit_select = false;
    let mut rest: Vec<String> = Vec::new();
    for raw in args.filter(|arg| arg != "--new-window") {
        if !rest.is_empty() {
            let t = raw.trim().trim_matches('"');
            if !t.is_empty() {
                rest.push(t.to_string());
            }
            continue;
        }
        let mut s = raw.trim();
        loop {
            let low = s.to_ascii_lowercase();
            if let Some(after) = low
                .strip_prefix("/n,")
                .or_else(|| low.strip_prefix("/e,"))
                .or_else(|| low.strip_prefix("/separate,"))
                .or_else(|| low.strip_prefix("/reuse,"))
            {
                let cut = s.len() - after.len();
                s = s[cut..].trim_start();
                continue;
            }
            if matches!(low.as_str(), "/n" | "/e" | "/separate" | "/reuse") {
                s = "";
                break;
            }
            if low.starts_with("/select,") || low.starts_with("--select,") || low.starts_with("--select=") {
                explicit_select = true;
                s = s.get(if low.starts_with("/select,") { 8 } else { 9 }..).unwrap_or("").trim_start();
                break;
            }
            if matches!(low.as_str(), "/select" | "--select") {
                explicit_select = true;
                s = "";
                break;
            }
            if let Some(after) = low.strip_prefix("/root,") {
                let cut = s.len() - after.len();
                s = s[cut..].trim_start();
                break;
            }
            break;
        }
        let clean = s.trim_matches('"');
        if !clean.is_empty() {
            rest.push(clean.to_string());
        }
    }
    if rest.is_empty() {
        return None;
    }
    let p = normalize_launch_path(&rest.join(" "));
    if p.as_os_str().is_empty() {
        return None;
    }
    if explicit_select {
        if let (Some(d), Some(name)) = (p.parent(), p.file_name()) {
            return Some((d.to_path_buf(), Some(name.to_string_lossy().into_owned())));
        }
        return Some((p, None));
    }
    Some(match (p.is_file(), p.parent()) {
        (true, Some(d)) => (d.to_path_buf(), p.file_name().map(|n| n.to_string_lossy().into_owned())),
        _ => (p, None),
    })
}

/// The test helper: the place, or the old `C:\` fallback of a command line that names none.
#[cfg(test)]
fn parse_start_target(args: impl Iterator<Item = String>) -> (PathBuf, Option<String>) {
    parse_start_target_opt(args).unwrap_or((PathBuf::from("C:\\"), None))
}

fn normalize_launch_path(raw: &str) -> PathBuf {
    let trimmed = raw.trim().trim_matches('"');
    let without_sep = trimmed.trim_end_matches(['\\', '/']);
    if without_sep.len() == 2 && without_sep.as_bytes()[1] == b':' {
        PathBuf::from(format!("{without_sep}\\"))
    } else if !without_sep.is_empty() {
        PathBuf::from(without_sep)
    } else {
        PathBuf::from(trimmed)
    }
}

fn parse_tab(s: &str) -> Option<(PathBuf, Option<String>)> {
    let (dir, name) = s.split_once('\0')?;
    (!dir.is_empty()).then(|| (dir.into(), (!name.is_empty()).then(|| name.to_string())))
}

/// Hands this start's folder to the open window as a new tab; false = there is none, or it does not answer.
fn give_to_open_window() -> bool {
    use windows_sys::Win32::System::DataExchange::COPYDATASTRUCT;
    let (dir, name) = window_target();
    let dir = if this_pc(&dir) || sh::is_portable(&dir) { dir } else { std::path::absolute(&dir).unwrap_or(dir) };
    let text = w(&format!("{}\0{}", dir.display(), name.unwrap_or_default()));
    unsafe {
        let open = FindWindowW(w("RustExplorer").as_ptr(), ptr::null());
        if open.is_null() { return false; }
        let mut pid = 0;
        GetWindowThreadProcessId(open, &mut pid);
        AllowSetForegroundWindow(pid);
        let c = COPYDATASTRUCT { dwData: TAB_MAGIC, cbData: (text.len() * 2) as u32, lpData: text.as_ptr() as *mut _ };
        let mut r = 0usize;
        SendMessageTimeoutW(open, WM_COPYDATA, 0, &c as *const _ as isize, SMTO_ABORTIFHUNG, 3000, &mut r) != 0 && r == 1
    }
}

/// Another app asked the shell to show `p` in a folder window (SHOpenFolderAndSelectItems): open its folder here, select it, come to front.
fn shell_select(h: isize, p: PathBuf) {
    let h = h as HWND;
    let (Some(dir), Some(name)) = (p.parent(), p.file_name()) else { return };
    if !cur_dir().as_os_str().eq_ignore_ascii_case(dir.as_os_str()) { load(h, dir.to_path_buf()); }
    select_row(&name.to_string_lossy());
    unsafe {
        if IsIconic(h) != 0 { ShowWindow(h, SW_RESTORE); }
        SetForegroundWindow(h);
    }
}

/// Selects and scrolls to the row called `name` in the current folder.
fn select_row(name: &str) {
    let (list, i) = ST.with_borrow(|st| (st.list, st.rows.iter().position(|r| r.name.eq_ignore_ascii_case(name))));
    let Some(i) = i else { return };
    unsafe {
        let mut it: LVITEMW = std::mem::zeroed();
        it.stateMask = LVIS_SELECTED | LVIS_FOCUSED;
        put(list, LVM_SETITEMSTATE, usize::MAX, &it as *const _ as isize); // the shell selects it alone
        it.state = LVIS_SELECTED | LVIS_FOCUSED;
        put(list, LVM_SETITEMSTATE, i, &it as *const _ as isize);
        put(list, LVM_SETSELECTIONMARK, 0, i as isize); // the next Shift click starts from here
    }
    reveal_row(list, i);
}

/// Back / forward along the visited-folder trail.
fn nav(h: HWND, back: bool) {
    let to = ST.with_borrow_mut(|st| if back { st.hist.back() } else { st.hist.forward() });
    if let Some(p) = to {
        NAV.store(true, Relaxed);
        load(h, p);
        NAV.store(false, Relaxed);
    }
}

fn w(s: &str) -> Vec<u16> { s.encode_utf16().chain([0]).collect() }

fn put(h: HWND, msg: u32, wp: usize, lp: isize) -> isize { unsafe { SendMessageW(h, msg, wp, lp) } }

fn wstr(p: *const u16) -> String {
    let mut n = 0;
    while unsafe { *p.add(n) } != 0 { n += 1; }
    String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(p, n) })
}

pub fn cur_dir() -> PathBuf { ST.with_borrow(|st| st.dir.clone()) }

/// System image-list index. Extension-based (no disk access) except for files that carry their own icon.
fn icon_of(p: &PathBuf, dir: bool) -> i32 {
    if is_bin(p) {
        use windows_sys::Win32::UI::Shell::{SHGSI_SYSICONINDEX, SHSTOCKICONINFO, SIID_RECYCLER, SIID_RECYCLERFULL, SHGetStockIconInfo};
        let mut si: SHSTOCKICONINFO = unsafe { std::mem::zeroed() };
        si.cbSize = size_of::<SHSTOCKICONINFO>() as u32;
        // the stock empty / full bin by what follow_bin last saw; not known yet: empty
        let id = if BIN_FULL.load(Relaxed) == 2 { SIID_RECYCLERFULL } else { SIID_RECYCLER };
        unsafe { SHGetStockIconInfo(id, SHGSI_SYSICONINDEX, &mut si) };
        return si.iSysImageIndex;
    }
    let ext = p.extension().map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_default();
    let own = !dir && matches!(ext.as_str(), "exe" | "lnk" | "ico" | "url" | "scr");
    let mut fi: SHFILEINFOW = unsafe { std::mem::zeroed() };
    let attr = if dir { 0x10 } else { 0x80 }; // DIRECTORY / NORMAL
    let flags = SHGFI_SYSICONINDEX | SHGFI_SMALLICON | if own { 0 } else { SHGFI_USEFILEATTRIBUTES };
    unsafe { SHGetFileInfoW(w(&p.to_string_lossy()).as_ptr(), attr, &mut fi, size_of::<SHFILEINFOW>() as u32, flags) };
    fi.iIcon
}

/// The tabs are painted by the chrome window from State.tabs: "setting a tab's text" is just a repaint.
fn tab_text(tab: HWND, _i: usize, _text: &str, _insert: bool) {
    if !tab.is_null() { unsafe { InvalidateRect(tab, ptr::null(), 0) }; }
}

/// The text of a desktop row. Rows from the public desktop carry absolute paths: only the file name is shown, and shortcuts
/// lose their ".lnk" / ".url" like in Explorer. Other windows show the row as it is.
fn shown_name(name: &str, desktop: bool) -> String {
    if !desktop { return name.to_string(); }
    if name == BIN { return t!("Корзина", "Recycle Bin", ja: "ごみ箱", pt: "Lixeira", zh: "回收站", es: "Papelera de reciclaje", de: "Papierkorb", fr: "Corbeille", tr: "Geri Dönüşüm Kutusu", tw: "資源回收筒", ko: "휴지통").to_string(); }
    let file = std::path::Path::new(name).file_name().map_or_else(|| name.to_string(), |n| n.to_string_lossy().into_owned());
    let lower = file.to_lowercase();
    if lower.ends_with(".lnk") || lower.ends_with(".url") { file[..file.len() - 4].to_string() } else { file }
}

/// Type-ahead of the virtual list (LVN_ODFINDITEM): the first row at or after `start` whose name begins with `typed`, wrapping
/// round to the top. Case is ignored; `name_at(i)` is None for the date-group heading rows, which are never a match. A list
/// with LVS_OWNERDATA asks us because it has no items of its own to search: unanswered, it always lands on the first row.
fn find_row(len: usize, start: usize, typed: &str, name_at: impl Fn(usize) -> Option<String>) -> Option<usize> {
    let typed = typed.to_lowercase();
    if typed.is_empty() || len == 0 { return None; }
    (0..len).map(|k| (start.min(len) + k) % len).find(|&i| name_at(i).is_some_and(|n| n.to_lowercase().starts_with(&typed)))
}

fn this_pc(path: &Path) -> bool { path.as_os_str() == THIS_PC }
fn pc_label() -> &'static str { t!("Этот компьютер", "This PC", ja: "PC", pt: "Este Computador", zh: "此电脑", es: "Este equipo", de: "Dieser PC", fr: "Ce PC", tr: "Bu Bilgisayar", tw: "本機", ko: "내 PC") }
fn address_text(path: &Path) -> String {
    if this_pc(path) { pc_label().into() } else { path.to_string_lossy().into_owned() }
}

/// What a new window shows first: the place on the command line, and This PC when it names none (a plain start, `--new-window`
/// or a bare `/e`), as Explorer does.
fn window_target() -> (PathBuf, Option<String>) {
    if namespace_target().as_deref().is_some_and(is_this_pc_address) { return (THIS_PC.into(), None); }
    parse_start_target_opt(env::args().skip(1)).unwrap_or((THIS_PC.into(), None))
}

fn up_target(path: &Path) -> Option<PathBuf> {
    path.parent().filter(|p| !p.as_os_str().is_empty()).map(Path::to_path_buf)
        .or_else(|| path.has_root().then(|| THIS_PC.into()))
}

#[cfg(test)]
#[test]
fn this_pc_addresses_and_navigation_stay_in_the_supported_drive_view() {
    for alias in [THIS_PC, "SHELL:mycomputerfolder", "::{20d04fe0-3aea-1069-a2d8-08002b30309d}", "shell:::{20D04FE0-3AEA-1069-A2D8-08002B30309D}"] {
        assert!(is_this_pc_address(alias));
    }
    for other in ["shell:ControlPanelFolder", "shell:RecycleBinFolder", "shell:MyComputerFolder\\", r"C:\"] {
        assert!(!is_this_pc_address(other));
    }
    assert_eq!(up_target(Path::new(r"C:\")), Some(THIS_PC.into()));
    assert_eq!(up_target(Path::new(THIS_PC)), None);
}

fn showing_drives() -> bool { !ui::searching() && this_pc(&cur_dir()) }

fn drive_at(i: isize) -> Option<PathBuf> {
    ST.with_borrow(|st| usize::try_from(i).ok().and_then(|i| st.rows.get(i)).map(|r| PathBuf::from(&r.name)))
}

fn label(dir: &PathBuf) -> String {
    if this_pc(dir) { return pc_label().into(); }
    dir.file_name().map_or_else(|| dir.to_string_lossy().into_owned(), |n| n.to_string_lossy().into_owned())
}

/// Rows of `dir`, folders first. Desktop mode merges the public desktop (absolute names) and hides hidden files.
/// None = `dir` itself is unreadable.
fn rows_of(dir: &PathBuf) -> Option<Vec<Row>> {
    if this_pc(dir) { return Some(ui::drive_rows()); }
    if sh::is_portable(dir) {
        let mut rows: Vec<Row> = sh::portable_rows(dir)?.into_iter().map(|(name, folder)| Row { name, dir: folder, size: 0, time: 0, icon: -1, thumb: -2, hdr: false }).collect();
        sort_rows(&mut rows, SORT_COL.load(Relaxed), SORT_ASC.load(Relaxed));
        return Some(rows);
    }
    if !desk() {
        if let Some((arc, inner)) = zipx::split_zip(dir) { // inside a .zip: its entries are the rows
            let mut rows: Vec<Row> = zipx::list_dir(&arc, &inner).ok()?.into_iter().map(|i| Row { name: i.name, dir: i.dir, size: i.size, time: zipx::dos_to_filetime(i.time), icon: -1, thumb: -2, hdr: false }).collect();
            sort_rows(&mut rows, SORT_COL.load(Relaxed), SORT_ASC.load(Relaxed));
            add_headers(&mut rows);
            return Some(rows);
        }
    }
    let mut dirs = vec![dir.clone()];
    if desk() { dirs.extend(sh::desktop_dirs().into_iter().skip(1)); }
    // the desktop shows the Recycle Bin like Explorer's (#219): a row named by its shell address, opened by Explorer
    let mut rows = if desk() { vec![Row { name: BIN.into(), dir: false, size: 0, time: 0, icon: -1, thumb: -2, hdr: false }] } else { vec![] };
    for (n, d) in dirs.iter().enumerate() {
        let Ok(rd) = fs::read_dir(d) else { if n == 0 { return None } else { continue } };
        for e in rd.flatten() {
            let m = e.metadata().ok();
            if (desk() || !settings::show_hidden()) && m.as_ref().is_some_and(|m| m.file_attributes() & 2 != 0) { continue; } // FILE_ATTRIBUTE_HIDDEN
            let name = if n == 0 { e.file_name().to_string_lossy().into_owned() } else { e.path().to_string_lossy().into_owned() };
            rows.push(row(name, m.as_ref()));
        }
    }
    sort_rows(&mut rows, SORT_COL.load(Relaxed), SORT_ASC.load(Relaxed));
    add_headers(&mut rows);
    Some(rows)
}

/// Opens `\\server\share`, asking for a login when needed. Blocks while the server answers.
fn net_connect(h: HWND, unc: &std::path::Path) -> bool {
    use windows_sys::Win32::NetworkManagement::WNet::{CONNECT_INTERACTIVE, CONNECT_TEMPORARY, NETRESOURCEW, RESOURCETYPE_DISK, WNetAddConnection3W};
    let mut name = w(&unc.to_string_lossy());
    let mut rn: NETRESOURCEW = unsafe { std::mem::zeroed() };
    rn.dwType = RESOURCETYPE_DISK;
    rn.lpRemoteName = name.as_mut_ptr();
    unsafe { WNetAddConnection3W(h as _, &rn, ptr::null(), ptr::null(), CONNECT_INTERACTIVE | CONNECT_TEMPORARY) == 0 }
}

/// The system "Map network drive" dialog; the left pane lists the new drive afterwards.
fn map_drive_dialog(h: HWND) {
    use windows_sys::Win32::NetworkManagement::WNet::{CONNECTDLGSTRUCTW, WNetConnectionDialog1W};
    let mut d: CONNECTDLGSTRUCTW = unsafe { std::mem::zeroed() };
    d.cbStructure = std::mem::size_of::<CONNECTDLGSTRUCTW>() as u32;
    d.hwndOwner = h as _;
    if unsafe { WNetConnectionDialog1W(&mut d) } == 0 { ui::nav_init(ui::nav_wnd()); ui::nav_dirty(); }
}

/// Loads `dir` into the virtual list and the active tab. Unreadable dir (access denied, gone) leaves the view unchanged.
/// Never call with ST borrowed: the list sends GETDISPINFO back into the window proc.
fn changed_at(dir: &Path) -> Option<std::time::SystemTime> { fs::metadata(dir).and_then(|m| m.modified()).ok() }

thread_local!(static SEEN_CHANGE: std::cell::Cell<Option<std::time::SystemTime>> = const { std::cell::Cell::new(None) });

/// A local folder's write time moves when something in it appears, vanishes or is renamed; polled, so no handle is held
/// that would block renaming a parent or ejecting a drive.
// shortcut: network folders (a dead share would stall the window) and FAT drives (no folder times) still need F5
unsafe fn refresh_if_changed(h: HWND) {
    let (list, dir, _) = selected();
    if ui::searching() || this_pc(&dir) || in_zip() || sh::is_portable(&dir) || dir.to_string_lossy().starts_with(r"\\") { return; }
    let root: PathBuf = dir.components().take(2).collect();
    if windows_sys::Win32::Storage::FileSystem::GetDriveTypeW(w(&root.to_string_lossy()).as_ptr()) == 4 { return; } // DRIVE_REMOTE
    if changed_at(&dir) == SEEN_CHANGE.get() { return; }
    // not under a drag, an open menu or a name box: the next tick
    let busy = !windows_sys::Win32::UI::Input::KeyboardAndMouse::GetCapture().is_null()
        || IsWindowVisible(FindWindowW(w("#32768").as_ptr(), ptr::null())) != 0
        || put(list, LVM_GETEDITCONTROL, 0, 0) != 0;
    if busy { return; }
    reload(h); // the reload of the same folder keeps what was selected, the focus, the anchor and the scroll
}

/// SetWindowText only when the text differs: a window that gets the same text again repaints for nothing.
fn set_text_if_changed(h: HWND, text: &str) {
    if h.is_null() { return; }
    let want = w(text);
    let mut cur = vec![0u16; want.len() + 1];
    let n = unsafe { GetWindowTextW(h, cur.as_mut_ptr(), cur.len() as i32) } as usize;
    if n == want.len() - 1 && cur[..n] == want[..n] { return; }
    unsafe { SetWindowTextW(h, want.as_ptr()) };
}

/// Remembers the top row of the details view for the folder being left, so coming back (a tab, Back) shows the same place.
/// Search results are no folder: their top row is not the folder's.
fn tops_remember(list: HWND, dir: PathBuf) {
    if dir.as_os_str().is_empty() || ui::searching() || ST.with_borrow(|st| st.thumbs) { return; } // the icon view has no top row to ask for
    let top = put(list, LVM_GETTOPINDEX, 0, 0).max(0) as usize;
    TOPS.with_borrow_mut(|t| { if top == 0 { t.remove(&mem_key(&dir)); } else { t.put(mem_key(&dir), top); } });
}

fn tops_of(dir: &Path) -> usize { TOPS.with_borrow(|t| t.get(&mem_key(dir))).unwrap_or(0) }

fn tops_restore(list: HWND, top: usize, n: usize) {
    if top == 0 || n == 0 || ST.with_borrow(|st| st.thumbs) { return; }
    let per = put(list, LVM_GETCOUNTPERPAGE, 0, 0).max(1) as usize;
    put(list, LVM_ENSUREVISIBLE, (top + per - 1).min(n - 1), 0); // the last row of that page in view puts `top` at the top
}

/// The most file names of one folder whose selection is remembered one by one (a select-all is remembered as "all").
const SEL_KEEP: usize = 5000;

/// What the list has selected and focused right now, by name (a sort or a refill moves the rows, the names stay).
fn sel_snapshot(list: HWND) -> SelMemo {
    ST.with_borrow(|st| {
        let name_at = |i: isize| usize::try_from(i).ok().and_then(|i| st.rows.get(i)).filter(|r| !r.hdr).map(|r| r.name.clone());
        let focus_row = put(list, LVM_GETNEXTITEM, usize::MAX, LVNI_FOCUSED as isize);
        let focus = name_at(focus_row);
        let at = focus.as_ref().and_then(|_| usize::try_from(focus_row).ok());
        let count = put(list, LVM_GETSELECTEDCOUNT, 0, 0).max(0) as usize;
        if count > 1 && count == st.rows.iter().filter(|r| !r.hdr).count() {
            return SelMemo { names: Vec::new(), focus, all: true, at };
        }
        let mut names = Vec::new();
        let mut i = -1isize;
        while names.len() < SEL_KEEP {
            i = put(list, LVM_GETNEXTITEM, i as usize, LVNI_SELECTED as isize);
            if i < 0 { break; }
            if let Some(n) = name_at(i) { names.push(n); }
        }
        SelMemo { names, focus, all: false, at }
    })
}

/// The folder the list leaves behind: which rows are selected and which has the focus.
fn sel_remember(list: HWND, dir: PathBuf) {
    if dir.as_os_str().is_empty() || ui::searching() { return; }
    let memo = sel_snapshot(list);
    SELS.with_borrow_mut(|m| {
        if memo.names.is_empty() && memo.focus.is_none() && !memo.all { m.remove(&mem_key(&dir)); } else { m.put(mem_key(&dir), memo); }
    });
}

/// The parts of a path, split at `\\` or `/` (a drive "C:" is the first one), lower case when `fold`.
fn path_parts(p: &Path, fold: bool) -> Vec<String> {
    let s = p.to_string_lossy();
    let s = if fold { s.to_lowercase() } else { s.into_owned() };
    s.split(['\\', '/']).filter(|x| !x.is_empty()).map(str::to_string).collect()
}

/// The name of the part of `from` that lies directly inside `dir` (the folder we come out of), whatever the case of the path.
fn child_under(dir: &Path, from: &Path) -> Option<String> {
    let (d, f) = (path_parts(dir, true), path_parts(from, true));
    if f.len() <= d.len() || f[..d.len()] != d[..] { return None; }
    path_parts(from, false).into_iter().nth(d.len())
}

/// The rows to find again in `dir` after coming from `from`: what `dir` had selected when it was last left; a folder that was
/// never left with a selection but holds the one we come out of (Up, a path part of the address pill) selects that one.
/// This PC holds the drive we come out of.
fn sel_wanted(dir: &Path, from: &Path, kept: Option<SelMemo>) -> Option<SelMemo> {
    if kept.is_some() || dir.as_os_str().is_empty() || same_dir(from, dir) { return kept; }
    let n = if this_pc(dir) {
        let drive = path_parts(from, false).into_iter().next().filter(|d| d.len() == 2 && d.ends_with(':'))?;
        format!("{drive}\\")
    } else {
        child_under(dir, from)?
    };
    Some(SelMemo { names: vec![n.clone()], focus: Some(n), all: false, at: None })
}

/// Group headings ("Today", ...) are rows of the list but no files: a Shift range, Ctrl+A or an arrow key must never leave one
/// selected (the status line would count it and a delete would aim at it). A key that lands on a heading goes on to the next
/// real row, in the direction it was going.
fn sel_fix_headers(list: HWND) {
    if SEL_GUARD.get() { return; }
    let heads: Vec<usize> = ST.with(|c| c.try_borrow().map(|st| {
        if st.rows.first().is_some_and(|r| r.hdr) { st.rows.iter().enumerate().filter(|(_, r)| r.hdr).map(|(i, _)| i).collect() } else { Vec::new() }
    }).unwrap_or_default());
    if heads.is_empty() { return; }
    SEL_GUARD.set(true);
    unsafe {
        let mut item: LVITEMW = std::mem::zeroed();
        let mut dropped = false;
        for &i in &heads {
            if put(list, LVM_GETITEMSTATE, i, LVIS_SELECTED as isize) as u32 & LVIS_SELECTED != 0 {
                item.stateMask = LVIS_SELECTED;
                item.state = 0;
                put(list, LVM_SETITEMSTATE, i, &item as *const _ as isize);
                dropped = true;
            }
        }
        let focus = put(list, LVM_GETNEXTITEM, usize::MAX, LVNI_FOCUSED as isize);
        let pointer = GetKeyState(0x01) < 0 || GetKeyState(0x02) < 0; // VK_LBUTTON / VK_RBUTTON: a click on a heading just selects nothing
        let on_head = usize::try_from(focus).ok().is_some_and(|f| heads.binary_search(&f).is_ok());
        if on_head && !pointer {
            let (f, prev) = (focus as usize, LAST_FOCUS.get());
            let down = prev < 0 || focus > prev;
            let n = ST.with(|c| c.try_borrow().map_or(0, |st| st.rows.len()));
            let next = |from: usize, down: bool| -> Option<usize> {
                let mut k = from;
                loop {
                    k = if down { k + 1 } else { k.checked_sub(1)? };
                    if k >= n { return None; }
                    if heads.binary_search(&k).is_err() { return Some(k); }
                }
            };
            if let Some(t) = next(f, down).or_else(|| next(f, !down)) {
                item.stateMask = if dropped { LVIS_SELECTED | LVIS_FOCUSED } else { LVIS_FOCUSED };
                item.state = if dropped { LVIS_SELECTED | LVIS_FOCUSED } else { LVIS_FOCUSED };
                put(list, LVM_SETITEMSTATE, t, &item as *const _ as isize);
                put(list, LVM_ENSUREVISIBLE, t, 0);
            }
        }
        LAST_FOCUS.set(put(list, LVM_GETNEXTITEM, usize::MAX, LVNI_FOCUSED as isize));
    }
    SEL_GUARD.set(false);
}

/// Brings row `i` into view; a row that was out of sight lands in about the middle of the page (details and thumbnail views).
fn reveal_row(list: HWND, i: usize) {
    unsafe {
        let icons = put(list, LVM_GETVIEW, 0, 0) == LV_VIEW_ICON as isize;
        let mut cr: RECT = std::mem::zeroed();
        GetClientRect(list, &mut cr);
        let head = if icons { 0 } else {
            let hdr = put(list, LVM_GETHEADER, 0, 0) as HWND;
            let mut hr: RECT = std::mem::zeroed();
            if !hdr.is_null() && GetWindowRect(hdr, &mut hr) != 0 { hr.bottom - hr.top } else { 0 }
        };
        let mut r = RECT { left: LVIR_BOUNDS as i32, ..std::mem::zeroed() };
        let seen = |r: &RECT| r.top >= head && r.bottom <= cr.bottom;
        if put(list, LVM_GETITEMRECT, i, &mut r as *mut _ as isize) != 0 && seen(&r) { return; } // already in view: the scroll stays
        if icons {
            put(list, LVM_ENSUREVISIBLE, i, 0);
            r = RECT { left: LVIR_BOUNDS as i32, ..std::mem::zeroed() };
            if put(list, LVM_GETITEMRECT, i, &mut r as *mut _ as isize) != 0 {
                let dy = (r.top + r.bottom) / 2 - (head + cr.bottom) / 2;
                if dy != 0 { put(list, LVM_SCROLL, 0, dy as isize); }
            }
        } else {
            let (top, per, n) = (put(list, LVM_GETTOPINDEX, 0, 0).max(0) as usize, put(list, LVM_GETCOUNTPERPAGE, 0, 0).max(1) as usize, put(list, LVM_GETITEMCOUNT, 0, 0).max(1) as usize);
            if i < top || i >= top + per {
                put(list, LVM_ENSUREVISIBLE, (i + per / 2).min(n - 1), 0); // the row in the middle of the page puts `i` about there
            }
            put(list, LVM_ENSUREVISIBLE, i, 0);
        }
    }
}

/// The real row (no group heading) at index `at`, else the next one after it, else the one before.
fn nearest_row(rows: &[Row], at: usize) -> Option<usize> {
    if rows.is_empty() { return None; }
    let at = at.min(rows.len() - 1);
    (at..rows.len()).chain((0..at).rev()).find(|&i| !rows[i].hdr)
}

/// Selects the rows of `memo` that `list` (already filled with the rows of the folder) has, focuses the remembered one, makes it
/// the anchor of the next Shift click or Shift + arrow, and brings it into view. Returns whether a row was found.
fn sel_apply(list: HWND, memo: &SelMemo) -> bool {
    let focus_key = memo.focus.as_ref().map(|f| f.to_lowercase());
    let wanted: std::collections::HashSet<String> = if memo.all { Default::default() } else { memo.names.iter().map(|n| n.to_lowercase()).collect() };
    let (picked, focus, n) = ST.with_borrow(|st| {
        let (mut picked, mut focus) = (Vec::new(), None);
        if wanted.is_empty() && focus_key.is_none() { return (picked, focus, st.rows.len()); }
        for (i, r) in st.rows.iter().enumerate().filter(|(_, r)| !r.hdr) {
            let key = r.name.to_lowercase();
            if wanted.contains(&key) { picked.push(i); }
            if focus.is_none() && focus_key.as_deref() == Some(key.as_str()) { focus = Some(i); }
        }
        // the file that had the focus is gone (deleted, renamed, moved away): its neighbour takes the focus, so the view stays
        // where the user was instead of jumping to the top
        if focus.is_none() && picked.is_empty() && !memo.all && focus_key.is_some() {
            focus = memo.at.and_then(|at| nearest_row(&st.rows, at));
        }
        (picked, focus, st.rows.len())
    });
    if n == 0 { return false; }
    let state = |on: u32| { let mut it: LVITEMW = unsafe { std::mem::zeroed() }; it.stateMask = LVIS_SELECTED | LVIS_FOCUSED; it.state = on; it };
    SEL_GUARD.set(true); // one change notification for the whole job, not one per row
    if memo.all {
        let mut it: LVITEMW = unsafe { std::mem::zeroed() };
        it.stateMask = LVIS_SELECTED;
        it.state = LVIS_SELECTED;
        put(list, LVM_SETITEMSTATE, usize::MAX, &it as *const _ as isize);
    }
    for &i in &picked { put(list, LVM_SETITEMSTATE, i, &state(LVIS_SELECTED) as *const _ as isize); }
    let show = focus.or(picked.first().copied());
    if let Some(show) = show {
        let on = memo.all || picked.contains(&show);
        put(list, LVM_SETITEMSTATE, show, &state(if on { LVIS_SELECTED | LVIS_FOCUSED } else { LVIS_FOCUSED }) as *const _ as isize);
        put(list, LVM_SETSELECTIONMARK, 0, show as isize); // the anchor of the next Shift range
    }
    SEL_GUARD.set(false);
    sel_fix_headers(list); // a select-all took the headings too
    if let Some(show) = show { reveal_row(list, show); }
    show.is_some()
}

/// Back in a folder: what was selected there is selected again, and in view. `own`: what the tab being shown had selected
/// (it wins over the folder's memory, which every tab shares).
fn sel_restore(list: HWND, dir: &Path, from: &Path, own: Option<SelMemo>) -> bool {
    let kept = own.or_else(|| SELS.with_borrow(|m| m.get(&mem_key(dir))));
    let Some(memo) = sel_wanted(dir, from, kept) else { return false };
    sel_apply(list, &memo)
}

fn current_view() -> folder_view::View {
    folder_view::View { col: SORT_COL.load(Relaxed), asc: SORT_ASC.load(Relaxed), thumbs: ST.with_borrow(|st| st.thumbs) }
}

/// What `dir` was left in, else the default of the Settings menu.
fn view_of(dir: &Path) -> folder_view::View {
    settings::remember_views().then(|| folder_view::lookup(dir)).flatten().unwrap_or_else(settings::default_view)
}

/// Makes `v` the sort order and view in use (the list itself follows in list_view).
fn use_view(v: folder_view::View) {
    SORT_COL.store(v.col, Relaxed);
    SORT_ASC.store(v.asc, Relaxed);
    THUMBS.store(v.thumbs, Relaxed);
    ST.with_borrow_mut(|st| st.thumbs = v.thumbs);
}

/// The sort or view was changed by hand: it belongs to this folder.
fn remember_view() {
    let dir = cur_dir();
    if !desk() && settings::remember_views() && !ui::searching() && !this_pc(&dir) { folder_view::remember(&dir, current_view()); }
}

fn load(h: HWND, dir: PathBuf) {
    let seen = changed_at(&dir); // taken before reading, so a change in between is not missed
    let switching = TAB_SWITCH.replace(false);
    let want = TAB_WANT.with_borrow_mut(Option::take).filter(|m| same_dir(&m.dir, &dir));
    let was_search = ui::searching();
    // a tab on the same folder is not a reload (its own selection comes back), and neither is the end of a search (the rows
    // were the hits, the folder's own selection and place come back)
    let (same, left, list) = ST.with_borrow(|st| (st.dir == dir && !switching && !was_search, st.dir.clone(), st.list)); // a reload keeps the scroll (#281)
    let quiet = !desk() && !same;
    // a reload of the same folder (F5, a change on disk, a finished copy): the selection, focus and anchor come back by name
    let keep = (same && !desk() && !ui::searching()).then(|| sel_snapshot(list));
    if !same { PENDING_SEL.with_borrow_mut(|p| *p = None); } // another folder: a rename of the old one is no longer to be shown
    if quiet { tops_remember(list, left.clone()); sel_remember(list, left.clone()); } // before the view of the next folder replaces this one
    let before = current_view();
    // another folder, or back from search results: the folder's own sort and view
    if !desk() && (!same || ui::searching()) && !this_pc(&dir) { use_view(view_of(&dir)); }
    let Some(rows) = rows_of(&dir) else { use_view(before); return };
    finder::cancel();
    SEEN_CHANGE.set(seen);
    let title = address_text(&dir);
    if !desk() { set_text_if_changed(h, &title); } // the same title again would still repaint the caption
    let (list, tab, edit, active, n) = ST.with_borrow_mut(|st| {
        if let Some(t) = st.tabs.get_mut(st.active) { *t = dir.clone(); }
        st.dir = dir.clone(); st.rows = rows;
        if !NAV.load(Relaxed) { st.hist.visit(dir.clone()); }
        (st.list, st.tab, st.edit, st.active, st.rows.len())
    });
    set_text_if_changed(edit, &title);
    shellwin::navigated(&dir);
    ui::set_search(None); // a folder again: the pill shows its path
    // another folder: the list is rebuilt out of sight and painted once, so a tab click or a click on a folder does not flash
    if quiet { put(list, WM_SETREDRAW, 0, 0); }
    if !desk() { list_view(list, this_pc(&dir)); ui::place_edit(tab); }
    tab_text(tab, active, &label(&dir), false);
    ui::nav_dirty(); // the pane highlights where we are
    reset_thumbs();
    if same && !desk() {
        let mut none: LVITEMW = unsafe { std::mem::zeroed() };
        none.stateMask = LVIS_SELECTED | LVIS_FOCUSED;
        put(list, LVM_SETITEMSTATE, usize::MAX, &none as *const _ as isize); // rows moved: selection would hit others
        put(list, LVM_SETITEMCOUNT, n, 2); // LVSICF_NOSCROLL
        if let Some(memo) = PENDING_SEL.with_borrow_mut(Option::take).or(keep) { sel_apply(list, &memo); }
    } else {
        put(list, LVM_DELETEALLITEMS, 0, 0);
        if desk() { desk::fill(list, n); } else { put(list, LVM_SETITEMCOUNT, n, 0); }
    }
    if quiet {
        let (top, own) = match want { Some(m) => (m.top, Some(m.sel)), None => (tops_of(&dir), None) };
        tops_restore(list, top, n);
        let from = if switching { PathBuf::new() } else { left.clone() }; // a tab is not reached from the folder of the tab before it
        sel_restore(list, &dir, &from, own); // back in a folder: what was selected there is selected again, and in view
        put(list, WM_SETREDRAW, 1, 0);
        unsafe { InvalidateRect(list, ptr::null(), 1) };
    }
    if !desk() {
        // the sort arrow and the status line follow a folder with another sort order
        unsafe { InvalidateRect(put(list, LVM_GETHEADER, 0, 0) as HWND, ptr::null(), 1) };
        ui::status_dirty_safe(h);
    }
    if !this_pc(&dir) {
        folder_sizes(h, dir, ST.with_borrow(|st| st.rows.iter().filter(|r| r.dir && !r.hdr).map(|r| r.name.clone()).collect()));
    }
    session_save();
}

fn list_view(list: HWND, drives: bool) {
    thread_local!(static SHOWN: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) });
    if SHOWN.replace(Some(drives)) != Some(drives) { ui::drive_columns(list, drives); } // new column titles repaint the header: only when they differ
    let thumbs = ST.with_borrow(|st| st.thumbs) && !drives;
    let mode = if thumbs { LV_VIEW_ICON } else { LV_VIEW_DETAILS };
    if put(list, LVM_GETVIEW, 0, 0) != mode as isize {
        ui::row_height(list, !thumbs);
        put(list, LVM_SETVIEW, mode as usize, 0);
    }
}

/// Asks the rust-search service of drive `d` (see plugins/rust-search): terms in, one path per line out.
/// None = no service for that drive or no access (its pipe is admin-only unless started with --allow).
fn ask(d: char, q: &str) -> Option<String> {
    use std::{fs::OpenOptions, io::{Read, Write}};
    let mut p = OpenOptions::new().read(true).write(true).open(format!(r"\\.\pipe\rs-search-{d}")).ok()?;
    p.write_all(q.as_bytes()).ok()?;
    let (mut out, mut chunk) = (Vec::new(), [0u8; 1 << 16]);
    // the server ends its reply by hanging up, which surfaces as a read error: treat any error as EOF
    while let Ok(n @ 1..) = p.read(&mut chunk) { out.extend_from_slice(&chunk[..n]); }
    Some(String::from_utf8_lossy(&out).into_owned())
}

thread_local!(static QUERY: RefCell<String> = const { RefCell::new(String::new()) });

fn scope_label(s: finder::Scope) -> &'static str {
    match s {
        finder::Scope::Tree => t!("Эта папка и подпапки", "This folder and subfolders"),
        finder::Scope::Here => t!("Только эта папка", "This folder only"),
        finder::Scope::Drives => t!("Все диски", "All drives"),
    }
}

/// Fills the list with the hits for `q` in the chosen scope. The walk runs on background threads (finder.rs) and the hits
/// arrive as WM_FOUND. Rows hold absolute paths, so joining them onto the current dir still yields the right file.
/// Never call with ST borrowed.
fn search(h: HWND, q: &str) {
    let dir = cur_dir();
    let mut scope = settings::search_scope();
    if this_pc(&dir) { scope = finder::Scope::Drives; } // This PC has no folder of its own
    QUERY.set(q.to_string());
    if !ui::searching() {
        // the folder's selection and place, before the hits take the rows: the end of the search (or a Back to this folder) gets them back
        let list = ST.with_borrow(|st| st.list);
        tops_remember(list, dir.clone());
        sel_remember(list, dir.clone());
    }
    ui::set_search(Some(q.to_string()));
    let list = ST.with_borrow_mut(|st| { st.rows.clear(); st.list });
    list_view(list, false);
    reset_thumbs();
    put(list, LVM_DELETEALLITEMS, 0, 0);
    put(list, LVM_SETITEMCOUNT, 0, 0);
    unsafe { InvalidateRect(ST.with_borrow(|st| st.tab), ptr::null(), 0) };
    search_title(h, q, scope, None);
    finder::start(h as isize, WM_FOUND, dir, q.to_string(), flip_layout(q), scope, settings::show_hidden());
}

/// done = None while it runs, else (stopped at the limit, other keyboard layout).
fn search_title(h: HWND, q: &str, scope: finder::Scope, done: Option<(bool, bool)>) {
    let n = ST.with_borrow(|st| st.rows.iter().filter(|r| !r.hdr).count());
    let mut title = tf!("поиск: {} - совпадений: {}", "search: {} - {} hits", q, n);
    title += &format!(" [{}]", scope_label(scope));
    match done {
        None => title += " \u{2026} (Esc)",
        Some((cut, flipped)) => {
            if flipped { title += &format!(" (\u{201C}{}\u{201D})", flip_layout(q)); } // typed in the wrong layout: shown what was meant
            if cut { title += t!(", остановлено: уточните запрос", ", stopped early: narrow the search"); }
        }
    }
    unsafe { SetWindowTextW(h, w(&title).as_ptr()) };
    ui::status_dirty_safe(h);
}

/// A batch of hits from the search threads.
fn found(h: HWND, batch: finder::Batch) {
    if batch.run != finder::current() || !ui::searching() { return; }
    let done = batch.done;
    let (list, dir) = ST.with_borrow(|st| (st.list, st.dir.clone()));
    let selected_paths = if done.is_some() { selected().2 } else { vec![] };
    let n = ST.with_borrow_mut(|st| {
        st.rows.extend(batch.hits.into_iter().map(|i| Row { name: i.path, dir: i.dir, size: i.size, time: i.time, icon: -1, thumb: -2, hdr: false }));
        if done.is_some() {
            // the hits came in the order the threads found them: now in the order of the view
            st.rows.retain(|r| !r.hdr);
            sort_rows(&mut st.rows, SORT_COL.load(Relaxed), SORT_ASC.load(Relaxed));
            add_headers(&mut st.rows);
            st.rows.iter_mut().filter(|r| !r.hdr).for_each(|r| r.thumb = -2);
        }
        st.rows.len()
    });
    if done.is_some() {
        reset_thumbs();
        select_paths(list, &dir, &selected_paths); // rows moved
        put(list, LVM_SETITEMCOUNT, n, 2); // LVSICF_NOSCROLL
        unsafe { InvalidateRect(list, ptr::null(), 1) };
    } else {
        put(list, LVM_SETITEMCOUNT, n, 1 | 2); // LVSICF_NOINVALIDATEALL | LVSICF_NOSCROLL
    }
    let scope = if this_pc(&dir) { finder::Scope::Drives } else { settings::search_scope() };
    search_title(h, &QUERY.with_borrow(Clone::clone), scope, done);
}

/// Selects exactly the rows of `paths`.
fn select_paths(list: HWND, dir: &Path, paths: &[PathBuf]) {
    let mut item: LVITEMW = unsafe { std::mem::zeroed() };
    item.stateMask = LVIS_SELECTED;
    put(list, LVM_SETITEMSTATE, usize::MAX, &item as *const _ as isize);
    if paths.is_empty() { return; }
    let paths: std::collections::HashSet<&PathBuf> = paths.iter().collect();
    let again: Vec<usize> = ST.with_borrow(|st| st.rows.iter().enumerate().filter(|(_, r)| !r.hdr && paths.contains(&dir.join(&r.name))).map(|(i, _)| i).collect());
    item.state = LVIS_SELECTED;
    for i in again { put(list, LVM_SETITEMSTATE, i, &item as *const _ as isize); }
}

/// A new scope; shown results are searched again in it.
fn set_scope(h: HWND, s: finder::Scope) {
    settings::set_search_scope(s);
    if ui::searching() { let q = QUERY.with_borrow(Clone::clone); search(h, &q); }
    if ui::asking() {
        scope_hint();
        // the hint is hidden once something is typed: the title names the scope too
        unsafe { SetWindowTextW(h, w(&format!("{}: {}", t!("Поиск", "Search"), scope_label(s))).as_ptr()) };
    }
}

/// The grey text of the empty search box names the scope.
fn scope_hint() {
    let edit = ST.with_borrow(|st| st.edit);
    let hint = w(&format!("{}: {} (Tab \u{2192} {})", t!("Поиск", "Search"), scope_label(settings::search_scope()), scope_label(settings::search_scope().next())));
    unsafe {
        SendMessageW(edit, 0x1501, 1, hint.as_ptr() as isize); // EM_SETCUEBANNER, shown while focused too
        InvalidateRect(edit, ptr::null(), 1);
    }
}

fn scope_menu(h: HWND) {
    unsafe {
        let m = CreatePopupMenu();
        scope_items(m);
        let id = menu::track(h, m);
        if id != 0 { settings_action(h, id); }
    }
}

/// Ids 84..=86.
unsafe fn scope_items(m: HMENU) {
    let now = settings::search_scope();
    for (k, s) in [finder::Scope::Tree, finder::Scope::Here, finder::Scope::Drives].into_iter().enumerate() {
        unsafe { menu::item(m, 84 + k, "\u{E721}", scope_label(s), now == s) };
    }
}

/// The same keys typed in the other layout (QWERTY <-> ЙЦУКЕН): "сфкпщ" -> "cargo", "ljrevtyns" -> "документы".
fn flip_layout(q: &str) -> String {
    let en: Vec<char> = "qwertyuiop[]asdfghjkl;'zxcvbnm,.`QWERTYUIOP{}ASDFGHJKL:\"ZXCVBNM<>~".chars().collect();
    let ru: Vec<char> = "йцукенгшщзхъфывапролджэячсмитьбюёЙЦУКЕНГШЩЗХЪФЫВАПРОЛДЖЭЯЧСМИТЬБЮЁ".chars().collect();
    q.chars().map(|c| en.iter().position(|&x| x == c).map(|i| ru[i]).or_else(|| ru.iter().position(|&x| x == c).map(|i| en[i])).unwrap_or(c)).collect()
}

/// The rows were replaced: pictures still being made for the old rows are dropped. The finished ones stay in THUMB_CACHE,
/// so a row that comes back finds its picture there.
fn reset_thumbs() {
    GEN.fetch_add(1, Relaxed);
    sh::thumb_clear();
}

/// Bytes under `p`, not following junctions or symlinks (they point elsewhere, often back up the tree); stops when `stale`.
fn tree_size(p: &std::path::Path, stale: &dyn Fn() -> bool) -> u64 {
    const REPARSE: u32 = 0x400; // FILE_ATTRIBUTE_REPARSE_POINT
    let Ok(rd) = fs::read_dir(p) else { return 0 };
    let mut n = 0;
    for e in rd.flatten() {
        if stale() { return n; }
        let Ok(m) = e.metadata() else { continue };
        if m.file_attributes() & REPARSE != 0 { continue; }
        n += if m.is_dir() { tree_size(&e.path(), stale) } else { m.len() };
    }
    n
}

/// Fills the Size column of the folders in `dir` in the background, one folder at a time; a new listing stops it.
/// shortcut: walks with read_dir (no MFT, no cache); a drive root or spinning HDD is skipped so navigating folders
/// does not saturate mechanical disks with recursive seeks.
fn folder_sizes(h: HWND, dir: PathBuf, names: Vec<String>) {
    if desk() || dir.parent().is_none() || names.is_empty() || jobs::seek_penalty(&dir) { return; }
    static DIRSIZE_TX: std::sync::OnceLock<std::sync::mpsc::Sender<(u32, usize, PathBuf, Vec<String>)>> = std::sync::OnceLock::new();
    let tx = DIRSIZE_TX.get_or_init(|| {
        let (tx, rx) = std::sync::mpsc::channel::<(u32, usize, PathBuf, Vec<String>)>();
        std::thread::spawn(move || {
            for (era, hw, dir, names) in rx {
                let stale = || GEN.load(Relaxed) != era;
                if stale() { continue; }
                for name in names {
                    if stale() { break; }
                    let n = tree_size(&dir.join(&name), &stale);
                    if stale() { break; }
                    unsafe { PostMessageW(hw as HWND, WM_DIRSIZE, Box::into_raw(Box::new((era, name, n))) as usize, 0) };
                }
            }
        });
        tx
    });
    let _ = tx.send((GEN.load(Relaxed), h as usize, dir, names));
}

fn reload(h: HWND) { load(h, cur_dir()); }

/// (list, current dir, full paths of the selected rows)
fn selected() -> (HWND, PathBuf, Vec<PathBuf>) {
    ST.with_borrow(|st| {
        // Drive roots are destinations, not ordinary rows you can cut, rename or delete.
        if this_pc(&st.dir) && !ui::searching() { return (st.list, st.dir.clone(), Vec::new()); }
        let (mut sel, mut i) = (vec![], -1isize);
        loop {
            i = put(st.list, LVM_GETNEXTITEM, i as usize, LVNI_SELECTED as isize);
            let Some(r) = usize::try_from(i).ok().and_then(|i| st.rows.get(i)) else { break };
            if !r.hdr && r.name != BIN { sel.push(st.dir.join(&r.name)); } // the bin is no file: not deleted, copied or dragged
        }
        (st.list, st.dir.clone(), sel)
    })
}

fn col(list: HWND, i: i32, text: &str, width: i32, right: bool) {
    let mut t = w(text);
    let mut c: LVCOLUMNW = unsafe { std::mem::zeroed() };
    c.mask = LVCF_TEXT | LVCF_WIDTH | LVCF_FMT; c.pszText = t.as_mut_ptr(); c.cx = width;
    c.fmt = if right { LVCFMT_RIGHT } else { LVCFMT_LEFT };
    put(list, LVM_INSERTCOLUMNW, i as usize, &c as *const _ as isize);
}

thread_local! {
    /// Tabs that were closed, the newest last (Ctrl+Shift+T and the tab menu bring them back).
    static CLOSED: RefCell<Vec<PathBuf>> = const { RefCell::new(Vec::new()) };
}

/// This window started plainly and got the session: it is the one that brought the last session back.
static PRIMARY: AtomicBool = AtomicBool::new(false);

/// Keeps the open tabs for the next start (settings.rs). Cheap: the file is rewritten only when the tabs changed.
/// Only the window that owns the session writes it (settings::claim_session), so a second or a new window never overwrites
/// it; and a window that is still just This PC has nothing to remember unless it is the primary one.
fn session_save() {
    if desk() { return; }
    let (tabs, active) = ST.with_borrow(|st| (st.tabs.clone(), st.active));
    let empty_window = tabs.iter().all(|p| p.as_os_str().is_empty() || this_pc(p));
    if empty_window && !PRIMARY.load(Relaxed) { return; }
    if !settings::claim_session() { return; }
    settings::write_session(&tabs, active);
}

/// Started with something to show (a double click, "show in folder", /select) or as a new window (`--new-window`): the saved
/// tabs stay out of it. A new window is one tab on This PC, never a second copy of the last session.
fn explicit_launch() -> bool {
    namespace_target().is_some() || env::args().len() > 1
}

/// Can this saved tab still be shown? A folder that is gone, an archive that is gone, a drive that is not there: no.
fn tab_reachable(p: &Path) -> bool {
    if this_pc(p) { return true; }
    if let Some((arc, _)) = zipx::split_zip(p) { return arc.is_file(); }
    p.is_dir()
}

/// The tabs of the last session that can still be opened (a folder deleted since is dropped) and the active one.
/// Each tab is probed on a thread of its own with one shared deadline: a mapped network drive that is gone, or an empty
/// drive, makes Windows wait many seconds, and the start must not wait with it (a tab that did not answer in time is dropped).
fn restore_session_tabs() -> Option<(Vec<PathBuf>, usize)> {
    let (tabs, active) = settings::read_session()?;
    let ok = reachable(&tabs);
    let mut kept: Vec<PathBuf> = Vec::new();
    let mut shown = 0;
    for (i, p) in tabs.into_iter().enumerate() {
        if !ok[i] { continue; }
        if i == active { shown = kept.len(); }
        kept.push(p);
    }
    if kept.is_empty() { return None; }
    let last = kept.len() - 1;
    Some((kept, shown.min(last)))
}

/// Which of `tabs` can be opened now. Each is probed on a thread of its own with one shared deadline.
fn reachable(tabs: &[PathBuf]) -> Vec<bool> {
    let (tx, rx) = std::sync::mpsc::channel();
    for (i, p) in tabs.iter().enumerate() {
        let (tx, p) = (tx.clone(), p.clone());
        std::thread::spawn(move || { let _ = tx.send((i, tab_reachable(&p))); });
    }
    drop(tx);
    let mut ok = vec![false; tabs.len()];
    let deadline = std::time::Instant::now() + std::time::Duration::from_millis(2500);
    while let Ok((i, good)) = rx.recv_timeout(deadline.saturating_duration_since(std::time::Instant::now())) { ok[i] = good; }
    ok
}

/// Shows the restored tabs. A tab whose folder cannot be read right now (no access, a drive that went away) is dropped, the
/// next one is tried, and when none opens the window shows `start`: a tab that stays blank is never left behind.
fn open_restored(h: HWND, tabs: Vec<PathBuf>, active: usize, start: PathBuf) {
    ST.with_borrow_mut(|st| { st.mem = vec![None; tabs.len()]; st.tabs = tabs; st.active = active; });
    loop {
        let (a, path) = ST.with_borrow(|st| (st.active, st.tabs[st.active].clone()));
        load(h, path.clone());
        if ST.with_borrow(|st| st.dir == path) { return; }
        let left = ST.with_borrow_mut(|st| { st.tabs.remove(a); if a < st.mem.len() { st.mem.remove(a); } st.active = a.min(st.tabs.len().saturating_sub(1)); st.tabs.len() });
        if left == 0 {
            ST.with_borrow_mut(|st| { st.tabs = vec![PathBuf::new()]; st.mem = vec![None]; st.active = 0; });
            load(h, start);
            return;
        }
    }
}

/// Opens a new tab on This PC and shows it, as Explorer's "+" does (it used to copy the folder of the tab it was opened from).
fn tab_new(h: HWND) { tab_new_at(h, THIS_PC.into()); }

/// Opens a new tab on `dir` and shows it.
fn tab_new_at(h: HWND, dir: PathBuf) {
    tab_leave(); // the tab being left keeps its selection and place
    let tab = ST.with_borrow_mut(|st| { st.mem_fit(); st.tabs.push(dir.clone()); st.mem.push(None); st.active = st.tabs.len() - 1; st.tab });
    tab_text(tab, 0, "", true);
    TAB_SWITCH.set(true);
    load(h, dir);
}

/// Opens `dir` in a new tab, staying on the current one (middle click on a folder row).
fn tab_open(dir: PathBuf) {
    let tab = ST.with_borrow_mut(|st| { st.mem_fit(); st.tabs.push(dir); st.mem.push(None); st.tab });
    tab_text(tab, 0, "", true); // insert: the bar repaints with the new tab, the listing stays
    session_save();
}

/// "Open in New Tab" of a folder's menu: each folder gets a tab and the last one comes to the front, as in Explorer.
fn open_in_new_tab(h: HWND, dirs: &[PathBuf]) {
    if dirs.is_empty() { return; }
    for d in dirs { tab_open(d.clone()); }
    let last = ST.with_borrow(|st| st.tabs.len() - 1);
    tab_show(h, last);
}

/// Shows tab `i`, whatever the window shows now. The tab being left keeps what it had selected and where it was scrolled to.
fn tab_show(h: HWND, i: usize) {
    if ST.with_borrow(|st| i < st.tabs.len()) { tab_leave(); }
    tab_show_left(h, i);
}

/// Shows tab `i` when the tab that was shown is already saved (or gone, as when it was closed).
fn tab_show_left(h: HWND, i: usize) {
    let shown = ST.with_borrow_mut(|st| {
        if i >= st.tabs.len() { return None; }
        st.mem_fit();
        st.active = i;
        Some((st.tabs[i].clone(), st.mem[i].clone()))
    });
    let Some((dir, mem)) = shown else { return };
    TAB_SWITCH.set(true);
    TAB_WANT.with_borrow_mut(|w| *w = mem); // load() uses it only when it is this very folder
    load(h, dir);
}

impl State {
    /// `mem` has one entry per tab.
    fn mem_fit(&mut self) { self.mem.resize(self.tabs.len(), None); }
}

/// Saves what the shown tab has selected and focused, and its top row, into the tab: another tab on the same folder (or the
/// same folder opened later in this one) must not take it away.
fn tab_leave() {
    let (list, dir, i, thumbs) = ST.with_borrow(|st| (st.list, st.dir.clone(), st.active, st.thumbs));
    if dir.as_os_str().is_empty() || desk() { return; }
    let (sel, top) = if ui::searching() {
        // the rows are search hits: what the folder had before the search is its own
        (SELS.with_borrow(|m| m.get(&mem_key(&dir))).unwrap_or_default(), tops_of(&dir))
    } else {
        (sel_snapshot(list), if thumbs { 0 } else { put(list, LVM_GETTOPINDEX, 0, 0).max(0) as usize })
    };
    ST.with_borrow_mut(|st| {
        st.mem_fit();
        if let Some(m) = st.mem.get_mut(i) { *m = Some(TabMem { dir, sel, top }); }
    });
}

/// A click on a tab. The tab that is already shown is left alone: reading the folder again made the list flash.
fn tab_select(h: HWND, i: usize) {
    if ST.with_borrow(|st| i == st.active) { return; }
    tab_show(h, i);
}

fn tab_close(h: HWND) {
    let (count, active) = ST.with_borrow(|st| (st.tabs.len(), st.active));
    if count == 1 {
        unsafe { SendMessageW(h, WM_CLOSE, 0, 0) };
    } else {
        tab_close_at(h, active);
    }
}

/// Closes tab `i` (the last one stays). The listing changes only when the active tab was the one closed.
fn tab_close_at(h: HWND, i: usize) {
    let (tab, was_active) = ST.with_borrow_mut(|st| {
        if st.tabs.len() < 2 || i >= st.tabs.len() { return (st.tab, None); }
        st.mem_fit();
        let gone = st.tabs.remove(i);
        st.mem.remove(i);
        if !gone.as_os_str().is_empty() {
            CLOSED.with_borrow_mut(|c| { c.push(gone); if c.len() > 20 { c.remove(0); } });
        }
        let before = st.active;
        st.active = if i < before { before - 1 } else { before.min(st.tabs.len() - 1) };
        (st.tab, Some(i == before))
    });
    match was_active {
        Some(true) => { let a = ST.with_borrow(|st| st.active); tab_show_left(h, a); } // the tab that was shown is gone: nothing to save
        Some(false) => { tab_text(tab, 0, "", false); session_save(); }
        None => {}
    }
}

/// Another tab on the same folder, right of tab `i`, shown at once (the tab menu's Duplicate).
fn tab_duplicate(h: HWND, i: usize) {
    tab_leave(); // the copy starts with what the original has selected, and the original keeps it too
    let path = ST.with_borrow_mut(|st| {
        st.mem_fit();
        let p = st.tabs.get(i)?.clone();
        let mem = st.mem[i].clone();
        st.tabs.insert(i + 1, p.clone());
        st.mem.insert(i + 1, mem);
        st.active = i + 1;
        Some(p)
    });
    if path.is_some() { tab_show_left(h, i + 1); }
}

/// Moves tab `i` to place `to`; the active tab stays the same one.
fn tab_move(i: usize, to: usize) {
    let tab = ST.with_borrow_mut(|st| {
        if i >= st.tabs.len() || to >= st.tabs.len() || i == to { return st.tab; }
        st.mem_fit();
        let p = st.tabs.remove(i);
        st.tabs.insert(to, p);
        let m = st.mem.remove(i);
        st.mem.insert(to, m);
        st.active = if st.active == i { to } else if i < st.active && to >= st.active { st.active - 1 } else if i > st.active && to <= st.active { st.active + 1 } else { st.active };
        st.tab
    });
    tab_text(tab, 0, "", false);
    session_save();
}

fn tab_close_others(h: HWND, keep: usize) {
    let count = ST.with_borrow(|st| st.tabs.len());
    if keep >= count { return; }
    tab_select(h, keep); // so none of the tabs closed below is the shown one
    for j in (0..count).rev().filter(|&j| j != keep) { tab_close_at(h, j); }
}

fn tab_close_right(h: HWND, from: usize) {
    let count = ST.with_borrow(|st| st.tabs.len());
    if from >= count { return; }
    tab_select(h, from);
    for j in (from + 1..count).rev() { tab_close_at(h, j); }
}

/// The next (by > 0) or previous tab, round the ends.
fn tab_step(h: HWND, by: isize) {
    let next = ST.with_borrow(|st| (st.active as isize + by).rem_euclid(st.tabs.len().max(1) as isize) as usize);
    tab_select(h, next);
}

/// The shown tab one place left (-1) or right (1).
fn tab_shift(by: isize) {
    let (i, n) = ST.with_borrow(|st| (st.active, st.tabs.len()));
    if let Some(to) = i.checked_add_signed(by).filter(|&t| t < n) {
        tab_move(i, to);
        ui::repaint_tabs_at(to);
    }
}

fn tabs_text() -> String { ST.with_borrow(|st| tabio::render(&st.tabs)) }

fn tabs_export(h: HWND) {
    let text = tabs_text();
    let Some(file) = tabio::pick(h as _, true) else { return };
    if let Err(e) = fs::write(&file, text) { warn(h, &e.to_string()); }
}

fn tabs_import_file(h: HWND) {
    let Some(file) = tabio::pick(h as _, false) else { return };
    // a list of paths is small: a huge file picked by mistake is not read
    if fs::metadata(&file).is_ok_and(|m| m.len() > 1 << 20) { return warn(h, t!("Файл слишком большой", "The file is too large")); }
    match fs::read(&file) { Ok(b) => tabs_import(h, &tabio::decode(&b)), Err(e) => warn(h, &e.to_string()) }
}

/// One tab per line. Asks whether the open tabs are replaced or kept; folders that cannot be opened are listed.
fn tabs_import(h: HWND, text: &str) {
    let mut paths = tabio::parse(text);
    let over = paths.len().saturating_sub(settings::MAX_SESSION_TABS);
    paths.truncate(settings::MAX_SESSION_TABS);
    let ok = reachable(&paths);
    let skipped: Vec<String> = paths.iter().zip(&ok).filter(|(_, ok)| !**ok).map(|(p, _)| p.display().to_string()).collect();
    let good: Vec<PathBuf> = paths.into_iter().zip(ok).filter_map(|(p, ok)| ok.then_some(p)).collect();
    let mut report = String::new();
    if !skipped.is_empty() { report = format!("{} ({}):\n{}", t!("Пропущено (не найдено)", "Skipped (not found)"), skipped.len(), skipped.iter().take(10).cloned().collect::<Vec<_>>().join("\n")); }
    if over > 0 { report += &format!("\n{}: {over}", t!("Сверх предела вкладок", "Over the tab limit")); }
    if good.is_empty() { return warn(h, &format!("{}\n{report}", t!("Нет путей для открытия", "No folder to open"))); }
    let ask = format!("{}: {}\n\n{}\n\n{report}", t!("Вкладок", "Tabs"), good.len(), t!("Да: заменить открытые вкладки\nНет: добавить к открытым", "Yes: replace the open tabs\nNo: add to the open tabs"));
    let answer = unsafe { MessageBoxW(h, w(&ask).as_ptr(), w("WinRust Explorer").as_ptr(), MB_YESNOCANCEL | MB_ICONQUESTION) };
    if answer == IDYES {
        let old = ST.with_borrow(|st| st.tabs.clone());
        CLOSED.with_borrow_mut(|c| { c.extend(old.into_iter().filter(|p| !p.as_os_str().is_empty())); if c.len() > 20 { c.drain(..c.len() - 20); } });
        open_restored(h, good, 0, THIS_PC.into());
        session_save();
    } else if answer == IDNO {
        let room = settings::MAX_SESSION_TABS.saturating_sub(ST.with_borrow(|st| st.tabs.len()));
        for d in good.into_iter().take(room) { tab_open(d); }
    }
}

fn tab_reopen(h: HWND) {
    if let Some(p) = CLOSED.with_borrow_mut(|c| c.pop()) { open_in_new_tab(h, &[p]); }
}

/// A new window on `dir` (its own process: `--new-window` skips the hand-over to an open window).
fn open_new_window(dir: &Path) {
    if let Ok(exe) = env::current_exe() { let _ = std::process::Command::new(exe).arg("--new-window").arg(dir).spawn(); }
}

fn newtab_label() -> &'static str {
    t!("Открыть в новой вкладке", "Open in New Tab", ja: "新しいタブで開く", pt: "Abrir em nova guia", zh: "在新标签页中打开", es: "Abrir en pestaña nueva", de: "In neuem Tab öffnen", fr: "Ouvrir dans un nouvel onglet", tr: "Yeni sekmede aç", tw: "在新分頁中開啟")
}

/// The right-click menu of a tab.
fn tab_menu(h: HWND, i: usize) {
    let (count, path) = ST.with_borrow(|st| (st.tabs.len(), st.tabs.get(i).cloned()));
    let Some(path) = path else { return };
    let can_reopen = CLOSED.with_borrow(|c| !c.is_empty());
    unsafe {
        let m = CreatePopupMenu();
        let add = |id: usize, glyph: &'static str, label: &str, on: bool| { if on { menu::item(m, id, glyph, label, false) } else { menu::item_off(m, id, glyph, label) } };
        add(1, "\u{E710}", t!("Новая вкладка", "New tab"), true);
        add(2, "\u{E8C8}", t!("Дублировать вкладку", "Duplicate tab"), true);
        add(3, "\u{E8A7}", t!("Открыть в новом окне", "Open in new window"), !sh::is_portable(&path));
        menu::sep(m);
        add(4, "\u{E72B}", t!("Переместить влево", "Move left"), i > 0);
        add(5, "\u{E72A}", t!("Переместить вправо", "Move right"), i + 1 < count);
        menu::sep(m);
        add(6, "\u{E711}", t!("Закрыть вкладку", "Close tab"), count > 1);
        add(7, "\u{E711}", t!("Закрыть другие вкладки", "Close other tabs"), count > 1);
        add(8, "\u{E711}", t!("Закрыть вкладки справа", "Close tabs to the right"), i + 1 < count);
        menu::sep(m);
        add(9, "\u{E7A7}", t!("Открыть закрытую вкладку (Ctrl+Shift+T)", "Reopen closed tab (Ctrl+Shift+T)"), can_reopen);
        menu::sep(m);
        add(15, "\u{E8C8}", t!("Копировать путь вкладки", "Copy this tab's path"), true);
        tab_tools(m, true, false);
        match menu::track(h, m) {
            1 => tab_new(h),
            2 => tab_duplicate(h, i),
            3 => open_new_window(&path),
            4 => tab_move(i, i.saturating_sub(1)),
            5 => tab_move(i, i + 1),
            6 => tab_close_at(h, i),
            7 => tab_close_others(h, i),
            8 => tab_close_right(h, i),
            9 => tab_reopen(h),
            15 => { tabio::clip_write(h as _, &address_text(&path)); }
            id => settings_action(h, id),
        }
    }
}

/// The highest item id of the View / Settings menus that settings_action answers.
const SETTINGS_LAST: i32 = 106;
/// The "Settings" entry of the folder menu: it opens the Settings menu itself (no submenu to dig into).
const MENU_SETTINGS: i32 = 110;

fn settings_label() -> &'static str { t!("Параметры (Ctrl+,)", "Settings (Ctrl+,)") }

fn search_tabs_label() -> &'static str { t!("Поиск вкладок (Ctrl+P)", "Search tabs (Ctrl+P)") }

/// How wide the tabs are: chosen by the folder name or one width for all, and the limits (ids 93..=106; px at 100 %).
unsafe fn tab_width_menu(m: HMENU) {
    use settings::{TAB_FIXED_PRESETS, TAB_MAX_PRESETS, TAB_MIN_PRESETS};
    unsafe {
        let wm = CreatePopupMenu();
        menu::item(wm, 93, "\u{E8A9}", t!("Адаптивная: по длине имени папки", "Adaptive: follows the folder name"), settings::tab_adaptive());
        menu::item(wm, 94, "\u{E8A9}", t!("Фиксированная: одна ширина для всех", "Fixed: one width for all tabs"), !settings::tab_adaptive());
        menu::sep(wm);
        let presets = |first: usize, list: &[i32; 4], now: i32| {
            let sub = CreatePopupMenu();
            for (k, px) in list.iter().enumerate() { menu::item(sub, first + k, "\u{E8A9}", &format!("{px} px"), now == *px); }
            sub
        };
        menu::submenu(wm, "\u{E8A9}", t!("Минимальная ширина (адаптивная)", "Minimum width (adaptive)"), presets(95, &TAB_MIN_PRESETS, settings::tab_min()));
        menu::submenu(wm, "\u{E8A9}", t!("Максимальная ширина (длинные имена)", "Maximum width (long names)"), presets(99, &TAB_MAX_PRESETS, settings::tab_max()));
        menu::submenu(wm, "\u{E8A9}", t!("Ширина при фиксированной", "Width when fixed"), presets(103, &TAB_FIXED_PRESETS, settings::tab_fixed()));
        menu::submenu(m, "\u{E8A9}", t!("Ширина вкладок", "Tab width"), wm);
    }
}

/// Tab export / import (ids 87..=90) and, with `search`, the tab search (91): shared by the tab menu and the Settings menu.
/// `flat`: the width choices are listed right here under headings (Settings), not in three more submenus (the tab menu).
unsafe fn tab_tools(m: HMENU, search: bool, flat: bool) {
    unsafe {
        if search { menu::item(m, 91, "\u{E721}", t!("Поиск вкладок (Ctrl+P)", "Search tabs (Ctrl+P)"), false); }
        menu::item(m, 87, "\u{EDE1}", t!("Экспорт вкладок в файл…", "Export tabs to a file…"), false);
        menu::item(m, 88, "\u{E8C8}", t!("Копировать пути всех вкладок", "Copy all tab paths"), false);
        menu::item(m, 89, "\u{E8B5}", t!("Импорт вкладок из файла…", "Import tabs from a file…"), false);
        menu::item(m, 90, "\u{E77F}", t!("Импорт вкладок из буфера обмена", "Import tabs from the clipboard"), false);
        menu::sep(m);
        if flat { tab_width_flat(m) } else { tab_width_menu(m) }
    }
}

/// The tab widths of the Settings menu: one list with a heading over each group of choices (ids 93..=106).
unsafe fn tab_width_flat(m: HMENU) {
    use settings::{TAB_FIXED_PRESETS, TAB_MAX_PRESETS, TAB_MIN_PRESETS};
    unsafe {
        menu::item(m, 93, "\u{E8A9}", t!("Адаптивная: по длине имени папки", "Adaptive: follows the folder name"), settings::tab_adaptive());
        menu::item(m, 94, "\u{E8A9}", t!("Фиксированная: одна ширина для всех", "Fixed: one width for all tabs"), !settings::tab_adaptive());
        let group = |title: &str, first: usize, list: &[i32; 4], now: i32| {
            menu::sep(m);
            menu::item_off(m, 0, "\u{E8A9}", title);
            for (k, px) in list.iter().enumerate() { menu::item(m, first + k, "\u{E8A9}", &format!("{px} px"), now == *px); }
        };
        group(t!("Минимальная ширина (адаптивная)", "Minimum width (adaptive)"), 95, &TAB_MIN_PRESETS, settings::tab_min());
        group(t!("Максимальная ширина (длинные имена)", "Maximum width (long names)"), 99, &TAB_MAX_PRESETS, settings::tab_max());
        group(t!("Ширина при фиксированной", "Width when fixed"), 103, &TAB_FIXED_PRESETS, settings::tab_fixed());
    }
}

// ---------- view, thumbnail size and settings ----------

/// The cell of the thumbnail view: the picture plus the lines of the name under it, so the text is never cut off
/// (it was: the cell kept room for one line while Windows wraps a name over two).
fn apply_thumb_layout(list: HWND) {
    use windows_sys::Win32::Graphics::Gdi::{GetDC, GetTextMetricsW, ReleaseDC, SelectObject, TEXTMETRICW};
    unsafe {
        let dc = GetDC(list);
        let old = SelectObject(dc, SendMessageW(list, WM_GETFONT, 0, 0) as _);
        let mut tm: TEXTMETRICW = std::mem::zeroed();
        GetTextMetricsW(dc, &mut tm);
        SelectObject(dc, old);
        ReleaseDC(list, dc);
        let line = (tm.tmHeight + tm.tmExternalLeading).max(ui::sc(16));
        let (edge, lines) = (thumb(), settings::label_lines());
        let (cx, cy) = (edge + ui::sc(28), edge + lines * line + ui::sc(22));
        // one line: a long name ends in "..."; two lines: it wraps
        let style = GetWindowLongPtrW(list, GWL_STYLE);
        let wanted = if lines == 1 { style | LVS_NOLABELWRAP as isize } else { style & !(LVS_NOLABELWRAP as isize) };
        if wanted != style { SetWindowLongPtrW(list, GWL_STYLE, wanted); }
        put(list, LVM_SETICONSPACING, 0, ((cy as isize) << 16) | (cx as isize & 0xFFFF));
    }
}

/// A fresh image list of the current thumbnail size; every picture made before is dropped and asked for again.
fn thumb_images_new() {
    let (list, old) = ST.with_borrow(|st| (st.list, st.himl));
    let himl = unsafe { ImageList_Create(thumb(), thumb(), ILC_COLOR32, 64, 64) };
    put(list, LVM_SETIMAGELIST, LVSIL_NORMAL as usize, himl as isize);
    if old != 0 { unsafe { ImageList_Destroy(old as _) }; }
    ST.with_borrow_mut(|st| { st.himl = himl as isize; st.rows.iter_mut().for_each(|r| r.thumb = -2); });
    THUMB_CACHE.with_borrow_mut(|c| c.clear());
    GEN.fetch_add(1, Relaxed);
    sh::thumb_clear();
}

/// How many pictures the cache keeps: about 128 MB of them, whatever their size.
fn thumb_cap() -> usize {
    let e = thumb().max(1) as usize;
    ((128usize << 20) / (e * e * 4)).clamp(300, 4000)
}

/// A picture a worker made: into the image list and the cache, and onto the row that asked if it is still where it was.
fn thumb_store(d: &ThumbDone) {
    if d.bmp == 0 || d.edge != thumb() || !ST.with_borrow(|st| st.thumbs) { return; }
    let full = THUMB_CACHE.with_borrow(|c| c.len()) >= thumb_cap();
    if full { thumb_images_new(); } // too many: start over rather than grow without end
    let (list, himl) = ST.with_borrow(|st| (st.list, st.himl));
    let idx = unsafe { ImageList_Add(himl as _, d.bmp as _, ptr::null_mut()) };
    if idx < 0 { return; }
    THUMB_CACHE.with_borrow_mut(|c| { c.insert(d.path.clone(), (idx, d.time, d.size)); });
    let row = ST.with_borrow_mut(|st| {
        if d.era != GEN.load(Relaxed) { return None; } // another listing since: the cache serves the rows that come back
        let dir = st.dir.clone();
        (d.row < st.rows.len() && !st.rows[d.row].hdr && dir.join(&st.rows[d.row].name) == d.path).then(|| { st.rows[d.row].thumb = idx; d.row })
    });
    match row {
        Some(i) => { put(list, LVM_REDRAWITEMS, i, i as isize); }
        None if full => unsafe { InvalidateRect(list, ptr::null(), 0); }, // the rows ask again
        None => {}
    }
}

/// Details or thumbnails; the choice is remembered for the next window.
fn set_view(h: HWND, on: bool) {
    if this_pc(&cur_dir()) && !ui::searching() { return; }
    let (list, was) = ST.with_borrow_mut(|st| { let was = st.thumbs; st.thumbs = on; (st.list, was) });
    if was == on { return; }
    THUMBS.store(on, Relaxed);
    remember_view();
    ui::row_height(list, !on);
    put(list, LVM_SETVIEW, if on { LV_VIEW_ICON } else { LV_VIEW_DETAILS } as usize, 0);
    if !ui::searching() { reload(h); return; }
    // search results stay: only their pictures are asked for again
    ST.with_borrow_mut(|st| st.rows.iter_mut().filter(|r| !r.hdr).for_each(|r| r.thumb = -2));
    reset_thumbs();
    unsafe { InvalidateRect(list, ptr::null(), 1) };
}

fn toggle_view(h: HWND) {
    let on = ST.with_borrow(|st| st.thumbs);
    set_view(h, !on);
}

/// A new thumbnail size (px, rounded into the allowed range).
fn set_thumb_size(v: i32) {
    let v = settings::clamp_thumb(v);
    if v == settings::thumb_size() { return; }
    settings::set_thumb_size(v);
    thumb_images_new();
    let list = ST.with_borrow(|st| st.list);
    apply_thumb_layout(list);
    unsafe { InvalidateRect(list, ptr::null(), 1) };
}

/// Ctrl + wheel over the thumbnails, and the menu's Larger / Smaller: one step up (1) or down (-1).
fn thumb_zoom(dir: i32) { set_thumb_size(settings::thumb_size() + dir.signum() * settings::THUMB_STEP); }

/// The thumbnail, label and row options, shared by the View menu and the Settings menu. Item ids 51..=67 (settings_action; 68..=71 are the sort and open options of the Settings menu).
fn view_options(m: HMENU) {
    use settings::{ROW_HEIGHTS, THUMB_DEFAULT, THUMB_MAX, THUMB_MIN, THUMB_PRESETS};
    let edge = settings::thumb_size();
    unsafe {
        let sizes = CreatePopupMenu();
        menu::item_off(sizes, 0, "\u{E91B}", &tf!("Сейчас: {} px", "Now: {} px", edge));
        menu::sep(sizes);
        let names = [t!("Маленькие", "Small"), t!("Средние", "Medium"), t!("Крупные", "Large"), t!("Очень крупные", "Extra large"), t!("Огромные", "Huge")];
        for (k, px) in THUMB_PRESETS.iter().enumerate() { menu::item(sizes, 51 + k, "\u{E91B}", &format!("{} ({px} px)", names[k]), edge == *px); }
        menu::sep(sizes);
        let (up, down) = (t!("Крупнее (Ctrl + колесо вверх)", "Larger (Ctrl + wheel up)"), t!("Мельче (Ctrl + колесо вниз)", "Smaller (Ctrl + wheel down)"));
        if edge < THUMB_MAX { menu::item(sizes, 56, "\u{E710}", up, false) } else { menu::item_off(sizes, 56, "\u{E710}", up) }
        if edge > THUMB_MIN { menu::item(sizes, 57, "\u{E738}", down, false) } else { menu::item_off(sizes, 57, "\u{E738}", down) }
        menu::item(sizes, 58, "\u{E777}", &tf!("По умолчанию ({} px)", "Default ({} px)", THUMB_DEFAULT), false);
        menu::submenu(m, "\u{E91B}", t!("Размер эскизов", "Thumbnail size"), sizes);

        let lines = CreatePopupMenu();
        menu::item(lines, 59, "\u{E8D2}", t!("1 строка", "1 line"), settings::label_lines() == 1);
        menu::item(lines, 60, "\u{E8D2}", t!("2 строки", "2 lines"), settings::label_lines() == 2);
        menu::submenu(m, "\u{E8D2}", t!("Имя под эскизом", "Name under a thumbnail"), lines);

        let rows = CreatePopupMenu();
        let names = [t!("Компактная", "Compact"), t!("Обычная", "Normal"), t!("Свободная", "Comfortable")];
        for (k, px) in ROW_HEIGHTS.iter().enumerate() { menu::item(rows, 61 + k, "\u{E8FD}", names[k], settings::row_height() == *px); }
        menu::submenu(m, "\u{E8FD}", t!("Высота строк (таблица)", "Row height (details)"), rows);
        menu::item(m, 92, "\u{E8B9}", t!("Папки: 4 случайные картинки из содержимого", "Folders show 4 random pictures from inside"), settings::folder_preview());

        menu::sep(m);
        menu::item(m, 67, "\u{E72C}", t!("Пересоздать эскизы", "Rebuild thumbnails"), false);
    }
}

/// The View button: Details / Thumbnails and their options.
fn view_menu(h: HWND) {
    let thumbs = ST.with_borrow(|st| st.thumbs);
    unsafe {
        let m = CreatePopupMenu();
        menu::item(m, 65, "\u{E8FD}", t!("Таблица", "Details"), !thumbs);
        menu::item(m, 66, "\u{E80A}", t!("Эскизы", "Thumbnails"), thumbs);
        menu::sep(m);
        view_options(m);
        let id = menu::track(h, m);
        if id != 0 { settings_action(h, id); }
    }
}

fn natural_label() -> &'static str {
    t!("Естественная сортировка имён (файл2 раньше файл10)", "Natural sort of names (file2 before file10)", ja: "名前を自然順で並べ替え (file2 → file10)", pt: "Ordem natural dos nomes (file2 antes de file10)", zh: "名称自然排序 (file2 在 file10 之前)", es: "Orden natural de nombres (file2 antes de file10)", de: "Natürliche Namenssortierung (file2 vor file10)", fr: "Tri naturel des noms (file2 avant file10)")
}

/// The Settings menu: the gear in the toolbar, "Settings" in the folder menu, Ctrl+,. Every entry once, at most one submenu deep.
fn settings_menu() -> HMENU {
    unsafe {
        let s = CreatePopupMenu();
        // how folders open and list
        menu::item(s, 50, "\u{E81C}", t!("Восстанавливать вкладки при запуске", "Restore last session on start"), settings::restore_session());
        menu::item(s, 68, "\u{E8D2}", natural_label(), settings::natural_sort());
        menu::item(s, 83, "\u{E7B3}", t!("Показывать скрытые файлы и папки (Ctrl+H)", "Show hidden files and folders (Ctrl+H)"), settings::show_hidden());
        let open = CreatePopupMenu();
        let mode = settings::open_mode();
        menu::item(open, 69, "\u{E8E5}", t!("Авто: программа, выбранная в Windows, иначе встроенный просмотр", "Auto: the program chosen in Windows, else the built-in viewer"), mode == settings::OpenMode::Auto);
        menu::item(open, 70, "\u{E8E5}", t!("Всегда программа Windows по умолчанию", "Always the Windows default program"), mode == settings::OpenMode::System);
        menu::item(open, 71, "\u{E8E5}", t!("Всегда встроенный просмотр (картинки, .zip как папка)", "Always the built-in viewer (pictures, .zip as a folder)"), mode == settings::OpenMode::Builtin);
        menu::submenu(s, "\u{E8E5}", t!("Открытие картинок и .zip", "Open pictures and .zip with"), open);
        menu::sep(s);
        // what a folder starts with
        let def = settings::default_view();
        let sort = CreatePopupMenu();
        let cols = [t!("По имени", "Name"), t!("По дате изменения", "Date modified"), t!("По типу", "Type"), t!("По размеру", "Size")];
        for (c, name) in cols.into_iter().enumerate() { menu::item(sort, 73 + c, "\u{E8CB}", name, def.col == c); }
        menu::sep(sort);
        menu::item(sort, 77, "\u{E74A}", t!("По возрастанию", "Ascending"), def.asc);
        menu::item(sort, 78, "\u{E74B}", t!("По убыванию", "Descending"), !def.asc);
        menu::submenu(s, "\u{E8CB}", t!("Сортировка по умолчанию", "Default sort"), sort);
        let view = CreatePopupMenu();
        menu::item(view, 79, "\u{E8FD}", t!("Таблица", "Details"), !def.thumbs);
        menu::item(view, 80, "\u{E80A}", t!("Эскизы", "Thumbnails"), def.thumbs);
        menu::submenu(s, "\u{E80A}", t!("Вид по умолчанию", "Default view"), view);
        menu::item(s, 72, "\u{E81C}", t!("Запоминать вид каждой папки", "Remember sort and view of each folder"), settings::remember_views());
        menu::item(s, 81, "\u{E74E}", t!("Сделать текущий вид видом по умолчанию", "Use this folder's sort and view as default"), false);
        menu::item(s, 82, "\u{E777}", t!("Применить вид по умолчанию ко всем папкам", "Apply the default to all folders"), false);
        menu::sep(s);
        // search and tabs
        let scope = CreatePopupMenu();
        scope_items(scope);
        menu::submenu(s, "\u{E721}", t!("Область поиска", "Search scope"), scope);
        let tabs = CreatePopupMenu();
        tab_tools(tabs, true, true);
        menu::submenu(s, "\u{E8A7}", t!("Вкладки", "Tabs"), tabs);
        menu::sep(s);
        // thumbnails and rows
        view_options(s);
        menu::sep(s);
        menu::item(s, 64, "\u{E777}", t!("Сбросить параметры", "Reset settings"), false);
        s
    }
}

fn settings_popup(h: HWND) {
    let id = unsafe { menu::track(h, settings_menu()) };
    if id != 0 { settings_action(h, id); }
}

/// What the View and Settings menus do (ids 50..=SETTINGS_LAST).
fn settings_action(h: HWND, id: i32) {
    let list = ST.with_borrow(|st| st.list);
    let redraw = |list: HWND| unsafe { InvalidateRect(list, ptr::null(), 1) };
    match id {
        50 => settings::set_restore_session(!settings::restore_session()),
        51..=55 => { set_view(h, true); set_thumb_size(settings::THUMB_PRESETS[id as usize - 51]); }
        56 => { set_view(h, true); thumb_zoom(1); }
        57 => { set_view(h, true); thumb_zoom(-1); }
        58 => { set_view(h, true); set_thumb_size(settings::THUMB_DEFAULT); }
        59 | 60 => { settings::set_label_lines(id - 58); apply_thumb_layout(list); redraw(list); }
        61..=63 => {
            settings::set_row_height(settings::ROW_HEIGHTS[id as usize - 61]);
            ui::row_height(list, !ST.with_borrow(|st| st.thumbs));
            redraw(list);
        }
        64 => {
            settings::reset();
            thumb_images_new();
            apply_thumb_layout(list);
            ui::row_height(list, !ST.with_borrow(|st| st.thumbs));
            default_changed(h);
        }
        65 => set_view(h, false),
        66 => set_view(h, true),
        67 => { thumb_images_new(); redraw(list); }
        68 => { settings::set_natural_sort(!settings::natural_sort()); reload(h); } // the rows sort again
        69..=71 => settings::set_open_mode([settings::OpenMode::Auto, settings::OpenMode::System, settings::OpenMode::Builtin][id as usize - 69]),
        72 => { settings::set_remember_views(!settings::remember_views()); default_changed(h); }
        73..=80 => {
            let mut v = settings::default_view();
            match id { 73..=76 => v.col = id as usize - 73, 77 | 78 => v.asc = id == 77, _ => v.thumbs = id == 80 }
            settings::set_default_view(v);
            default_changed(h);
        }
        81 => if !this_pc(&cur_dir()) { settings::set_default_view(current_view()) },
        82 => { folder_view::forget_all(); default_changed(h); }
        83 => { settings::set_show_hidden(!settings::show_hidden()); if !ui::searching() { reload(h); } }
        84..=86 => set_scope(h, finder::Scope::from_u8((id - 84) as u8)),
        87 => tabs_export(h),
        88 => { tabio::clip_write(h as _, &tabs_text()); }
        89 => tabs_import_file(h),
        90 => match tabio::clip_read(h as _) { Some(t) => tabs_import(h, &t), None => warn(h, t!("В буфере обмена нет текста", "No text on the clipboard")) },
        91 => unsafe { tabsearch::open(h) },
        92 => { settings::set_folder_preview(!settings::folder_preview()); thumb_images_new(); redraw(list); } // the folders' pictures are asked for again
        93 | 94 => { settings::set_tab_adaptive(id == 93); tabs_relayout(); }
        95..=98 => { settings::set_tab_min(settings::TAB_MIN_PRESETS[id as usize - 95]); tabs_relayout(); }
        99..=102 => { settings::set_tab_max(settings::TAB_MAX_PRESETS[id as usize - 99]); tabs_relayout(); }
        103..=106 => { settings::set_tab_fixed(settings::TAB_FIXED_PRESETS[id as usize - 103]); tabs_relayout(); }
        _ => {}
    }
}

/// The tab width settings changed: the bar is laid out again.
fn tabs_relayout() {
    let tab = ST.with_borrow(|st| st.tab);
    if !tab.is_null() { unsafe { InvalidateRect(tab, ptr::null(), 0) }; }
}

/// The default sort or view changed: a folder without its own takes it at once.
fn default_changed(h: HWND) {
    let dir = cur_dir();
    if this_pc(&dir) || ui::searching() { return; }
    use_view(view_of(&dir));
    reload(h);
}

/// Address box in search mode: empty, a grey hint says what typing does (a "?" in front still works, for those used to it).
fn search_focus() {
    let edit = ST.with_borrow(|st| st.edit);
    ui::set_asking(true);
    unsafe {
        SetWindowTextW(edit, w("").as_ptr());
        scope_hint();
        SetFocus(edit);
    }
    ui::set_asking(true); // SetFocus ran the focus handlers; the box is still taking a search
    unsafe { InvalidateRect(ST.with_borrow(|st| st.tab), ptr::null(), 0) }; // the pill's magnifier
}

/// Wallpaper for the desktop window.
mod wall {
    use windows_sys::Win32::{Foundation::RECT, Graphics::Gdi::*, UI::WindowsAndMessaging::{IMAGE_BITMAP, LR_LOADFROMFILE, LoadImageW}};

    /// The part of a bw x bh picture that "fill" shows on a cw x ch screen: centered, cropped to the screen's aspect.
    /// (x, y, w, h) in the picture.
    pub fn fill_src(bw: i32, bh: i32, cw: i32, ch: i32) -> (i32, i32, i32, i32) {
        let (sw, sh) = if bw as i64 * ch as i64 > bh as i64 * cw as i64 { (bh * cw / ch.max(1), bh) } else { (bw, bw * ch / cw.max(1)) };
        ((bw - sw) / 2, (bh - sh) / 2, sw, sh)
    }

    /// Every monitor's rectangle, relative to the virtual screen's top-left (vx, vy).
    pub fn monitors(vx: i32, vy: i32) -> Vec<RECT> {
        unsafe extern "system" fn each(_: HMONITOR, _: HDC, r: *mut RECT, lp: isize) -> i32 {
            unsafe { (*(lp as *mut Vec<RECT>)).push(*r) };
            1
        }
        let mut v: Vec<RECT> = Vec::new();
        unsafe { EnumDisplayMonitors(std::ptr::null_mut(), std::ptr::null(), Some(each), &mut v as *mut _ as isize) };
        v.iter().map(|r| RECT { left: r.left - vx, top: r.top - vy, right: r.right - vx, bottom: r.bottom - vy }).collect()
    }

    /// The BMP for the whole virtual screen (vx, vy, cw x ch): scaled with "fill" onto each monitor on its own, so a second
    /// monitor of another size or aspect gets a whole picture too. 0 = no wallpaper file.
    pub fn load(vx: i32, vy: i32, cw: i32, ch: i32) -> isize {
        let Ok(base) = std::env::var("LOCALAPPDATA") else { return 0 };
        let path: Vec<u16> = format!(r"{base}\rs-shell\wallpaper.bmp").encode_utf16().chain([0]).collect();
        unsafe {
            let src = LoadImageW(std::ptr::null_mut(), path.as_ptr(), IMAGE_BITMAP, 0, 0, LR_LOADFROMFILE);
            if src.is_null() { return 0; }
            let mut bm: BITMAP = std::mem::zeroed();
            GetObjectW(src, size_of::<BITMAP>() as i32, &mut bm as *mut _ as _);
            let screen = GetDC(std::ptr::null_mut());
            let dst = CreateCompatibleBitmap(screen, cw, ch);
            let (sdc, ddc) = (CreateCompatibleDC(screen), CreateCompatibleDC(screen));
            let (o1, o2) = (SelectObject(sdc, src), SelectObject(ddc, dst));
            PatBlt(ddc, 0, 0, cw, ch, BLACKNESS); // the gaps between monitors of different heights
            SetStretchBltMode(ddc, HALFTONE);
            let mut mons = monitors(vx, vy);
            if mons.is_empty() { mons.push(RECT { left: 0, top: 0, right: cw, bottom: ch }); }
            for m in mons {
                let (mw, mh) = (m.right - m.left, m.bottom - m.top);
                let (sx, sy, sw, sh) = fill_src(bm.bmWidth, bm.bmHeight, mw, mh);
                StretchBlt(ddc, m.left, m.top, mw, mh, sdc, sx, sy, sw, sh, SRCCOPY);
            }
            SelectObject(sdc, o1); SelectObject(ddc, o2);
            DeleteDC(sdc); DeleteDC(ddc); ReleaseDC(std::ptr::null_mut(), screen); DeleteObject(src);
            dst as isize
        }
    }

    #[cfg(test)]
    mod tests {
        #[test]
        fn fill_crops_to_the_screen_aspect() {
            assert_eq!(super::fill_src(1920, 1080, 1920, 1080), (0, 0, 1920, 1080));
            assert_eq!(super::fill_src(1920, 1080, 1080, 1080), (420, 0, 1080, 1080)); // square screen: the sides go
            assert_eq!(super::fill_src(1920, 1080, 2560, 1080), (0, 135, 1920, 810)); // ultrawide: top and bottom go
            assert_eq!(super::fill_src(100, 100, 0, 0).2, 100); // no division by zero
        }
    }

    pub fn paint(dc: HDC, bmp: isize, cw: i32, ch: i32) {
        unsafe {
            let m = CreateCompatibleDC(dc);
            let old = SelectObject(m, bmp as _);
            BitBlt(dc, 0, 0, cw, ch, m, 0, 0, SRCCOPY);
            SelectObject(m, old);
            DeleteDC(m);
        }
    }
}

/// Shell integration through COM (windows crate): file operations, context menu, drag and drop.
mod sh {
    use std::{cell::RefCell, ffi::c_void, os::windows::ffi::OsStrExt, path::PathBuf};
    use windows::{core::*, Win32::{Foundation::*, System::{Com::*, DataExchange::{IsClipboardFormatAvailable, RegisterClipboardFormatW}, Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalUnlock}, Ole::*, SystemServices::MODIFIERKEYS_FLAGS}, UI::{Shell::{Common::ITEMIDLIST, *}, WindowsAndMessaging::*}}};

    #[derive(Clone, Copy)]
    pub enum Op { Copy, Move, Delete, Erase } // Delete: into the bin. Erase: for good, the shell asks first

    /// [user Desktop, public Desktop] (the user one may be redirected, e.g. to OneDrive).
    pub fn desktop_dirs() -> Vec<PathBuf> {
        [&FOLDERID_Desktop, &FOLDERID_PublicDesktop].iter().filter_map(|id| unsafe {
            let p = SHGetKnownFolderPath(*id, KF_FLAG_DEFAULT, None).ok()?;
            let s = p.to_string().ok();
            CoTaskMemFree(Some(p.0 as *const c_void));
            s.map(PathBuf::from)
        }).collect()
    }

    /// A known folder where Windows says it is (it may be moved to another drive).
    pub fn known_dir(id: &GUID) -> Option<PathBuf> {
        unsafe {
            let p = SHGetKnownFolderPath(id, KF_FLAG_DEFAULT, None).ok()?;
            let s = p.to_string().ok();
            CoTaskMemFree(Some(p.0 as *const c_void));
            s.map(PathBuf::from)
        }
    }

    pub fn init() { unsafe { let _ = OleInitialize(None); } }

    // ---------- phones, cameras and other portable (MTP) devices ----------
    // They are not drives: Windows shows them under This PC through the shell. Their folders get readable paths here
    // ("Portable devices\Nothing Phone\Internal storage\DCIM"), mapped to the shell's own items. Their parsing names do not survive
    // SHCreateItemFromParsingName on some phones: the storage folder then never opened (#319).

    pub const PORTABLE: &str = "Portable devices";

    thread_local! {
        static ITEMS: RefCell<std::collections::HashMap<PathBuf, IShellItem>> = RefCell::new(std::collections::HashMap::new());
    }

    pub fn is_portable(p: &PathBuf) -> bool { p.starts_with(PORTABLE) }

    unsafe fn name_of(it: &IShellItem, sigdn: SIGDN) -> Option<String> {
        unsafe {
            let p = it.GetDisplayName(sigdn).ok()?;
            let s = p.to_string().ok();
            CoTaskMemFree(Some(p.0 as *const c_void));
            s
        }
    }

    /// None when the folder cannot be opened (the device is gone).
    unsafe fn children(parent: &IShellItem) -> Option<Vec<IShellItem>> { unsafe {
        let mut out = vec![];
        let en: IEnumShellItems = parent.BindToHandler(None, &BHID_EnumItems).ok()?;
        loop {
            let mut got = [None];
            let mut n = 0;
            if en.Next(&mut got, Some(&mut n)).is_err() || n == 0 { break; }
            if let Some(it) = got[0].take() { out.push(it); }
        }
        Some(out)
    } }

    /// The devices under This PC that are not drives (no file-system path): phones, cameras, media players.
    pub fn portable_devices() -> Vec<String> {
        unsafe {
            let Ok(pc) = SHGetKnownFolderItem::<IShellItem>(&FOLDERID_ComputerFolder, KF_FLAG_DEFAULT, None) else { return vec![] };
            children(&pc).unwrap_or_default().iter().filter_map(|it| {
                use windows::Win32::System::SystemServices::{SFGAO_FILESYSANCESTOR, SFGAO_FILESYSTEM, SFGAO_FOLDER};
                let a = it.GetAttributes(SFGAO_FOLDER | SFGAO_FILESYSTEM | SFGAO_FILESYSANCESTOR).ok()?.0;
                // drives and known folders carry a file-system path or contain one; a device has neither
                if a & SFGAO_FOLDER.0 == 0 || a & (SFGAO_FILESYSTEM.0 | SFGAO_FILESYSANCESTOR.0) != 0 { return None; }
                let parse = name_of(it, SIGDN_DESKTOPABSOLUTEPARSING)?;
                if !parse.contains(r"\\?\") { return None; } // device paths (\\?\usb#..., \\?\swd#wpdbusenum#...), not shell folders like Network
                let shown = name_of(it, SIGDN_NORMALDISPLAY)?;
                ITEMS.with_borrow_mut(|m| m.insert(PathBuf::from(PORTABLE).join(&shown), it.clone()));
                Some(shown)
            }).collect()
        }
    }

    /// The rows of a portable-device folder: (name, is folder). None when the device is gone.
    pub fn portable_rows(dir: &PathBuf) -> Option<Vec<(String, bool)>> {
        if dir.as_os_str() == PORTABLE {
            return Some(portable_devices().into_iter().map(|n| (n, true)).collect());
        }
        let it = ITEMS.with_borrow(|m| m.get(dir).cloned()).or_else(|| { portable_devices(); ITEMS.with_borrow(|m| m.get(dir).cloned()) })?;
        unsafe {
            Some(children(&it)?.iter().filter_map(|c| {
                let shown = name_of(c, SIGDN_NORMALDISPLAY)?;
                use windows::Win32::System::SystemServices::SFGAO_FOLDER;
                let folder = c.GetAttributes(SFGAO_FOLDER).is_ok_and(|a| a.0 & SFGAO_FOLDER.0 != 0);
                ITEMS.with_borrow_mut(|m| m.insert(dir.join(&shown), c.clone()));
                Some((shown, folder))
            }).collect())
        }
    }

    /// Opens a file on a device with its default app (the shell copies it out first, as Explorer does).
    pub fn open_portable(h: *mut c_void, p: &PathBuf) -> Result<()> {
        let it = ITEMS.with_borrow(|m| m.get(p).cloned()).ok_or(Error::empty())?;
        unsafe {
            let pidl = SHGetIDListFromObject(&it)?;
            let mut ei = SHELLEXECUTEINFOW { cbSize: size_of::<SHELLEXECUTEINFOW>() as u32, fMask: SEE_MASK_IDLIST, hwnd: HWND(h), lpIDList: pidl as *mut c_void, nShow: SW_SHOWNORMAL.0, ..Default::default() };
            let r = ShellExecuteExW(&mut ei);
            CoTaskMemFree(Some(pidl as *const c_void));
            r
        }
    }

    fn wide(p: &PathBuf) -> Vec<u16> { p.as_os_str().encode_wide().chain([0]).collect() }

    /// The shell item of a path: a file, or something on a phone (listed before).
    fn item(p: &PathBuf) -> Result<IShellItem> {
        match ITEMS.with_borrow(|m| m.get(p).cloned()) {
            Some(it) => Ok(it),
            None => unsafe { SHCreateItemFromParsingName(PCWSTR(wide(p).as_ptr()), None) },
        }
    }

    /// Pastes what is on the clipboard but has no path: files copied from a phone (#160).
    pub fn paste_items(h: *mut c_void, to: &PathBuf) -> Result<()> {
        unsafe {
            let fo: IFileOperation = CoCreateInstance(&FileOperation, None, CLSCTX_ALL)?;
            fo.SetOwnerWindow(HWND(h))?;
            fo.SetOperationFlags(FOF_ALLOWUNDO | FOF_NOCONFIRMMKDIR)?; // a taken name is asked about, like Explorer (#433)
            fo.CopyItems(&OleGetClipboard()?, &item(to)?)?;
            fo.PerformOperations()
        }
    }

    /// Copy / move into `to`, or recycle. Must not be called while ST is borrowed (the shell pumps messages).
    /// A name that is taken in `to` gets Explorer's own box (replace, skip, decide for each); a copy into the folder it came
    /// from still becomes "name - Copy". Renaming every clash on the quiet doubled folders and left the old file under the
    /// name people open (#433).
    pub fn fileop(h: *mut c_void, op: Op, from: &[PathBuf], to: &PathBuf) -> Result<()> {
        unsafe {
            let fo: IFileOperation = CoCreateInstance(&FileOperation, None, CLSCTX_ALL)?;
            fo.SetOwnerWindow(HWND(h))?;
            fo.SetOperationFlags(match op {
                Op::Delete => FOF_ALLOWUNDO,
                Op::Erase => FILEOPERATION_FLAGS(0), // no undo and no FOF_NOCONFIRMATION: Windows' "delete permanently?" box
                _ => FOF_ALLOWUNDO | FOF_NOCONFIRMMKDIR,
            })?;
            let dest = if matches!(op, Op::Delete | Op::Erase) { None } else { Some(item(to)?) };
            for p in from {
                let it = item(p)?;
                match (op, &dest) {
                    (Op::Copy, Some(d)) => fo.CopyItem(&it, d, PCWSTR::null(), None)?,
                    (Op::Move, Some(d)) => fo.MoveItem(&it, d, PCWSTR::null(), None)?,
                    _ => fo.DeleteItem(&it, None)?,
                }
            }
            fo.PerformOperations()
        }
    }

    /// Rename through the shell: a file in use gets its "Try again" box and a taken name is asked about (#385).
    /// Like `fileop`, not while ST is borrowed.
    pub fn rename(h: *mut c_void, from: &PathBuf, new: &str) -> Result<()> {
        unsafe {
            let fo: IFileOperation = CoCreateInstance(&FileOperation, None, CLSCTX_ALL)?;
            fo.SetOwnerWindow(HWND(h))?;
            fo.SetOperationFlags(FOF_ALLOWUNDO)?;
            fo.RenameItem(&item(from)?, PCWSTR(wide(&PathBuf::from(new)).as_ptr()), None)?;
            fo.PerformOperations()
        }
    }

    /// A thumbnail to make: the row that asked (`era` = which listing), its path, and what makes a picture stale (time, size).
    pub struct ThumbJob { pub era: u32, pub row: usize, pub path: PathBuf, pub dir: bool, pub time: u64, pub size: u64, pub edge: i32 }
    // the newest job is taken first: what is on screen now is what the user waits for
    static QUEUE: std::sync::Mutex<Vec<ThumbJob>> = std::sync::Mutex::new(Vec::new());
    static WAKE: std::sync::Condvar = std::sync::Condvar::new();

    pub fn thumb_enqueue(job: ThumbJob) {
        QUEUE.lock().unwrap_or_else(|e| e.into_inner()).push(job);
        WAKE.notify_one();
    }

    /// Drops the jobs nobody waits for any more (another folder, another size).
    pub fn thumb_clear() { QUEUE.lock().unwrap_or_else(|e| e.into_inner()).clear(); }

    fn next_job() -> ThumbJob {
        let mut q = QUEUE.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if let Some(job) = q.pop() { return job; }
            q = WAKE.wait(q).unwrap_or_else(|e| e.into_inner());
        }
    }

    /// Background thumbnail loaders: a few workers, so one slow file (a big video, a dead share) does not hold up the rest.
    /// Each result is posted to the main window as a ThumbDone.
    pub fn start_thumbs(main: isize) {
        let workers = std::thread::available_parallelism().map_or(2, |n| n.get()).clamp(2, 4);
        for _ in 0..workers {
            std::thread::spawn(move || {
                unsafe { let _ = CoInitializeEx(None, COINIT_MULTITHREADED); }
                std::iter::repeat_with(next_job).for_each(|job| unsafe {
                    if job.era != super::GEN.load(std::sync::atomic::Ordering::Relaxed) { return; }
                    let bmp = make_thumb(&job.path, job.dir, job.edge).unwrap_or(0);
                    let done = Box::new(super::ThumbDone { era: job.era, row: job.row, path: job.path, time: job.time, size: job.size, edge: job.edge, bmp });
                    let raw = Box::into_raw(done);
                    if PostMessageW(Some(HWND(main as *mut c_void)), super::WM_THUMB, WPARAM(raw as usize), LPARAM(0)).is_err() {
                        let d = Box::from_raw(raw); // the window is gone
                        if d.bmp != 0 { windows_sys::Win32::Graphics::Gdi::DeleteObject(d.bmp as _); }
                    }
                });
            });
        }
    }

    /// The picture of a row, at most `edge` px square, as an HBITMAP the caller deletes: the shell's thumbnail, or the file
    /// type's icon for a folder, for a file without a picture and for a picture that could not be made, so a failure is
    /// never an empty cell.
    unsafe fn make_thumb(path: &PathBuf, dir: bool, edge: i32) -> Option<isize> {
        unsafe {
            // a folder with pictures in it shows some of them; without any (or when they cannot be read) it keeps its icon
            if dir && crate::settings::folder_preview() { if let Some(m) = folder_mosaic(path, edge) { return Some(m); } }
            let f = SHCreateItemFromParsingName::<_, _, IShellItemImageFactory>(PCWSTR(wide(path).as_ptr()), None).ok()?;
            let size = SIZE { cx: edge, cy: edge };
            let mut got = None;
            if !dir {
                // a file that is busy, or a handler that was not ready, often works a moment later
                for attempt in 0..3 {
                    if let Ok(b) = f.GetImage(size, SIIGBF_RESIZETOFIT) { got = Some(b); break; }
                    if attempt < 2 { std::thread::sleep(std::time::Duration::from_millis(150)); }
                }
            }
            let bmp = match got { Some(b) => b, None => f.GetImage(size, SIIGBF_ICONONLY).ok()? };
            let padded = pad(bmp.0, edge);
            windows_sys::Win32::Graphics::Gdi::DeleteObject(bmp.0 as _);
            (!padded.is_null()).then_some(padded as isize)
        }
    }

    /// Up to four pictures picked at random from inside the folder, as one `edge` x `edge` HBITMAP the caller deletes (see
    /// folder_thumb.rs). None when the folder has no picture the shell can make a thumbnail of.
    unsafe fn folder_mosaic(path: &PathBuf, edge: i32) -> Option<isize> {
        unsafe {
            let (cell, _, _) = crate::folder_thumb::geometry(edge);
            let mut cells = Vec::new();
            // a few more than four are tried: a picture that is damaged or too big to decode must not leave a hole
            for pic in crate::folder_thumb::pick(path, 8) {
                if cells.len() == 4 { break; }
                let Ok(f) = SHCreateItemFromParsingName::<_, _, IShellItemImageFactory>(PCWSTR(wide(&pic).as_ptr()), None) else { continue };
                // THUMBNAILONLY: a file type's icon in the middle of the mosaic would be no help
                let Ok(bmp) = f.GetImage(SIZE { cx: cell, cy: cell }, SIIGBF_RESIZETOFIT | SIIGBF_THUMBNAILONLY) else { continue };
                let read = crate::folder_thumb::read_pixels(bmp.0);
                windows_sys::Win32::Graphics::Gdi::DeleteObject(bmp.0 as _);
                if let Some(c) = read.and_then(|(w, h, px)| crate::folder_thumb::Cell::new(w, h, px)) { cells.push(c); }
            }
            if cells.is_empty() { return None; }
            let bmp = crate::folder_thumb::to_bitmap(&crate::folder_thumb::compose(&cells, edge), edge);
            (!bmp.is_null()).then_some(bmp as isize)
        }
    }

    /// The item's picture, at most `size` on a side, as an HBITMAP the caller deletes. Blocks: for worker threads.
    pub fn image(path: &PathBuf, size: i32) -> Option<isize> {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            let bmp = SHCreateItemFromParsingName::<_, _, IShellItemImageFactory>(PCWSTR(wide(path).as_ptr()), None)
                .and_then(|f| f.GetImage(SIZE { cx: size, cy: size }, SIIGBF_RESIZETOFIT));
            CoUninitialize();
            bmp.ok().map(|b| b.0 as isize)
        }
    }

    /// Centers `src` (any size up to `t`, 32-bit with alpha) on a transparent `t` x `t` bitmap: ImageList_Add needs exact sizes.
    unsafe fn pad(src: *mut c_void, t: i32) -> *mut c_void {
        use windows_sys::Win32::Graphics::Gdi::*;
        unsafe {
            let mut bm: BITMAP = std::mem::zeroed();
            GetObjectW(src as _, size_of::<BITMAP>() as i32, &mut bm as *mut _ as _);
            let mut bi: BITMAPINFO = std::mem::zeroed();
            bi.bmiHeader = BITMAPINFOHEADER { biSize: size_of::<BITMAPINFOHEADER>() as u32, biWidth: t, biHeight: -t, biPlanes: 1, biBitCount: 32, biCompression: BI_RGB, ..std::mem::zeroed() };
            let mut bits = std::ptr::null_mut();
            let dst = CreateDIBSection(std::ptr::null_mut(), &bi, DIB_RGB_COLORS, &mut bits, std::ptr::null_mut(), 0);
            if dst.is_null() { return std::ptr::null_mut(); }
            let (dc, sdc) = (CreateCompatibleDC(std::ptr::null_mut()), CreateCompatibleDC(std::ptr::null_mut()));
            let (o1, o2) = (SelectObject(dc, dst), SelectObject(sdc, src as _));
            BitBlt(dc, (t - bm.bmWidth) / 2, (t - bm.bmHeight) / 2, bm.bmWidth, bm.bmHeight, sdc, 0, 0, SRCCOPY);
            SelectObject(dc, o1); SelectObject(sdc, o2);
            DeleteDC(dc); DeleteDC(sdc);
            dst
        }
    }

    /// Puts `paths` on the system clipboard like Explorer: the shell's own data object plus the "Preferred DropEffect"
    /// marker (copy or cut), so Ctrl+V works in a real Explorer window and in other file managers.
    pub fn clip_set(h: *mut c_void, paths: &[PathBuf], cut: bool) -> Result<()> {
        unsafe {
            let data: IDataObject = ui(HWND(h), paths)?;
            let fmt = FORMATETC { cfFormat: RegisterClipboardFormatW(w!("Preferred DropEffect")) as u16, ptd: std::ptr::null_mut(), dwAspect: DVASPECT_CONTENT.0 as u32, lindex: -1, tymed: TYMED_HGLOBAL.0 as u32 };
            let hg = GlobalAlloc(GMEM_MOVEABLE, 4)?;
            *(GlobalLock(hg) as *mut u32) = if cut { DROPEFFECT_MOVE.0 } else { DROPEFFECT_COPY.0 };
            let _ = GlobalUnlock(hg);
            let med = STGMEDIUM { tymed: TYMED_HGLOBAL.0 as u32, u: STGMEDIUM_0 { hGlobal: hg }, pUnkForRelease: std::mem::ManuallyDrop::new(None) };
            data.SetData(&fmt, &med, true)?; // the data object owns the memory from here
            OleSetClipboard(&data)
        }
    }

    /// What is on the system clipboard as files: (paths, cut?). None = no files there.
    /// Something Paste can take: files, or shell items such as a phone's (#160). Without either it is greyed out (#438).
    pub fn can_paste() -> bool {
        unsafe { IsClipboardFormatAvailable(CF_HDROP.0 as u32).is_ok() || IsClipboardFormatAvailable(RegisterClipboardFormatW(w!("Shell IDList Array"))).is_ok() }
    }

    pub fn clip_get() -> Option<(Vec<PathBuf>, bool)> {
        unsafe {
            let o = OleGetClipboard().ok()?;
            let paths = hdrop_paths(&o).ok().filter(|p| !p.is_empty())?;
            let fmt = FORMATETC { cfFormat: RegisterClipboardFormatW(w!("Preferred DropEffect")) as u16, ptd: std::ptr::null_mut(), dwAspect: DVASPECT_CONTENT.0 as u32, lindex: -1, tymed: TYMED_HGLOBAL.0 as u32 };
            let cut = o.GetData(&fmt).ok().is_some_and(|mut m| {
                let p = GlobalLock(m.u.hGlobal) as *const u32;
                let v = if p.is_null() { 0 } else { *p };
                let _ = GlobalUnlock(m.u.hGlobal);
                ReleaseStgMedium(&mut m);
                v & DROPEFFECT_MOVE.0 != 0
            });
            Some((paths, cut))
        }
    }

    pub fn clip_clear() { unsafe { let _ = OleSetClipboard(None); } }

    struct Pidls(Vec<*mut ITEMIDLIST>);
    impl Drop for Pidls { fn drop(&mut self) { for p in &self.0 { unsafe { CoTaskMemFree(Some(*p as *const c_void)) }; } } }

    /// Shell menus, clipboard and drag data all use the same item binding.
    fn ui<T: Interface>(h: HWND, paths: &[PathBuf]) -> Result<T> {
        selection_ui(h, paths, super::desk())
    }

    fn selection_ui<T: Interface>(h: HWND, paths: &[PathBuf], desktop: bool) -> Result<T> {
        unsafe {
            let mut abs = Pidls(vec![]);
            for p in paths {
                abs.0.push(SHGetIDListFromObject(&item(p)?)?);
            }
            if desktop && paths.windows(2).any(|p| p[0].parent() != p[1].parent()) {
                // User and Public Desktop files have different filesystem parents. Binding a Public Desktop
                // child ID to the first item's folder can target another file with the same name.
                // Full PIDLs remain relative to their common virtual Desktop parent.
                let ids: Vec<*const ITEMIDLIST> = abs.0.iter().map(|p| p.cast_const()).collect();
                return SHGetDesktopFolder()?.GetUIObjectOf(h, &ids, None);
            }
            let parent: IShellFolder = SHBindToParent(abs.0[0], None)?;
            let kids: Vec<*const ITEMIDLIST> = abs.0.iter().map(|&p| ILFindLastID(p) as *const _).collect();
            parent.GetUIObjectOf(h, &kids, None)
        }
    }

    enum MenuMessages {
        Native(IContextMenu2),
        Themed(IContextMenu3),
    }

    thread_local! { static MENU_MESSAGES: RefCell<Option<MenuMessages>> = const { RefCell::new(None) }; }

    /// Forward popup initialization and drawing back to the Shell, including dynamic submenus.
    /// The opt-in palette also needs the V3 result for native menu mnemonics.
    pub fn menu_msg(m: u32, wp: usize, lp: isize) -> Option<isize> {
        let handled = if matches!(m, super::WM_DRAWITEM | super::WM_MEASUREITEM) { 1 } else { 0 };
        MENU_MESSAGES.with_borrow(|c| unsafe {
            match c.as_ref()? {
                MenuMessages::Themed(cm) => {
                    let mut result = LRESULT(handled);
                    cm.HandleMenuMsg2(m, WPARAM(wp), LPARAM(lp), Some(&mut result)).ok()?;
                    Some(if handled != 0 { handled } else { result.0 })
                }
                MenuMessages::Native(cm) if m != super::WM_MENUCHAR => cm.HandleMenuMsg(m, WPARAM(wp), LPARAM(lp)).ok().map(|_| handled),
                _ => None,
            }
        })
    }

    /// The real shell context menu for `paths`, so 7-Zip/Git/etc. entries show up. `extra` = our own items on top
    /// (ids above the shell's range); returns the one picked, None when the shell handled the pick or nothing was picked.
    /// The name Windows shows for its own "Send to > Compressed (zipped) folder": the stem of the .ZFSendToTarget file in SendTo.
    pub(crate) fn system_zip_name() -> Option<String> {
        let dir = PathBuf::from(std::env::var_os("APPDATA")?).join(r"Microsoft\Windows\SendTo");
        let f = std::fs::read_dir(dir).ok()?.flatten().map(|e| e.path()).find(|p| p.extension().is_some_and(|x| x.eq_ignore_ascii_case("ZFSendToTarget")))?;
        f.file_stem().map(|s| s.to_string_lossy().into_owned())
    }

    /// Takes Windows' own zip entry out of the menu: our "Compress to ZIP" is the one. (Menus of other zip tools, 7-Zip etc., stay.)
    unsafe fn hide_system_zip(cm: &IContextMenu, menu: HMENU) {
        use windows::Win32::UI::WindowsAndMessaging::{DeleteMenu, GetMenuItemCount, GetMenuStringW, GetSubMenu, MF_BYPOSITION};
        let Some(name) = system_zip_name() else { return };
        // WM_INITMENUPOPUP: the Send to submenu fills itself only when it is opened
        if let Ok(c2) = cm.cast::<IContextMenu2>() { let _ = unsafe { c2.HandleMenuMsg(0x0117, WPARAM(menu.0 as usize), LPARAM(0)) }; }
        unsafe fn strip(m: HMENU, name: &str) { unsafe {
            for i in (0..GetMenuItemCount(Some(m)).max(0)).rev() {
                let mut b = [0u16; 256];
                let n = GetMenuStringW(m, i as u32, Some(&mut b), MF_BYPOSITION);
                if String::from_utf16_lossy(&b[..n.max(0) as usize]).replace('&', "").eq_ignore_ascii_case(name) {
                    let _ = DeleteMenu(m, i as u32, MF_BYPOSITION);
                    continue;
                }
                let sub = GetSubMenu(m, i);
                if !sub.is_invalid() { strip(sub, name); }
            }
        } }
        unsafe { strip(menu, &name) };
    }

    /// Replace the Shell's Home pin verbs without changing its other command IDs.
    fn hide_shell_pins(cm: &IContextMenu, menu: HMENU) {
        unsafe {
            for pos in (0..GetMenuItemCount(Some(menu)).max(0)).rev() {
                let id = GetMenuItemID(menu, pos);
                if !(1..=0x7FFF).contains(&id) { continue; }
                let mut verb = [0u16; 64];
                if cm.GetCommandString((id - 1) as usize, GCS_VERBW, None, PSTR(verb.as_mut_ptr().cast()), verb.len() as u32).is_err() { continue; }
                let end = verb.iter().position(|&c| c == 0).unwrap_or(verb.len());
                let verb = String::from_utf16_lossy(&verb[..end]);
                if verb.eq_ignore_ascii_case("pintohome") || verb.eq_ignore_ascii_case("unpinfromhome") {
                    let _ = DeleteMenu(menu, pos as u32, MF_BYPOSITION);
                }
            }
        }
    }

    unsafe extern "system" fn collect(h: HWND, lp: LPARAM) -> BOOL {
        unsafe { (*(lp.0 as *mut Vec<isize>)).push(h.0 as isize); }
        TRUE
    }

    pub(crate) fn top_windows() -> Vec<isize> {
        let mut v: Vec<isize> = vec![];
        unsafe { let _ = EnumWindows(Some(collect), LPARAM(&mut v as *mut _ as isize)); }
        v
    }

    /// Dialogs the shell opens for a command ("Open with" > choose another app, Properties) can land partly off screen on some
    /// setups. For a few seconds after the command, any new window that sticks out of its monitor is moved back inside.
    pub(crate) fn keep_on_screen(before: Vec<isize>) {
        std::thread::spawn(move || unsafe {
            for _ in 0..40 {
                std::thread::sleep(std::time::Duration::from_millis(150));
                for h in top_windows().into_iter().filter(|h| !before.contains(h)) {
                    let h = HWND(h as *mut c_void);
                    let mut r = RECT::default();
                    if !IsWindowVisible(h).as_bool() || IsZoomed(h).as_bool() || GetWindowRect(h, &mut r).is_err() || r.right <= r.left { continue; }
                    let mut mi = windows::Win32::Graphics::Gdi::MONITORINFO { cbSize: size_of::<windows::Win32::Graphics::Gdi::MONITORINFO>() as u32, ..Default::default() };
                    let mon = windows::Win32::Graphics::Gdi::MonitorFromWindow(h, windows::Win32::Graphics::Gdi::MONITOR_DEFAULTTONEAREST);
                    if !windows::Win32::Graphics::Gdi::GetMonitorInfoW(mon, &mut mi).as_bool() { continue; }
                    let a = mi.rcWork;
                    if r.right - r.left > a.right - a.left || r.bottom - r.top > a.bottom - a.top { continue; } // maximized-like: not a stray dialog
                    let x = r.left.min(a.right - (r.right - r.left)).max(a.left);
                    let y = r.top.min(a.bottom - (r.bottom - r.top)).max(a.top);
                    if (x, y) != (r.left, r.top) {
                        let _ = SetWindowPos(h, None, x, y, 0, 0, SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE);
                    }
                }
            }
        });
    }

    pub enum MenuChoice { Dismissed, Shell, Custom(u32) }

    pub fn show(h: *mut c_void, paths: &[PathBuf], extra: &[(u32, &str)], at: Option<windows_sys::Win32::Foundation::POINT>) -> Result<MenuChoice> {
        unsafe {
            let hwnd = HWND(h);
            let pt = match at {
                Some(at) => POINT { x: at.x, y: at.y },
                None => {
                    let mut pt = POINT::default();
                    GetCursorPos(&mut pt)?;
                    pt
                }
            };
            let cm: IContextMenu = ui(hwnd, paths)?;
            let menu = CreatePopupMenu()?;
            let mut popup = super::menu::Popup::new(menu.0);
            // Shift: the extended verbs like in Explorer, "Copy as path" among them (#239)
            let shift = windows_sys::Win32::UI::Input::KeyboardAndMouse::GetKeyState(0x10) < 0; // VK_SHIFT
            cm.QueryContextMenu(menu, 0, 1, 0x7FFF, if shift { CMF_NORMAL | CMF_EXTENDEDVERBS } else { CMF_NORMAL }).ok()?;
            hide_system_zip(&cm, menu);
            if extra.iter().any(|&(id, _)| id == super::MENU_PIN) { hide_shell_pins(&cm, menu); }
            if !extra.is_empty() {
                let _ = InsertMenuW(menu, 0, MF_BYPOSITION | MF_SEPARATOR, 0, PCWSTR::null());
                for (id, text) in extra.iter().rev() {
                    let t: Vec<u16> = text.encode_utf16().chain([0]).collect();
                    let _ = InsertMenuW(menu, 0, MF_BYPOSITION | MF_STRING, *id as usize, PCWSTR(t.as_ptr()));
                }
            }
            if super::desk() && super::desktop_menu_theme().exists() { popup.apply_shell_theme(); }
            let themed = if super::menu::themed_shell_active() {
                cm.cast::<IContextMenu3>().ok().map(MenuMessages::Themed)
            } else { None };
            MENU_MESSAGES.set(themed.or_else(|| cm.cast::<IContextMenu2>().ok().map(MenuMessages::Native)));
            let id = TrackPopupMenuEx(menu, TPM_RETURNCMD.0 | TPM_RIGHTBUTTON.0, pt.x, pt.y, hwnd, None).0;
            MENU_MESSAGES.set(None);
            if id == 0 || extra.iter().any(|e| e.0 as i32 == id) {
                return Ok(if id == 0 { MenuChoice::Dismissed } else { MenuChoice::Custom(id as u32) });
            }
            if id > 0 {
                // ptInvoke: without it dialogs the shell opens ("Open with" > choose another app) land off screen
                let ci = CMINVOKECOMMANDINFOEX {
                    cbSize: size_of::<CMINVOKECOMMANDINFOEX>() as u32,
                    fMask: CMIC_MASK_PTINVOKE,
                    hwnd,
                    lpVerb: PCSTR((id - 1) as usize as *const u8),
                    nShow: SW_SHOWNORMAL.0,
                    ptInvoke: pt,
                    ..Default::default()
                };
                let before = top_windows();
                cm.InvokeCommand(&ci as *const _ as *const CMINVOKECOMMANDINFO)?;
                keep_on_screen(before);
            }
            Ok(MenuChoice::Shell)
        }
    }

    #[test]
    fn mixed_desktop_selection_keeps_same_named_files_distinct() {
        use std::fs;

        init();
        let root = std::env::temp_dir().join(format!("rx-mixed-desktop-{}", std::process::id()));
        let paths = [root.join("user").join("same.txt"), root.join("public").join("same.txt")];
        for path in &paths {
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, b"desktop selection fixture").unwrap();
        }
        unsafe {
            let data: IDataObject = selection_ui(HWND::default(), &paths, true).unwrap();
            let selected = hdrop_paths(&data).unwrap();
            let cm: IContextMenu = selection_ui(HWND::default(), &paths, true).unwrap();
            let menu = CreatePopupMenu().unwrap();
            let loaded = cm.QueryContextMenu(menu, 0, 1, 0x7FFF, CMF_NORMAL);
            let menu_items = GetMenuItemCount(Some(menu));
            DestroyMenu(menu).unwrap();
            // the shell answers with long names, TEMP may be a short one (RUNNER~1 on CI)
            let real = |v: &[PathBuf]| { let mut v: Vec<PathBuf> = v.iter().map(|p| fs::canonicalize(p).unwrap()).collect(); v.sort(); v };
            let (got, want) = (real(&selected), real(&paths));
            fs::remove_dir_all(root).unwrap();
            assert_eq!(got, want);
            loaded.ok().unwrap();
            assert!(menu_items > 0);
        }
    }

    #[cfg(test)]
    pub fn menu_dump(paths: &[PathBuf]) -> Vec<String> {
        use windows::Win32::UI::WindowsAndMessaging::{GetMenuItemCount, GetMenuItemID, GetMenuStringW, GetSubMenu, MF_BYPOSITION};
        fn walk(m: HMENU, depth: usize, out: &mut Vec<String>) {
            unsafe {
                for i in 0..GetMenuItemCount(Some(m)).max(0) as u32 {
                    let mut b = [0u16; 256];
                    let n = GetMenuStringW(m, i, Some(&mut b), MF_BYPOSITION);
                    out.push(format!("{}{} (id {})", "  ".repeat(depth), String::from_utf16_lossy(&b[..n.max(0) as usize]), GetMenuItemID(m, i as i32)));
                    let sub = GetSubMenu(m, i as i32);
                    if !sub.is_invalid() { walk(sub, depth + 1, out); }
                }
            }
        }
        let mut out = vec![];
        unsafe {
            let cm: IContextMenu = ui(HWND::default(), paths).unwrap();
            let menu = CreatePopupMenu().unwrap();
            cm.QueryContextMenu(menu, 0, 1, 0x7FFF, CMF_NORMAL).ok().unwrap();
            hide_system_zip(&cm, menu);
            walk(menu, 0, &mut out);
        }
        out
    }

    /// Starts an OLE drag of `paths` with an Explorer-style translucent drag ghost (blocks until dropped).
    pub fn drag(h: *mut c_void, list: *mut c_void, paths: &[PathBuf], drag_bmp: Option<(*mut c_void, i32, i32)>) -> Result<()> {
        unsafe {
            let hwnd = HWND(h);
            let data: IDataObject = ui(hwnd, paths)?;
            if let Ok(helper) = CoCreateInstance::<_, IDragSourceHelper>(&CLSID_DragDropHelper, None, CLSCTX_INPROC_SERVER) {
                if let Some((hbmp, bw, bh)) = drag_bmp.filter(|(b, w, h)| !b.is_null() && *w > 0 && *h > 0) {
                    let shdi = SHDRAGIMAGE { sizeDragImage: SIZE { cx: bw, cy: bh }, ptOffset: POINT { x: bw / 2, y: bh / 2 }, hbmpDragImage: windows::Win32::Graphics::Gdi::HBITMAP(hbmp), crColorKey: COLORREF(0x00FF_00FF) };
                    if helper.InitializeFromBitmap(&shdi, &data).is_err() { let _ = windows::Win32::Graphics::Gdi::DeleteObject(windows::Win32::Graphics::Gdi::HGDIOBJ(hbmp)); }
                } else if !list.is_null() {
                    let _ = helper.InitializeFromWindow(Some(HWND(list)), None, &data);
                }
            } else if let Some((hbmp, ..)) = drag_bmp.filter(|(b, ..)| !b.is_null()) {
                let _ = windows::Win32::Graphics::Gdi::DeleteObject(windows::Win32::Graphics::Gdi::HGDIOBJ(hbmp));
            }
            SHDoDragDrop(Some(hwnd), &data, None, DROPEFFECT_COPY | DROPEFFECT_MOVE | DROPEFFECT_LINK)?;
            Ok(())
        }
    }

    fn hdrop_paths(o: &IDataObject) -> Result<Vec<PathBuf>> {
        unsafe {
            let fmt = FORMATETC { cfFormat: CF_HDROP.0, ptd: std::ptr::null_mut(), dwAspect: DVASPECT_CONTENT.0 as u32, lindex: -1, tymed: TYMED_HGLOBAL.0 as u32 };
            let mut med = o.GetData(&fmt)?;
            let hd = HDROP(med.u.hGlobal.0);
            let mut out = vec![];
            for i in 0..DragQueryFileW(hd, u32::MAX, None) {
                let mut buf = vec![0u16; DragQueryFileW(hd, i, None) as usize + 1];
                let n = DragQueryFileW(hd, i, Some(&mut buf)) as usize;
                out.push(PathBuf::from(String::from_utf16_lossy(&buf[..n])));
            }
            ReleaseStgMedium(&mut med);
            Ok(out)
        }
    }

    #[implement(IDropTarget)]
    struct DropT { main: isize, own: isize, dragged: std::cell::RefCell<Vec<PathBuf>>, lit: std::cell::Cell<isize>, helper: Option<IDropTargetHelper> }


    /// Same drive moves, another drive copies, Ctrl forces a copy, like Explorer.
    fn copies(k: MODIFIERKEYS_FLAGS, from: Option<&PathBuf>, to: &std::path::Path) -> bool {
        k.0 & 8 != 0 || from.and_then(|p| p.components().next()) != to.components().next() // 8 = MK_CONTROL
    }

    /// What a drop onto `to` really has to do: nothing for a folder onto itself, or a move into the folder it is in.
    pub(super) fn to_do(paths: Vec<PathBuf>, to: &std::path::Path, copy: bool) -> Vec<PathBuf> {
        paths.into_iter().filter(|p| p != to && (copy || p.parent() != Some(to))).collect()
    }

    impl DropT {
        /// The folder a drop at screen point `pt` goes into, lighting what the pointer is over (#187): a folder of the
        /// left pane, a folder row (or desktop icon), else the folder shown.
        fn target(&self, pt: &POINTL) -> Option<PathBuf> {
            use windows_sys::Win32::{Foundation::POINT, Graphics::Gdi::ScreenToClient};
            let mut p = POINT { x: pt.x, y: pt.y };
            let nav = super::ui::nav_window();
            if self.own == nav {
                unsafe { ScreenToClient(nav as _, &mut p) };
                let hit = super::ui::nav_at(p.y);
                super::ui::nav_hot(hit.as_ref().map_or(-1, |h| h.0 as i32));
                return hit.map(|h| h.1).filter(|p| !super::this_pc(p));
            }
            let list = super::ST.with_borrow(|st| st.list);
            unsafe { ScreenToClient(list, &mut p) };
            let mut ht: super::LVHITTESTINFO = unsafe { std::mem::zeroed() };
            ht.pt = p;
            let i = super::put(list, super::LVM_HITTEST, 0, &mut ht as *mut _ as isize);
            let row = super::ST.with_borrow(|st| usize::try_from(i).ok().and_then(|i| st.rows.get(i)).filter(|r| (r.dir || r.name == super::BIN) && !r.hdr).map(|r| st.dir.join(&r.name)));
            // a folder that is being dragged is no target for itself
            let row = row.filter(|t| !self.dragged.borrow().contains(t));
            self.light(if row.is_some() { i } else { -1 });
            if super::in_zip() { return None; } // nothing can be dropped into an archive
            row.or_else(|| {
                let dir = super::cur_dir();
                (!super::this_pc(&dir)).then_some(dir)
            })
        }

        fn light(&self, i: isize) {
            let old = self.lit.replace(i);
            if old == i { return; }
            let list = super::ST.with_borrow(|st| st.list);
            for (row, state) in [(old, 0), (i, super::LVIS_DROPHILITED)] {
                if row < 0 { continue; }
                let mut it: super::LVITEMW = unsafe { std::mem::zeroed() };
                it.stateMask = super::LVIS_DROPHILITED;
                it.state = state;
                super::put(list, super::LVM_SETITEMSTATE, row as usize, &it as *const _ as isize);
                super::put(list, super::LVM_REDRAWITEMS, row as usize, row);
            }
            if super::desk() { unsafe { super::desk_alpha::request_render(list) }; }
        }

        fn unlight(&self) {
            if self.own == super::ui::nav_window() { super::ui::nav_hot(-1); } else { self.light(-1); }
        }

        unsafe fn offer(&self, k: MODIFIERKEYS_FLAGS, pt: &POINTL, e: *mut DROPEFFECT) {
            let to = self.target(pt);
            unsafe {
                *e = match to {
                    None => DROPEFFECT_NONE,
                    Some(to) if super::is_bin(&to) => DROPEFFECT_MOVE,
                    Some(to) if copies(k, self.dragged.borrow().first(), &to) => DROPEFFECT_COPY,
                    Some(_) => DROPEFFECT_MOVE,
                }
            };
        }
        fn notify_drop(&self, o: &Ref<'_, IDataObject>, pt: &POINTL, eff: DROPEFFECT) {
            if let (Some(h), Ok(obj)) = (&self.helper, o.ok()) {
                let p = POINT { x: pt.x, y: pt.y };
                unsafe { let _ = h.Drop(obj, &p, eff); }
            }
        }
    }

    impl IDropTarget_Impl for DropT_Impl {
        fn DragEnter(&self, o: Ref<'_, IDataObject>, k: MODIFIERKEYS_FLAGS, pt: &POINTL, e: *mut DROPEFFECT) -> Result<()> {
            *self.dragged.borrow_mut() = o.ok().and_then(hdrop_paths).unwrap_or_default();
            unsafe {
                self.offer(k, pt, e);
                if let (Some(h), Ok(obj)) = (&self.helper, o.ok()) {
                    let p = POINT { x: pt.x, y: pt.y };
                    let _ = h.DragEnter(HWND(self.own as *mut c_void), obj, &p, *e);
                }
            }
            Ok(())
        }
        fn DragOver(&self, k: MODIFIERKEYS_FLAGS, pt: &POINTL, e: *mut DROPEFFECT) -> Result<()> {
            unsafe {
                self.offer(k, pt, e);
                if let Some(h) = &self.helper { let p = POINT { x: pt.x, y: pt.y }; let _ = h.DragOver(&p, *e); }
            }
            Ok(())
        }
        fn DragLeave(&self) -> Result<()> {
            self.unlight();
            if let Some(h) = &self.helper { unsafe { let _ = h.DragLeave(); } }
            Ok(())
        }
        fn Drop(&self, o: Ref<'_, IDataObject>, k: MODIFIERKEYS_FLAGS, pt: &POINTL, e: *mut DROPEFFECT) -> Result<()> {
            let to = self.target(pt);
            self.unlight();
            if super::desk::dragging() {
                // desktop icons dropped back on the desktop: a move of the icons, not of the files (the dragger finishes it)
                super::desk::dropped_here((pt.x, pt.y));
                unsafe { *e = DROPEFFECT_NONE };
                self.notify_drop(&o, pt, DROPEFFECT_NONE);
                return Ok(());
            }
            let Some(to) = to else {
                unsafe { *e = DROPEFFECT_NONE };
                self.notify_drop(&o, pt, DROPEFFECT_NONE);
                return Ok(());
            };
            let paths = hdrop_paths(o.ok()?)?;
            if super::is_bin(&to) {
                // onto the Recycle Bin icon: into the bin, undoable, like Explorer
                unsafe { *e = DROPEFFECT_MOVE };
                self.notify_drop(&o, pt, DROPEFFECT_MOVE);
                let _ = fileop(self.main as *mut c_void, Op::Delete, &paths, &to);
                unsafe { let _ = PostMessageW(Some(HWND(self.main as *mut c_void)), super::WM_APP, WPARAM(0), LPARAM(0)); }
                return Ok(());
            }
            if paths.iter().all(|p| super::recycle::bin_item(p).is_some()) {
                unsafe { *e = DROPEFFECT_NONE }; // done here: the source must not delete anything
                self.notify_drop(&o, pt, DROPEFFECT_NONE);
                let failed = paths.iter().filter(|p| super::recycle::restore_into(p, &to).is_err()).count();
                unsafe { let _ = PostMessageW(Some(HWND(self.main as *mut c_void)), super::WM_APP, WPARAM(0), LPARAM(0)); }
                return if failed == 0 { Ok(()) } else { Err(E_FAIL.into()) };
            }
            let copy = copies(k, paths.first(), &to);
            let paths = to_do(paths, &to, copy);
            if paths.is_empty() {
                unsafe { *e = DROPEFFECT_NONE };
                self.notify_drop(&o, pt, DROPEFFECT_NONE);
                return Ok(());
            }
            let eff = if copy { DROPEFFECT_COPY } else { DROPEFFECT_MOVE };
            unsafe { *e = eff };
            self.notify_drop(&o, pt, eff);
            let _ = fileop(self.main as *mut c_void, if copy { Op::Copy } else { Op::Move }, &paths, &to);
            unsafe { let _ = PostMessageW(Some(HWND(self.main as *mut c_void)), super::WM_APP, WPARAM(0), LPARAM(0)); }
            Ok(())
        }
    }

    pub fn register_drop(list: *mut c_void, main: isize) -> Result<()> {
        let helper = unsafe { CoCreateInstance::<_, IDropTargetHelper>(&CLSID_DragDropHelper, None, CLSCTX_INPROC_SERVER).ok() };
        let t: IDropTarget = DropT { main, own: list as isize, dragged: Default::default(), lit: std::cell::Cell::new(-1), helper }.into();
        unsafe { RegisterDragDrop(HWND(list), &t) }
    }

    /// Files dropped onto a tab go into that tab's folder; held over another tab for a moment, that tab opens, so they
    /// can be dropped into its list (or a second window's) instead.
    #[implement(IDropTarget)]
    struct TabDrop { main: isize, chrome: isize, first: std::cell::RefCell<Option<PathBuf>> }

    thread_local! { static OVER: std::cell::Cell<Option<(usize, std::time::Instant)>> = const { std::cell::Cell::new(None) }; }

    impl TabDrop {
        /// The tab under the drag and its folder, when something can be dropped there (not into an open archive).
        fn target(&self, pt: &POINTL) -> Option<(usize, PathBuf)> {
            let mut p = windows_sys::Win32::Foundation::POINT { x: pt.x, y: pt.y };
            let i = unsafe {
                windows_sys::Win32::Graphics::Gdi::ScreenToClient(self.chrome as _, &mut p);
                super::ui::tab_at(self.chrome as _, p.x, p.y)?
            };
            let dir = super::ST.with(|c| c.try_borrow().ok().and_then(|s| s.tabs.get(i).cloned()))?;
            dir.is_dir().then_some((i, dir))
        }

        fn over(&self, k: MODIFIERKEYS_FLAGS, pt: &POINTL) -> DROPEFFECT {
            let Some((i, _)) = self.target(pt) else {
                OVER.set(None);
                return DROPEFFECT_NONE;
            };
            let active = super::ST.with(|c| c.try_borrow().map_or(i, |s| s.active));
            match OVER.get() {
                Some((j, since)) if j == i => {
                    if i != active && since.elapsed().as_millis() > 700 {
                        // the tab opens under the pointer, like a browser's
                        unsafe { let _ = PostMessageW(Some(HWND(self.main as *mut c_void)), super::ui::WM_UI, WPARAM(1), LPARAM(i as isize)); }
                        OVER.set(None);
                    }
                }
                _ => OVER.set(Some((i, std::time::Instant::now()))),
            }
            if copies(k, self.first.borrow().as_ref(), &self.target(pt).map(|t| t.1).unwrap_or_default()) { DROPEFFECT_COPY } else { DROPEFFECT_MOVE }
        }
    }

    impl IDropTarget_Impl for TabDrop_Impl {
        fn DragEnter(&self, o: Ref<'_, IDataObject>, k: MODIFIERKEYS_FLAGS, pt: &POINTL, e: *mut DROPEFFECT) -> Result<()> {
            *self.first.borrow_mut() = o.ok().ok().and_then(|o| hdrop_paths(o).ok()).and_then(|v| v.into_iter().next());
            unsafe { *e = self.over(k, pt) };
            Ok(())
        }
        fn DragOver(&self, k: MODIFIERKEYS_FLAGS, pt: &POINTL, e: *mut DROPEFFECT) -> Result<()> { unsafe { *e = self.over(k, pt) }; Ok(()) }
        fn DragLeave(&self) -> Result<()> { OVER.set(None); Ok(()) }
        fn Drop(&self, o: Ref<'_, IDataObject>, k: MODIFIERKEYS_FLAGS, pt: &POINTL, e: *mut DROPEFFECT) -> Result<()> {
            OVER.set(None);
            unsafe { *e = DROPEFFECT_NONE };
            let Some((_, to)) = self.target(pt) else { return Ok(()) };
            let paths = hdrop_paths(o.ok()?)?;
            // like the list: same drive moves, other drive copies, Ctrl forces copy; a folder never goes into itself
            let copy = copies(k, paths.first(), &to);
            let paths: Vec<PathBuf> = to_do(paths, &to, copy).into_iter().filter(|p| !to.starts_with(p)).collect();
            if paths.is_empty() { return Ok(()); }
            unsafe { *e = if copy { DROPEFFECT_COPY } else { DROPEFFECT_MOVE } };
            let _ = fileop(self.main as *mut c_void, if copy { Op::Copy } else { Op::Move }, &paths, &to);
            unsafe { let _ = PostMessageW(Some(HWND(self.main as *mut c_void)), WM_APP, WPARAM(0), LPARAM(0)); }
            Ok(())
        }
    }

    pub fn register_tab_drop(chrome: *mut c_void, main: isize) -> Result<()> {
        let t: IDropTarget = TabDrop { main, chrome: chrome as isize, first: Default::default() }.into();
        unsafe { RegisterDragDrop(HWND(chrome), &t) }
    }

    #[cfg(test)]
    mod drop_tests {
        use std::path::PathBuf;

        #[test]
        fn a_drop_that_changes_nothing_is_skipped() {
            let p = |s: &str| PathBuf::from(s);
            let to = p(r"C:\a");
            let list = || vec![p(r"C:\a"), p(r"C:\a\x.txt"), p(r"C:\b\y.txt")];
            assert_eq!(super::to_do(list(), &to, false), [p(r"C:\b\y.txt")]);
            assert_eq!(super::to_do(list(), &to, true), [p(r"C:\a\x.txt"), p(r"C:\b\y.txt")]); // Ctrl: a copy next to it
        }
    }
}


/// The desktop's own logic: icons stay where the user puts them (positions saved per name), dropping one onto a folder
/// icon moves it into the folder, and a host window for Wallpaper Engine (it draws behind the icons).
mod desk {
    #![allow(unsafe_op_in_unsafe_fn)]
    use super::*;
    use std::{cell::Cell, collections::{HashMap, HashSet}};
    use windows_sys::Win32::Graphics::Gdi::{FillRect, HDC, ScreenToClient};

    pub const SPAWN_WORKERW: u32 = 0x052C; // what wallpaper apps send to "Progman" to get a window behind the icons

    thread_local! {
        static DRAG_FROM: Cell<Option<(i32, i32)>> = const { Cell::new(None) }; // our own icon drag: where it started (list coords)
        static DROP_AT: Cell<Option<(i32, i32)>> = const { Cell::new(None) }; // ...and where it was dropped (screen coords)
        static WORKERW: Cell<isize> = const { Cell::new(0) };
    }

    /// The live-wallpaper window follows the desktop's size (monitors added, removed or resized).
    pub unsafe fn size_workerw(cw: i32, ch: i32) {
        let ww = WORKERW.get() as HWND;
        if !ww.is_null() && IsWindow(ww) != 0 {
            MoveWindow(ww, 0, 0, cw, ch, 1);
        }
    }

    pub fn pos_file() -> PathBuf {
        PathBuf::from(env::var_os("APPDATA").unwrap_or_default()).join(r"rust-explorer\desktop-icons.txt")
    }

    /// Saved icon positions: name -> (x, y), from the top left of the primary monitor's icon area.
    fn saved() -> HashMap<String, (i32, i32)> {
        fs::read_to_string(pos_file()).unwrap_or_default().lines().filter_map(|l| {
            let mut p = l.splitn(3, '\t');
            Some((p.next()?.parse().ok()?, p.next()?.parse().ok()?, p.next()?.to_string()))
        }).map(|(x, y, n): (i32, i32, String)| (n, (x, y))).collect()
    }

    fn names() -> Vec<String> { ST.with_borrow(|st| st.rows.iter().map(|r| r.name.clone()).collect()) }

    /// Where the primary monitor's icon area starts in list pixels. Positions are relative to it, so a monitor plugged in on
    /// the left or a bar on top does not shift the saved icons.
    fn origin() -> (i32, i32) {
        let (vx, vy, ..) = virt();
        (-vx + desk_sides().0, -vy + desk_top())
    }

    fn pos(list: HWND, i: usize) -> (i32, i32) {
        let mut p = POINT { x: 0, y: 0 };
        put(list, LVM_GETITEMPOSITION, i, &mut p as *mut _ as isize);
        let o = origin();
        (p.x - o.0, p.y - o.1)
    }

    fn set_pos(list: HWND, i: usize, (x, y): (i32, i32)) {
        let o = origin();
        let p = POINT { x: x + o.0, y: y + o.1 };
        put(list, LVM_SETITEMPOSITION32, i, &p as *const _ as isize);
    }

    /// Writes every icon's position (after a move or a fresh layout).
    pub fn save(list: HWND) {
        let lines: String = names().iter().enumerate().map(|(i, n)| { let (x, y) = pos(list, i); format!("{x}\t{y}\t{n}\n") }).collect();
        let f = pos_file();
        let _ = fs::create_dir_all(f.parent().unwrap_or(&f));
        let _ = fs::write(f, lines);
    }

    /// The work area of the monitor at `m`; both in desktop window coordinates, (vx, vy) = the virtual screen's corner.
    fn work_area(m: RECT, (vx, vy): (i32, i32)) -> RECT {
        use windows_sys::Win32::Graphics::Gdi::{GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromRect};
        let screen = RECT { left: m.left + vx, top: m.top + vy, right: m.right + vx, bottom: m.bottom + vy };
        let mut mi: MONITORINFO = unsafe { std::mem::zeroed() };
        mi.cbSize = size_of::<MONITORINFO>() as u32;
        if unsafe { GetMonitorInfoW(MonitorFromRect(&screen, MONITOR_DEFAULTTONEAREST), &mut mi) } == 0 { return m; }
        let r = mi.rcWork;
        RECT { left: r.left - vx, top: r.top - vy, right: r.right - vx, bottom: r.bottom - vy }
    }

    /// The icon grid: cell size, and the cells that lie wholly on a monitor, in the order new icons take them.
    struct Grid { cx: i32, cy: i32, cells: Vec<(i32, i32)> }

    impl Grid {
        fn of(list: HWND) -> Grid {
            let s = put(list, LVM_GETITEMSPACING, 0, 0) as u32;
            let (cx, cy) = (((s & 0xFFFF) as i32).max(1), ((s >> 16) as i32).max(1));
            let (vx, vy, ..) = virt();
            let o = origin();
            let (sw, sh) = unsafe { (GetSystemMetrics(SM_CXSCREEN), GetSystemMetrics(SM_CYSCREEN)) };
            // the primary monitor first, without the bar's strips; of the others their work area (topbar has a bar there too)
            let (l, r) = desk_sides();
            let mut areas = vec![(0, 0, sw - l - r, sh - desk_top() - desk_bottom())];
            areas.extend(super::wall::monitors(vx, vy).iter().filter(|m| (m.left, m.top) != (-vx, -vy)).map(|m| {
                let w = work_area(*m, (vx, vy));
                (w.left - o.0, w.top - o.1, w.right - o.0, w.bottom - o.1)
            }));
            Grid::new(cx, cy, &areas)
        }
        /// `areas`: (left, top, right, bottom), the primary one first.
        fn new(cx: i32, cy: i32, areas: &[(i32, i32, i32, i32)]) -> Grid {
            let mut cells = vec![];
            for &(l, t, r, b) in areas {
                for c in (l + cx - 1).div_euclid(cx)..r.div_euclid(cx) {
                    cells.extend(((t + cy - 1).div_euclid(cy)..b.div_euclid(cy)).map(|row| (c, row)));
                }
            }
            Grid { cx, cy, cells }
        }
        fn nearest(&self, (x, y): (i32, i32)) -> (i32, i32) { ((x + self.cx / 2).div_euclid(self.cx), (y + self.cy / 2).div_euclid(self.cy)) }
        /// Nearest cell to a position; None if it is on no monitor (one was unplugged or got smaller).
        fn cell(&self, p: (i32, i32)) -> Option<(i32, i32)> {
            Some(self.nearest(p)).filter(|c| self.cells.contains(c))
        }
        fn at(&self, (c, r): (i32, i32)) -> (i32, i32) { (c * self.cx, r * self.cy) }
        /// Free cell nearest to `want`; with no wish the first free one going down the columns, like Windows.
        fn free(&self, taken: &HashSet<(i32, i32)>, want: Option<(i32, i32)>) -> (i32, i32) {
            let mut all = self.cells.iter().copied().filter(|c| !taken.contains(c));
            match want {
                Some((wc, wr)) => all.min_by_key(|&(c, r)| (c - wc).pow(2) + (r - wr).pow(2)),
                None => all.next(),
            }
            .unwrap_or((0, 0))
        }
    }

    /// Fills the (non-virtual) desktop list with `n` rows and puts every icon on its saved cell, new ones on free cells.
    pub fn fill(list: HWND, n: usize) {
        for i in 0..n {
            let mut it: LVITEMW = unsafe { std::mem::zeroed() };
            it.mask = LVIF_TEXT | LVIF_IMAGE;
            it.iItem = i as i32;
            it.pszText = usize::MAX as *mut u16; // LPSTR_TEXTCALLBACKW: text and icon come from LVN_GETDISPINFO
            it.iImage = -1; // I_IMAGECALLBACK
            put(list, LVM_INSERTITEMW, 0, &it as *const _ as isize);
        }
        relayout(list);
        unsafe { desk_alpha::request_render(list) };
    }

    pub fn relayout(list: HWND) {
        let names = names();
        // not filled yet: saving now would wipe the saved positions
        if names.is_empty() || put(list, LVM_GETITEMCOUNT, 0, 0) as usize != names.len() { return; }
        let (g, old) = (Grid::of(list), saved());
        let mut taken = HashSet::new();
        let mut later = vec![];
        for (i, name) in names.iter().enumerate() {
            match old.get(name).and_then(|&p| g.cell(p)).filter(|c| !taken.contains(c)) {
                Some(c) => { taken.insert(c); set_pos(list, i, g.at(c)); }
                None => later.push(i),
            }
        }
        // a screen not settled yet (boot) must not overwrite the saved layout (#288)
        let only_new = !later.is_empty() && later.iter().all(|&i| !old.contains_key(&names[i]));
        for i in later {
            let c = g.free(&taken, None);
            taken.insert(c);
            set_pos(list, i, g.at(c));
        }
        if only_new { save(list); }
        unsafe { desk_alpha::request_render(list) };
    }

    // ---------- moving icons ----------

    /// Our own drag of desktop icons starts (`from` in list coordinates).
    pub fn drag_start(from: (i32, i32)) { DRAG_FROM.set(Some(from)); DROP_AT.set(None); }
    /// Moves icons that OLE cannot drag: waits for the button, then places them.
    pub fn drag_icon(h: HWND, list: HWND) {
        let first = put(list, LVM_GETNEXTITEM, usize::MAX, LVNI_SELECTED as isize);
        let sys_idx = ST.with_borrow_mut(|st| {
            let dir = st.dir.clone();
            let r = st.rows.get_mut(usize::try_from(first).ok()?)?;
            if r.icon < 0 { r.icon = icon_of(&dir.join(&r.name), r.dir); }
            Some(r.icon)
        }).unwrap_or(-1);
        unsafe {
            SetCapture(h as _);
            let mut m: MSG = std::mem::zeroed();
            while GetCapture() == h as _ && GetMessageW(&mut m, 0 as _, 0, 0) > 0 {
                if m.message == WM_LBUTTONUP { break; }
                if m.message == WM_MOUSEMOVE && sys_idx >= 0 {
                    let mut pt: POINT = std::mem::zeroed();
                    GetCursorPos(&mut pt); ScreenToClient(list, &mut pt);
                    desk_alpha::set_drag_ghost(list, Some((sys_idx, pt.x, pt.y)));
                }
                DispatchMessageW(&m);
            }
            ReleaseCapture();
            desk_alpha::set_drag_ghost(list, None);
        }
        drag_end(h, list);
    }
    pub fn dragging() -> bool { DRAG_FROM.get().is_some() }
    /// Called by the drop target: the drag ended on the desktop itself at screen point `at`.
    pub fn dropped_here(at: (i32, i32)) { DROP_AT.set(Some(at)); }

    /// After the drag: on a folder icon (not one of the dragged) the selection moves into that folder; anywhere else the
    /// icons move by the drag distance, snapped to the grid, each to the nearest free cell. true = handled here.
    pub fn drag_end(h: HWND, list: HWND) -> bool {
        let Some(from) = DRAG_FROM.take() else { return false };
        // normally our drop target recorded where it ended; over a live wallpaper OLE never reaches it (the wallpaper window of
        // another process is under the pointer), so then: the pointer is over our desktop window = the drop was on the desktop
        let at = DROP_AT.take().or_else(|| unsafe {
            let mut c = POINT { x: 0, y: 0 };
            GetCursorPos(&mut c);
            (GetAncestor(WindowFromPoint(c), GA_ROOT) == h).then_some((c.x, c.y))
        });
        let Some(at) = at else { return false };
        let mut pt = POINT { x: at.0, y: at.1 };
        unsafe { ScreenToClient(list, &mut pt) };
        let (_, dir, paths) = selected();
        let mut sel = vec![];
        let mut i = -1isize;
        loop {
            i = put(list, LVM_GETNEXTITEM, i as usize, LVNI_SELECTED as isize);
            if i < 0 { break; }
            sel.push(i as usize);
        }
        // onto a folder icon
        let mut ht: LVHITTESTINFO = unsafe { std::mem::zeroed() };
        ht.pt = pt;
        let tgt = put(list, LVM_HITTEST, 0, &mut ht as *mut _ as isize);
        if tgt >= 0 && !sel.contains(&(tgt as usize)) {
            let target = ST.with_borrow(|st| st.rows.get(tgt as usize).filter(|r| r.dir || r.name == BIN).map(|r| st.dir.join(&r.name)));
            if let Some(t) = target.filter(|_| !paths.is_empty()) {
                let op = if is_bin(&t) { sh::Op::Delete } else { sh::Op::Move }; // onto the Recycle Bin icon: into the bin
                let _ = sh::fileop(h as _, op, &paths, &t);
                let _ = dir;
                unsafe { PostMessageW(h, WM_APP, 0, 0) }; // reload: the moved icons are gone from here
                return true;
            }
        }
        let g = Grid::of(list);
        let n = put(list, LVM_GETITEMCOUNT, 0, 0).max(0) as usize;
        let mut taken: HashSet<(i32, i32)> = (0..n).filter(|i| !sel.contains(i)).filter_map(|i| g.cell(pos(list, i))).collect();
        let (dx, dy) = (pt.x - from.0, pt.y - from.1);
        for &i in &sel {
            let (x, y) = pos(list, i);
            // taken, or off every monitor: the nearest free cell
            let c = g.cell((x + dx, y + dy)).filter(|c| !taken.contains(c)).unwrap_or_else(|| g.free(&taken, Some(g.nearest((x + dx, y + dy)))));
            taken.insert(c);
            set_pos(list, i, g.at(c));
        }
        save(list);
        unsafe { desk_alpha::request_render(list) };
        true
    }

    // ---------- Wallpaper Engine (and other live wallpapers) ----------
    //
    // They look for the "Progman" window (our desktop's class), send it 0x052C and place their window into the
    // "WorkerW" child behind the icons. While WorkerW holds a live wallpaper the icon list switches to a 32-bit
    // premultiplied ARGB layered surface (UpdateLayeredWindowIndirect) so icons, shadowed labels, and marquee
    // selection composite cleanly without color-key halos or click-through breakage.

    pub unsafe fn spawn_workerw(h: HWND) {
        if WORKERW.get() != 0 && IsWindow(WORKERW.get() as HWND) != 0 { SetTimer(h, 9, 150, None); return; }
        let mut r: RECT = std::mem::zeroed();
        GetClientRect(h, &mut r);
        let ww = CreateWindowExW(0, w("WorkerW").as_ptr(), ptr::null(), WS_CHILD | WS_VISIBLE, 0, 0, r.right, r.bottom, h, 0 as _, GetModuleHandleW(ptr::null()), ptr::null());
        SetWindowPos(ww, HWND_BOTTOM, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE); // under the icon list
        WORKERW.set(ww as isize);
        SetTimer(h, 9, 150, None);
    }

    /// Checks for visible children inside WorkerW and updates live-alpha mode + non-fullscreen widget cutouts.
    pub unsafe fn check_live(h: HWND, list: HWND) {
        let ww = WORKERW.get() as HWND;
        let (mut live, mut cutouts) = (false, vec![]);
        if !ww.is_null() && IsWindow(ww) != 0 {
            let (vx, vy, ..) = virt();
            let mons = super::wall::monitors(vx, vy);
            let mut child = GetWindow(ww, GW_CHILD);
            while !child.is_null() {
                if IsWindowVisible(child) != 0 {
                    live = true;
                    let mut wr: RECT = std::mem::zeroed();
                    if GetWindowRect(child, &mut wr) != 0 && wr.right > wr.left && wr.bottom > wr.top {
                        let (mut tl, mut br) = (POINT { x: wr.left, y: wr.top }, POINT { x: wr.right, y: wr.bottom });
                        ScreenToClient(h, &mut tl); ScreenToClient(h, &mut br);
                        let cr = RECT { left: tl.x, top: tl.y, right: br.x, bottom: br.y };
                        if !mons.iter().any(|&m| desk_alpha::covers_monitor(cr, m)) { cutouts.push(cr); }
                    }
                }
                child = GetWindow(child, GW_HWNDNEXT);
            }
        }
        desk_alpha::set_live(h, list, live, cutouts);
    }

    /// The desktop's static picture background. false = none to paint.
    pub unsafe fn erase(dc: HDC, _h: HWND) -> bool {
        let (bmp, cw, ch) = WALL.get();
        if bmp != 0 { wall::paint(dc, bmp, cw, ch); true } else { false }
    }

    /// Route context-menu keys on the desktop's native list without intercepting the rename editor.
    pub unsafe fn context_key(msg: &MSG) -> bool {
        use windows_sys::Win32::UI::Input::KeyboardAndMouse::{VK_APPS, VK_F10, VK_SHIFT};
        let down = matches!(msg.message, WM_KEYDOWN | WM_SYSKEYDOWN);
        if !down && !matches!(msg.message, WM_KEYUP | WM_SYSKEYUP) { return false; }
        let vk = msg.wParam as u16;
        if vk != VK_APPS && !(vk == VK_F10 && GetKeyState(VK_SHIFT as i32) < 0) { return false; }

        let list = ST.with_borrow(|st| st.list);
        let desktop = GetParent(list);
        if msg.hwnd != list && msg.hwnd != desktop { return false; }
        if down && msg.lParam & (1 << 30) == 0 {
            SendMessageW(desktop, WM_CONTEXTMENU, msg.hwnd as usize, -1);
        }
        true
    }

    /// The desktop's own context menu. An empty click is not an item click even if a previous selection remains.
    pub unsafe fn context_menu(h: HWND, list: HWND, lp: LPARAM) {
        use windows_sys::Win32::Graphics::Gdi::ClientToScreen;
        let (row, at) = if lp == -1 {
            let mut row = -1;
            if IsWindowVisible(list) != 0 {
                row = put(list, LVM_GETNEXTITEM, usize::MAX, (LVNI_FOCUSED | LVNI_SELECTED) as isize);
                if row < 0 { row = put(list, LVM_GETNEXTITEM, usize::MAX, LVNI_SELECTED as isize); }
            }
            let mut rc = RECT { left: LVIR_LABEL as i32, ..Default::default() };
            let mut at = POINT { x: ui::sc(12), y: desk_top() };
            if row >= 0 && put(list, LVM_GETITEMRECT, row as usize, &mut rc as *mut _ as isize) != 0 {
                at = POINT { x: rc.left, y: rc.bottom };
                ClientToScreen(list, &mut at);
            } else {
                ClientToScreen(h, &mut at);
            }
            (row, at)
        } else {
            let at = POINT { x: lp as i16 as i32, y: (lp >> 16) as i16 as i32 };
            let mut hit = LVHITTESTINFO { pt: at, ..Default::default() };
            ScreenToClient(list, &mut hit.pt);
            let row = if IsWindowVisible(list) != 0 {
                let index = put(list, LVM_HITTEST, 0, &mut hit as *mut _ as isize);
                if hit.flags & (LVHT_ONITEMICON | LVHT_ONITEMLABEL | LVHT_ONITEMSTATEICON) != 0 { index } else { -1 }
            } else { -1 };
            (row, at)
        };
        if row < 0 {
            bg_menu(h, Some(at));
        } else if ST.with_borrow(|st| st.rows.get(row as usize).is_some_and(|r| r.name == BIN)) {
            let _ = sh::show(h, &[BIN.into()], &[], Some(at));
        } else {
            if put(list, LVM_GETITEMSTATE, row as usize, LVIS_SELECTED as isize) == 0 {
                let mut item = LVITEMW { stateMask: LVIS_SELECTED | LVIS_FOCUSED, ..Default::default() };
                put(list, LVM_SETITEMSTATE, usize::MAX, &item as *const _ as isize);
                item.state = LVIS_SELECTED | LVIS_FOCUSED;
                put(list, LVM_SETITEMSTATE, row as usize, &item as *const _ as isize);
            }
            let (_, dir, paths) = selected();
            if !paths.is_empty() { item_menu(h, &dir, &paths, Some(at)); }
        }
    }

    /// WorkerW without a wallpaper in it shows the picture wallpaper, like the desktop behind it.
    pub unsafe extern "system" fn workerw_proc(h: HWND, m: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
        if m == WM_ERASEBKGND {
            let (bmp, cw, ch) = WALL.get();
            if bmp != 0 { wall::paint(wp as _, bmp, cw, ch); } else { let mut r: RECT = std::mem::zeroed(); GetClientRect(h, &mut r); FillRect(wp as _, &r, windows_sys::Win32::Graphics::Gdi::GetSysColorBrush(1) as _); }
            return 1;
        }
        DefWindowProcW(h, m, wp, lp)
    }

    #[cfg(test)]
    mod tests {
        use super::Grid;
        use std::collections::HashSet;

        #[test]
        fn grid_cells() {
            let g = Grid::new(100, 90, &[(0, 0, 500, 360)]);
            assert_eq!(g.cell((0, 0)), Some((0, 0)));
            assert_eq!(g.cell((149, 44)), Some((1, 0))); // rounds to the nearest cell
            assert_eq!(g.cell((900, 0)), None); // off the grid
            let mut taken: HashSet<_> = [(0, 0), (0, 1)].into();
            assert_eq!(g.free(&taken, None), (0, 2)); // down the first column first
            taken.insert((2, 2));
            assert_eq!(g.free(&taken, Some((2, 2))), (1, 2)); // nearest free to the wish (ties: lowest)
        }

        #[test]
        fn grid_spans_monitors() {
            // primary 200x180, one monitor left of it that does not start on a cell edge
            let g = Grid::new(100, 90, &[(0, 0, 200, 180), (-250, 0, -10, 90)]);
            assert_eq!(g.cell((-200, 0)), Some((-2, 0)));
            assert_eq!(g.cell((-300, 0)), None); // that cell would stick out of the left monitor
            assert_eq!(g.cell((200, 0)), None); // right of the primary there is nothing
            let mut taken = HashSet::new();
            for want in [(0, 0), (0, 1), (1, 0), (1, 1), (-2, 0)] {
                assert_eq!(g.free(&taken, None), want); // the primary fills first
                taken.insert(want);
            }
        }
    }
}

/// Trace of the icon drags (%TEMP%\rx-drag.log), to find out where one stops working. Cheap: a few lines per drag.
fn drag_log(s: &str) {
    use std::io::Write;
    let p = std::env::temp_dir().join("rx-drag.log");
    if let Ok(mut f) = fs::OpenOptions::new().create(true).append(true).open(p) { let _ = writeln!(f, "{s}"); }
}

/// Ctrl+Backspace in an edit box (it arrives as WM_CHAR 0x7F): deletes back to the start of the previous word.
unsafe fn delete_word(h: HWND) {
    unsafe {
        let (mut a, mut b) = (0u32, 0u32);
        SendMessageW(h, EM_GETSEL, &mut a as *mut u32 as usize, &mut b as *mut u32 as isize);
        if a == b {
            let n = GetWindowTextLengthW(h) as usize;
            let mut buf = vec![0u16; n + 1];
            GetWindowTextW(h, buf.as_mut_ptr(), n as i32 + 1);
            let mut i = a as usize;
            while i > 0 && buf[i - 1] == b' ' as u16 { i -= 1; }
            while i > 0 && buf[i - 1] != b' ' as u16 { i -= 1; }
            SendMessageW(h, EM_SETSEL, i, a as isize);
        }
        SendMessageW(h, EM_REPLACESEL, 1, w("").as_ptr() as isize);
    }
}

/// Rename box subclass: Ctrl+Backspace plus layered-desktop refresh while typing.
unsafe extern "system" fn label_proc(h: HWND, m: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    unsafe {
        if m == WM_CHAR && wp == 0x7F {
            delete_word(h);
            if desk() { desk_alpha::request_render(ST.with_borrow(|st| st.list)); }
            return 0;
        }
        let r = CallWindowProcW(std::mem::transmute::<isize, WNDPROC>(LABEL_OLD.load(std::sync::atomic::Ordering::Relaxed)), h, m, wp, lp);
        if desk() && matches!(m, WM_CHAR | WM_KEYDOWN | WM_KEYUP | WM_PASTE | WM_CUT) { desk_alpha::request_render(ST.with_borrow(|st| st.list)); }
        r
    }
}

/// Address bar subclass: Enter / Esc go to the main window, everything else is the normal edit control.
unsafe extern "system" fn edit_proc(h: HWND, m: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    unsafe {
        if (matches!(wp, 13 | 27) || (wp == 9 && ui::asking())) && matches!(m, WM_KEYDOWN | WM_CHAR) {
            if m == WM_KEYDOWN { PostMessageW(GetAncestor(h, GA_ROOT), WM_GO, wp, 0); }
            return 0; // WM_CHAR swallowed so there is no beep
        }
        if m == WM_CHAR && wp == 0x7F { delete_word(h); return 0; }
        CallWindowProcW(std::mem::transmute::<isize, WNDPROC>(EDIT_OLD.load(std::sync::atomic::Ordering::Relaxed)), h, m, wp, lp)
    }
}

unsafe extern "system" fn proc(h: HWND, m: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    unsafe {
        if !desk() && m != WM_NULL && m == pins::changed_msg() {
            if wp != h as usize { ui::nav_refresh_pins(); }
            return 0;
        }
        if !desk() && m == WM_ACTIVATE && (wp & 0xffff) != WA_INACTIVE as usize {
            ui::nav_refresh_pins();
        }
        let style_changed = m == winrust_common::style::msg();
        let windows_changed = (m == WM_THEMECHANGED || (m == WM_SETTINGCHANGE && wp == 0))
            && winrust_common::style::refresh_windows_look();
        if style_changed || windows_changed {
            // the topbar switched the WinRust style: take it now (the desktop's list keeps its see-through colours)
            if style_changed { winrust_common::style::reload(); }
            if desk() { InvalidateRect(h, ptr::null(), 1); } else { ui::restyle(h); }
            return 0;
        }
        match m {
            WM_CREATE => {
                ui::set_dpi(GetDpiForWindow(h));
                let inst = GetModuleHandleW(ptr::null());
                // desktop mode has no tab bar / address bar: the null handles are harmless to every SendMessage below
                let (mut tab, mut edit) = (0 as HWND, 0 as HWND);
                if !desk() {
                    ui::dark_title(h);
                    // the chrome (tabs, toolbar, address pill) is one painted window; the address box is a real edit inside its pill
                    tab = CreateWindowExW(0, w("RxChrome").as_ptr(), ptr::null(), WS_CHILD | WS_VISIBLE | WS_CLIPCHILDREN, 0, 0, 0, 0, h, 0 as _, inst, ptr::null());
                    ui::nav_init(CreateWindowExW(0, w("RxNav").as_ptr(), ptr::null(), WS_CHILD | WS_VISIBLE, 0, 0, 0, 0, h, 0 as _, inst, ptr::null()));
                    edit = CreateWindowExW(0, w("EDIT").as_ptr(), ptr::null(), WS_CHILD | WS_VISIBLE | ES_AUTOHSCROLL as u32, 0, 0, 0, 0, tab, 0 as _, inst, ptr::null());
                    EDIT_OLD.store(SetWindowLongPtrW(edit, GWLP_WNDPROC, edit_proc as *const () as isize), std::sync::atomic::Ordering::Relaxed);
                }
                let view = if desk() { LVS_ICON | WS_CLIPCHILDREN } else { LVS_REPORT };
                let list = CreateWindowExW(0, w("SysListView32").as_ptr(), ptr::null(), WS_CHILD | WS_VISIBLE | view | if desk() { 0 } else { LVS_OWNERDATA } | LVS_EDITLABELS | LVS_SHOWSELALWAYS | LVS_SHAREIMAGELISTS, 0, 0, 0, 0, h, 0 as _, inst, ptr::null());
                put(list, LVM_SETEXTENDEDLISTVIEWSTYLE, 0, (LVS_EX_FULLROWSELECT | LVS_EX_DOUBLEBUFFER) as isize);
                let mut fi: SHFILEINFOW = std::mem::zeroed();
                let il = SHGetFileInfoW(w("C:\\").as_ptr(), 0, &mut fi, size_of::<SHFILEINFOW>() as u32, SHGFI_SYSICONINDEX | SHGFI_SMALLICON);
                put(list, LVM_SETIMAGELIST, LVSIL_SMALL as usize, il as isize);
                if desk() {
                    SetWindowTheme(list, w("Explorer").as_ptr(), ptr::null()); // modern translucent selection instead of classic solid blue
                    apply_icon_size(list);
                    // transparent background (the desktop paints it) and shadowed labels, readable on light wallpapers too
                    let ex = LVS_EX_TRANSPARENTBKGND | 0x0080_0000; // LVS_EX_TRANSPARENTSHADOWTEXT
                    put(list, LVM_SETEXTENDEDLISTVIEWSTYLE, ex as usize, ex as isize);
                    for msg in [LVM_SETBKCOLOR, LVM_SETTEXTBKCOLOR] { put(list, msg, 0, CLR_NONE); }
                    put(list, LVM_SETTEXTCOLOR, 0, 0x00FF_FFFF);
                    desk_alpha::attach(list);
                    reload_wall();
                    // like explorer's desktop: wallpaper apps look for a SHELLDLL_DefView under Progman
                    CreateWindowExW(0, w("SHELLDLL_DefView").as_ptr(), ptr::null(), WS_CHILD, 0, 0, 0, 0, h, 0 as _, inst, ptr::null());
                    watch_desktop(h as isize);
                    SetTimer(h, 7, 2000, None); // live wallpaper on / off (desk::check_live)
                } else {
                    SetTimer(h, 11, 1500, None); // refresh_if_changed
                    let himl = ImageList_Create(thumb(), thumb(), ILC_COLOR32, 64, 64);
                    put(list, LVM_SETIMAGELIST, LVSIL_NORMAL as usize, himl as isize);
                    sh::start_thumbs(h as isize);
                    ST.with_borrow_mut(|st| st.himl = himl as isize);
                    // the same columns, in the same order, as Explorer's details view
                    col(list, 0, t!("Имя", "Name", ja: "名前", pt: "Nome", zh: "名称", es: "Nombre", fr: "Nom", tr: "Ad", tw: "名稱", ko: "이름"), ui::sc(360), false);
                    col(list, 1, t!("Дата изменения", "Date modified", ja: "更新日時", pt: "Data de modificação", zh: "修改日期", es: "Fecha de modificación", de: "Änderungsdatum", fr: "Date de modification", tr: "Değiştirilme tarihi", tw: "修改日期"), ui::sc(160), false);
                    col(list, 2, t!("Тип", "Type", ja: "種類", pt: "Tipo", zh: "类型", es: "Tipo", de: "Typ", tr: "Tür", tw: "類型", ko: "유형"), ui::sc(140), false);
                    col(list, 3, t!("Размер", "Size", ja: "サイズ", pt: "Tamanho", zh: "大小", es: "Tamaño", de: "Größe", fr: "Taille", tr: "Boyut", tw: "大小", ko: "크기"), ui::sc(96), true);
                    ui::style_browser_list(list, edit);
                    if single_click() { put(list, LVM_SETEXTENDEDLISTVIEWSTYLE, LVS_EX_ONECLICKACTIVATE as usize, LVS_EX_ONECLICKACTIVATE as isize); }
                    preview::attach(list);
                    apply_thumb_layout(list); // the cell of the thumbnail view: picture plus the lines of the name
                    if settings::thumb_view() { ST.with_borrow_mut(|st| st.thumbs = true); THUMBS.store(true, Relaxed); } // the view the last window had
                }
                ST.with_borrow_mut(|st| { st.list = list; st.tab = tab; st.edit = edit; st.tabs = vec![PathBuf::new()]; });
                if !desk() { ui::place_edit(tab); }
                let _ = sh::register_drop(list as _, h as isize);
                if !desk() { let _ = sh::register_drop(ui::nav_window() as _, h as isize); } // drops onto the left pane's folders
                if !desk() { let _ = sh::register_tab_drop(tab as _, h as isize); } // files dropped onto a tab go to its folder
                if desk() && icons_hidden() { ShowWindow(list, SW_HIDE); }
                // live wallpaper: the list is see-through (colour key), so over empty desktop OLE finds the wallpaper window under it,
                // and walks up from there to the desktop window: it must accept the drop too
                if desk() { let _ = sh::register_drop(h as _, h as isize); }
                let (start, pick) = if desk() { (sh::desktop_dirs().into_iter().next().unwrap_or_default(), None) } else { window_target() };
                // started plainly (no folder, no --new-window): the tabs the last window had come back, but only into the window that
                // owns the session. A second window started while another is open (or two starts at once) is one tab on This PC.
                let plain = !desk() && pick.is_none() && !explicit_launch();
                let owner = plain && settings::claim_session();
                PRIMARY.store(owner, Relaxed);
                let restored = if owner && settings::restore_session() { restore_session_tabs() } else { None };
                match restored {
                    Some((tabs, active)) => open_restored(h, tabs, active, start),
                    None => load(h, start),
                }
                // the list is still 0x0 here, so scrolling to the row now is lost: select it once the window is shown and sized
                if let Some(name) = pick { PostMessageW(h, WM_SELECT, Box::into_raw(Box::new(name)) as usize, 0); }
                if desk() {
                    use windows::Win32::UI::Shell::{FOLDERID_Desktop, FOLDERID_Documents, FOLDERID_Downloads, FOLDERID_Music, FOLDERID_Pictures, FOLDERID_Videos};
                    let mut dirs: Vec<PathBuf> = [&FOLDERID_Desktop, &FOLDERID_Downloads, &FOLDERID_Documents, &FOLDERID_Pictures, &FOLDERID_Music, &FOLDERID_Videos].iter().filter_map(|id| sh::known_dir(id)).collect();
                    dirs.extend(pins::load(&[]));
                    shellwin::register_resident(&dirs);
                } else {
                    shellwin::navigated(&cur_dir());
                    shellwin::register(h as isize);
                }
                0
            }
            WM_DPICHANGED => {
                let old = ui::sc(96) as isize;
                let dpi = (wp & 0xFFFF) as isize;
                if dpi == 0 || dpi == old { return 0; }
                let list = ST.with_borrow(|st| st.list);
                ui::set_dpi(dpi as u32);
                if desk() {
                    // The desktop spans the virtual screen, independently of the suggested window rectangle.
                    apply_icon_size(list);
                    place_desk_list(list);
                    InvalidateRect(list, ptr::null(), 1);
                } else {
                    let widths = [0, 1, 2, 3].map(|i| put(list, LVM_GETCOLUMNWIDTH, i, 0));
                    ui::restyle(h);
                    let r = &*(lp as *const RECT);
                    SetWindowPos(h, ptr::null_mut(), r.left, r.top, r.right - r.left, r.bottom - r.top, SWP_NOZORDER | SWP_NOACTIVATE);
                    let mut client = RECT::default();
                    GetClientRect(h, &mut client);
                    ui::layout_children(client.right, client.bottom);
                    apply_thumb_layout(list); // the text height changed with the DPI
                    // Layout normally fills the Name column; across a DPI change, scale the user's actual widths instead.
                    for (i, width) in widths.into_iter().enumerate() {
                        put(list, LVM_SETCOLUMNWIDTH, i, (width * dpi + old / 2) / old);
                    }
                }
                0
            }
            // the bar came, went or changed size (it sets the work area), or the screen changed: the icon list follows
            WM_SETTINGCHANGE | WM_DISPLAYCHANGE if desk() => {
                if m == WM_DISPLAYCHANGE {
                    reload_wall(); // monitors came, went or changed resolution: each one gets its picture again
                    let (vx, vy, vw, vh) = virt();
                    SetWindowPos(h, HWND_BOTTOM, vx, vy, vw, vh, SWP_NOACTIVATE); // WM_SIZE lays out
                    desk_alpha::invalidate_wallpaper(ST.with_borrow(|st| st.list));
                    InvalidateRect(h, ptr::null(), 1);
                } else if wp == SPI_SETDESKWALLPAPER as usize {
                    follow_wallpaper(h);
                } else if wp == SPI_SETWORKAREA as usize {
                    place_desk_list(ST.with_borrow(|st| st.list));
                }
                0
            }
            // mouse buttons 4 / 5 (and keyboard media keys) arrive as APPCOMMAND_BROWSER_BACKWARD / _FORWARD
            0x0319 if !desk() && matches!((lp >> 16) & 0x7FF, 1 | 2) => { nav(h, (lp >> 16) & 0x7FF == 1); 1 }
            // the list reports its button downs here: middle click on a folder row opens it in a new tab
            WM_PARENTNOTIFY if !desk() && (wp & 0xFFFF) as u32 == WM_MBUTTONDOWN => {
                let list = ST.with_borrow(|st| st.list);
                let mut pt: POINT = std::mem::zeroed();
                GetCursorPos(&mut pt);
                if WindowFromPoint(pt) == list {
                    ScreenToClient(list, &mut pt);
                    let mut ht: LVHITTESTINFO = std::mem::zeroed();
                    ht.pt = pt;
                    let i = put(list, LVM_SUBITEMHITTEST, 0, &mut ht as *mut _ as isize);
                    let dir = ST.with_borrow(|st| usize::try_from(i).ok().and_then(|i| st.rows.get(i)).filter(|r| r.dir && !r.hdr).map(|r| st.dir.join(&r.name)));
                    if let Some(d) = dir { tab_open(d); }
                }
                0
            }
            WM_SIZE => {
                let list = ST.with_borrow(|st| st.list);
                let (cw, ch) = ((lp & 0xFFFF) as i32, ((lp >> 16) & 0xFFFF) as i32);
                if desk() {
                    place_desk_list(list);
                    desk::size_workerw(cw, ch);
                    desk::check_live(h, list);
                } else {
                    ui::layout_children(cw, ch);
                    InvalidateRect(h, ptr::null(), 0);
                }
                0
            }
            WM_PAINT if !desk() => { ui::paint_status(h); 0 }
            WM_COPYDATA if !desk() => {
                let c = &*(lp as *const windows_sys::Win32::System::DataExchange::COPYDATASTRUCT);
                if c.dwData != TAB_MAGIC || c.lpData.is_null() { return 0; }
                let s: Vec<u16> = std::slice::from_raw_parts(c.lpData as *const u8, c.cbData as usize).chunks_exact(2).map(|b| u16::from_le_bytes([b[0], b[1]])).collect();
                // later: a slow folder must not hold up the sender
                PostMessageW(h, WM_TAB, Box::into_raw(Box::new(String::from_utf16_lossy(&s))) as usize, 0);
                1
            }
            WM_TAB => {
                let s = Box::from_raw(wp as *mut String);
                if let Some((dir, name)) = parse_tab(s.strip_suffix('\0').unwrap_or(&s)) {
                    tab_new_at(h, dir);
                    if let Some(n) = name { select_row(&n); }
                    if IsIconic(h) != 0 { ShowWindow(h, SW_RESTORE); }
                    SetForegroundWindow(h);
                }
                0
            }
            ui::WM_UI => {
                match wp {
                    1 => { let n = ST.with_borrow(|st| st.tabs.len()); if (lp as usize) < n { tab_select(h, lp as usize); } }
                    2 => tab_close_at(h, lp as usize),
                    3 => tab_new(h),
                    4 => nav(h, true),
                    5 => nav(h, false),
                    6 => { if let Some(p) = up_target(&cur_dir()) { load(h, p) } }
                    7 => { ui::nav_refresh(); reload(h) }
                    8 => view_menu(h),
                    46 => settings_popup(h), // the gear button of the toolbar
                    40 => tab_menu(h, lp as usize), // right click on a tab
                    24 => scope_menu(h), // right click on the magnifier
                    41 => tab_move((lp >> 16) as usize, (lp & 0xFFFF) as usize), // a tab dragged along the bar
                    42 => tabsearch::open(h),
                    45 => thumb_zoom(lp as i32), // Ctrl + wheel over the thumbnails
                    9 => search_focus(),
                    10..=14 => {
                        let (list, dir, paths) = selected();
                        match wp {
                            10 | 11 if !paths.is_empty() => match real_paths(&paths) { Ok(p) => { let _ = sh::clip_set(h, &p, wp == 10 && !in_zip()); } Err(e) => warn(h, &e) },
                            12 if !this_pc(&dir) => { paste(h, &dir); reload(h); }
                            13 if !this_pc(&dir) && !in_zip() => {
                                let i = put(list, LVM_GETNEXTITEM, usize::MAX, LVNI_SELECTED as isize);
                                if i >= 0 { SetFocus(list); put(list, LVM_EDITLABELW, i as usize, 0); }
                            }
                            14 if !paths.is_empty() && !in_zip() => { let _ = sh::fileop(h, sh::Op::Delete, &paths, &dir); reload(h); }
                            _ => {}
                        }
                    }
                    20 if ui::nav_path(lp as usize).is_some_and(|p| p.as_os_str() == ui::MAPDRIVE) => map_drive_dialog(h),
                    20 => { if let Some(p) = ui::nav_path(lp as usize) { if is_bin(&p) { activate(h, p, true); } else { load(h, p); } } } // a folder in the left pane
                    23 => bg_menu(h, None), // the folder menu: a long list leaves no empty spot to right-click (#320)
                    21 => { if let Some(p) = ui::crumb_path(lp as usize) { load(h, p); } } // a part of the path in the address pill
                    _ => {}
                }
                0
            }
            // WM_DEVICECHANGE: a drive came or went (device tree changed, arrival, removal): debounce so bus resets don't stall (#186)
            0x0219 if !desk() && matches!(wp, 0x0007 | 0x8000 | 0x8004) => { SetTimer(h, 9, 400, None); 1 }
            WM_ERASEBKGND if desk() && desk::erase(wp as _, h) => 1,
            WM_WINDOWPOSCHANGING if desk() => { // the desktop never rises above other windows
                let wp = &mut *(lp as *mut WINDOWPOS);
                wp.hwndInsertAfter = HWND_BOTTOM;
                wp.flags |= SWP_NOACTIVATE;
                0
            }
            WM_DRAWITEM | WM_MEASUREITEM if menu::message(h, m, lp) => 1,
            WM_INITMENUPOPUP => {
                let result = sh::menu_msg(m, wp, lp);
                if menu::themed_shell_active() { menu::init_shell_popup(wp as HMENU); }
                result.unwrap_or_else(|| DefWindowProcW(h, m, wp, lp))
            }
            WM_MENUCHAR if menu::themed_shell_active() => sh::menu_msg(m, wp, lp).filter(|&r| r != 0)
                .or_else(|| menu::menu_char(lp as HMENU, wp as u16))
                .unwrap_or_else(|| DefWindowProcW(h, m, wp, lp)),
            WM_DRAWITEM | WM_MEASUREITEM => sh::menu_msg(m, wp, lp)
                .unwrap_or_else(|| DefWindowProcW(h, m, wp, lp)),
            WM_NOTIFY => {
                let nm = &*(lp as *const NMHDR);
                let list = ST.with_borrow(|st| st.list);
                match nm.code {
                    NM_CUSTOMDRAW if nm.hwndFrom == list && !desk() => return ui::list_draw(lp), // the rows are painted by hand
                    LVN_ITEMCHANGED | LVN_ODSTATECHANGED => {
                        if nm.hwndFrom == list && !desk() { sel_fix_headers(list); }
                        ui::status_dirty(h);
                        if desk() { desk_alpha::request_render(list); }
                    }
                    // typing a letter jumps to the next row that starts with it (#81): a virtual list asks us to search
                    LVN_ODFINDITEMW if nm.hwndFrom == list => {
                        let f = &*(lp as *const NMLVFINDITEMW);
                        if f.lvfi.flags & (LVFI_STRING | LVFI_PARTIAL) == 0 || f.lvfi.psz.is_null() { return -1; }
                        let mut n = 0;
                        while *f.lvfi.psz.add(n) != 0 { n += 1; }
                        let q = String::from_utf16_lossy(std::slice::from_raw_parts(f.lvfi.psz, n)).to_lowercase();
                        return ST.with_borrow(|st| {
                            let len = st.rows.len();
                            let start = usize::try_from(f.iStart).unwrap_or(0);
                            let drives = this_pc(&st.dir) && !ui::searching();
                            (0..len).map(|k| (start + k) % len).find(|&i| {
                                let row = &st.rows[i];
                                !row.hdr && (row.name.to_lowercase().starts_with(&q)
                                    || (drives && ui::drive_text(&row.name, 0).to_lowercase().starts_with(&q)))
                            }).map_or(-1, |i| i as isize)
                        });
                    }
                    LVN_GETDISPINFOW => {
                        let it = &mut (*(lp as *mut NMLVDISPINFOW)).item;
                        // a request that arrives while ST is borrowed is skipped; the list repaints later
                        ST.with(|c| {
                            let Ok(mut st) = c.try_borrow_mut() else { return };
                            let State { dir, rows, thumbs, .. } = &mut *st;
                            let drives = this_pc(dir) && !ui::searching();
                            let Some(i) = usize::try_from(it.iItem).ok() else { return };
                            let Some(r) = rows.get_mut(i) else { return };
                            if it.mask & LVIF_TEXT != 0 && it.cchTextMax > 0 {
                                let s = if drives { ui::drive_text(&r.name, it.iSubItem) }
                                    else if r.hdr { if it.iSubItem == 0 { r.name[1..].to_string() } else { String::new() } }
                                    else { match it.iSubItem { 0 => shown_name(&r.name, desk()), 1 => date_text(r.time), 2 => type_text(&r.name, r.dir), _ if r.dir && r.size == 0 => String::new(), _ => size_text(r.size) } };
                                let u: Vec<u16> = s.encode_utf16().take(it.cchTextMax as usize - 1).collect();
                                ptr::copy_nonoverlapping(u.as_ptr(), it.pszText, u.len());
                                *it.pszText.add(u.len()) = 0;
                            }
                            if r.hdr { if it.mask & LVIF_IMAGE != 0 { it.iImage = I_IMAGENONE; } return; }
                            if it.mask & LVIF_IMAGE != 0 && *thumbs && !drives {
                                if r.thumb == -2 {
                                    let full = dir.join(&r.name);
                                    let key_size = if r.dir { 0 } else { r.size }; // a folder's size is filled in later: not part of its key
                                    let hit = THUMB_CACHE.with_borrow(|c| c.get(&full).filter(|e| e.1 == r.time && e.2 == key_size).map(|e| e.0));
                                    if let Some(idx) = hit { r.thumb = idx; } else {
                                        r.thumb = -1;
                                        sh::thumb_enqueue(sh::ThumbJob { era: GEN.load(Relaxed), row: i, path: full, dir: r.dir, time: r.time, size: key_size, edge: thumb() });
                                    }
                                }
                                it.iImage = if r.thumb >= 0 { r.thumb } else { I_IMAGENONE };
                            } else if it.mask & LVIF_IMAGE != 0 {
                                if r.icon < 0 { r.icon = icon_of(&dir.join(&r.name), r.dir); }
                                it.iImage = if desk() { desktop_icon(r.icon) } else { r.icon };
                            }
                        });
                    }
                    LVN_ODFINDITEMW if nm.hwndFrom == list => {
                        // typing a name in the list selects the matching row (#130); -1 = no match, the selection stays
                        let f = &*(lp as *const NMLVFINDITEMW);
                        if f.lvfi.flags & LVFI_STRING == 0 || f.lvfi.psz.is_null() { return -1; }
                        let mut n = 0;
                        while *f.lvfi.psz.add(n) != 0 { n += 1; }
                        let typed = String::from_utf16_lossy(std::slice::from_raw_parts(f.lvfi.psz, n));
                        let start = usize::try_from(f.iStart).unwrap_or(0);
                        let hit = ST.with(|c| c.try_borrow().ok().and_then(|st| {
                            find_row(st.rows.len(), start, &typed, |i| st.rows.get(i).filter(|r| !r.hdr).map(|r| shown_name(&r.name, desk())))
                        }));
                        return hit.map_or(-1, |i| i as LRESULT);
                    }
                    LVN_ITEMACTIVATE => {
                        let a = &*(lp as *const NMITEMACTIVATE);
                        // single-click mode: Ctrl / Shift clicks (2 | 4) only extend the selection
                        if !desk() && a.uKeyFlags & 6 != 0 && single_click() { return 0; }
                        let i = a.iItem;
                        let hit = ST.with_borrow(|st| usize::try_from(i).ok().and_then(|i| st.rows.get(i)).filter(|r| !r.hdr).map(|r| (st.dir.join(&r.name), r.dir)));
                        if let Some((p, is_dir)) = hit { activate(h, p, is_dir); }
                    }
                    // a double click on empty space (a single one in single-click mode) goes up one folder, like QTTabBar
                    // (#139); not on the desktop
                    NM_CLICK | NM_DBLCLK if nm.hwndFrom == list && !desk() && (*(lp as *const NMITEMACTIVATE)).iItem < 0 && (nm.code == NM_CLICK) == single_click() => {
                        PostMessageW(h, WM_NAV, 4, 0);
                    }
                    NM_RCLICK if nm.hwndFrom == list && !desk() => {
                        if showing_drives() {
                            let i = (*(lp as *const NMITEMACTIVATE)).iItem as isize;
                            if let Some(drive) = drive_at(i) {
                                let menu = CreatePopupMenu();
                                menu::item(menu, 3, "\u{E8A7}", newtab_label(), false);
                                menu::item(menu, 1, "\u{E838}", t!("Открыть", "Open", ja: "開く", pt: "Abrir", zh: "打开", es: "Abrir", de: "Öffnen", fr: "Ouvrir", tr: "Aç", tw: "開啟", ko: "열기"), false);
                                menu::item(menu, 2, "\u{E946}", t!("Свойства", "Properties", ja: "プロパティ", pt: "Propriedades", zh: "属性", es: "Propiedades", de: "Eigenschaften", fr: "Propriétés", tr: "Özellikler", tw: "內容"), false);
                                match menu::track(h, menu) { 1 => load(h, drive), 2 => properties(&drive), 3 => open_in_new_tab(h, &[drive]), _ => {} }
                            } else { bg_menu(h, None); }
                            return 1;
                        }
                        let (_, dir, paths) = selected();
                        if !paths.is_empty() {
                            let mut at = (*(lp as *const NMITEMACTIVATE)).ptAction;
                            windows_sys::Win32::Graphics::Gdi::ClientToScreen(list, &mut at);
                            item_menu(h, &dir, &paths, Some(at));
                        } else { bg_menu(h, None); }
                        return 1; // else WM_CONTEXTMENU opens a second menu (#262)
                    }
                    LVN_COLUMNCLICK => {
                        if showing_drives() { return 0; } // volumes stay in drive-letter order
                        let c = (*(lp as *const NMLISTVIEW)).iSubItem as usize;
                        let asc = if SORT_COL.load(Relaxed) == c { !SORT_ASC.load(Relaxed) } else { true };
                        SORT_COL.store(c, Relaxed);
                        SORT_ASC.store(asc, Relaxed);
                        remember_view();
                        let n = ST.with_borrow_mut(|st| {
                            st.rows.retain(|r| !r.hdr);
                            sort_rows(&mut st.rows, c, asc);
                            add_headers(&mut st.rows);
                            st.rows.iter_mut().for_each(|r| r.thumb = -2); // rows moved: thumbnails are asked for again
                            st.rows.len()
                        });
                        reset_thumbs();
                        put(list, LVM_REDRAWITEMS, 0, n as isize - 1);
                    }
                    LVN_BEGINDRAG => {
                        let (_, _, paths) = selected();
                        let paths = match real_paths(&paths) { Ok(p) => p, Err(e) => { warn(h, &e); return 0; } }; // out of a zip: real files first
                        drag_log(&format!("BEGINDRAG desk={} selected={}", desk(), paths.len()));
                        if desk() && paths.is_empty() { // only the Recycle Bin: no file for OLE (#261)
                            let p = (*(lp as *const NMLISTVIEW)).ptAction;
                            desk::drag_start((p.x, p.y));
                            desk::drag_icon(h, list);
                        }
                        if !paths.is_empty() {
                            if desk() { let p = (*(lp as *const NMLISTVIEW)).ptAction; desk::drag_start((p.x, p.y)); }
                            let drag_bmp = if desk() {
                                let i = put(list, LVM_GETNEXTITEM, usize::MAX, LVNI_SELECTED as isize);
                                let sys = ST.with_borrow_mut(|st| {
                                    let dir = st.dir.clone();
                                    let r = st.rows.get_mut(usize::try_from(i).ok()?)?;
                                    if r.icon < 0 { r.icon = icon_of(&dir.join(&r.name), r.dir); }
                                    Some(r.icon)
                                }).unwrap_or(-1);
                                let px = ui::sc((32 * desktop_scale() as i32 + 50) / 100).max(1);
                                (sys >= 0).then(|| desk_icons::make_drag_hbitmap(sys, px, paths.len()))
                            } else { None };
                            let r = sh::drag(h, list as _, &paths, drag_bmp);
                            drag_log(&format!("drag finished: {r:?}"));
                            // dropped on the desktop itself: the icons were moved (or went into a folder icon), no reload needed
                            let handled = desk() && desk::drag_end(h, list);
                            drag_log(&format!("moved on the desktop: {handled}"));
                            if !handled { reload(h); }
                        }
                    }
                    LVN_KEYDOWN => {
                        let vk = (*(lp as *const NMLVKEYDOWN)).wVKey as u32;
                        let ctrl = GetKeyState(VK_CONTROL as i32) < 0;
                        let shift = GetKeyState(0x10) < 0; // VK_SHIFT
                        if desk() && matches!(vk, 0x08 | 0x46 | 0x4D | 0x54 | 0x57 | 0x09 | 0x4C | 0x73) { return 0; } // browsing keys make no sense on the desktop
                        let (list, dir, paths) = selected();
                        match vk {
                            0x08 => if let Some(p) = up_target(&dir) { load(h, p) },
                            0x1B if jobs::busy() => { jobs::cancel(); return 0; } // Esc stops packing / unpacking
                            0x1B if finder::running() => { // Esc stops the search; what was found stays
                                finder::cancel();
                                let n = ST.with_borrow(|st| st.rows.len());
                                found(h, finder::Batch { run: finder::current(), hits: vec![], done: Some((n > 0, false)) });
                                return 0;
                            }
                            0x1B if ui::searching() => {} // Esc again: back to the folder (the reload below)
                            0x2E if !paths.is_empty() && !in_zip() => { let _ = sh::fileop(h, if shift { sh::Op::Erase } else { sh::Op::Delete }, &paths, &dir); }
                            // Space: a quick look. Pictures open in photoview, videos / text / anything else in its default app
                            // Ctrl+Space / Shift+Space belong to the list (toggle / extend the selection): they are no quick look
                            0x20 if !desk() && !ctrl && !shift => { if let Some(p) = paths.first().filter(|p| p.is_file()) { activate(h, p.clone(), false); } return 0; }
                            0x71 if !this_pc(&dir) && !in_zip() => {
                                let i = put(list, LVM_GETNEXTITEM, usize::MAX, LVNI_SELECTED as isize);
                                if i >= 0 { put(list, LVM_EDITLABELW, i as usize, 0); }
                                return 0; // a reload would close the box
                            }
                            0x46 if ctrl => { search_focus(); return 0; } // Ctrl+F: address bar in search mode
                            0x73 | 0x4C if vk == 0x73 || ctrl => { // F4 / Ctrl+L: address bar
                                let edit = ST.with_borrow(|st| st.edit);
                                ShowWindow(edit, SW_SHOW);
                                SetFocus(edit);
                                put(edit, EM_SETSEL, 0, -1);
                                return 0;
                            }
                            0x5D if !desk() && !paths.is_empty() => item_menu(h, &dir, &paths, None),
                            0x43 | 0x58 if ctrl && !paths.is_empty() => { // from a zip: real files in the temp folder, and only a copy (nothing can be cut out of an archive)
                                match real_paths(&paths) { Ok(p) => { let _ = sh::clip_set(h, &p, vk == 0x58 && !in_zip()); } Err(e) => warn(h, &e) }
                                return 0;
                            }
                            0x41 if ctrl => { // Ctrl+A: select all (state mask LVIS_SELECTED, item -1 = every row)
                                let mut it: LVITEMW = std::mem::zeroed();
                                it.stateMask = LVIS_SELECTED;
                                it.state = LVIS_SELECTED;
                                put(list, LVM_SETITEMSTATE, usize::MAX, &it as *const _ as isize);
                                return 0;
                            }
                            0x56 if ctrl && !this_pc(&dir) => paste(h, &dir),
                            // Ctrl+N: another tab, like the + button; Ctrl+Shift+N (and Ctrl+N on the desktop, which has no tabs): a new
                            // folder with its name box open, as in Explorer
                            0x4E if ctrl && !shift && !desk() => { tab_new(h); return 0; }
                            0x4E if ctrl && !this_pc(&dir) => {
                                let made = new_entry(&dir, t!("Новая папка", "New folder", ja: "新しいフォルダー", pt: "Nova pasta", zh: "新建文件夹", es: "Nueva carpeta", de: "Neuer Ordner", fr: "Nouveau dossier", tr: "Yeni klasör", tw: "新增資料夾"), true);
                                reload(h);
                                rename_new(made);
                                return 0;
                            }
                            0x48 if ctrl => settings::set_show_hidden(!settings::show_hidden()), // Ctrl+H: hidden files
                            0x74 => if showing_drives() { ui::nav_refresh(); }, // F5: reload below
                            0x4D if ctrl => { toggle_view(h); return 0; } // Ctrl+M: details <-> thumbnails
                            0x54 if ctrl && shift && !desk() => { tab_reopen(h); return 0; } // Ctrl+Shift+T: the tab closed last
                            0xBC if ctrl && !desk() => { settings_popup(h); return 0; } // Ctrl+,: Settings
                            0x54 if ctrl => { tab_new(h); return 0; }
                            _ => return 0,
                        }
                        reload(h);
                    }
                    LVN_BEGINLABELEDITW => {
                        if showing_drives() { return 1; }
                        let hdr = ST.with_borrow(|st| usize::try_from((*(lp as *const NMLVDISPINFOW)).item.iItem).ok().and_then(|i| st.rows.get(i)).is_some_and(|r| r.hdr));
                        if hdr || ST.with_borrow(|st| usize::try_from((*(lp as *const NMLVDISPINFOW)).item.iItem).ok().and_then(|i| st.rows.get(i)).is_some_and(|r| r.name == BIN)) { return 1; } // a heading or the Recycle Bin cannot be renamed
                        let e = SendMessageW(ST.with_borrow(|st| st.list), LVM_GETEDITCONTROL, 0, 0) as HWND;
                        if e != 0 as HWND { LABEL_OLD.store(SetWindowLongPtrW(e, GWLP_WNDPROC, label_proc as *const () as isize), std::sync::atomic::Ordering::Relaxed); }
                        if desk() { desk_alpha::request_render(list); }
                    }
                    LVN_ENDLABELEDITW => {
                        let it = &(*(lp as *const NMLVDISPINFOW)).item;
                        if !it.pszText.is_null() {
                            let new = wstr(it.pszText);
                            // reject separators so a rename can never move the item
                            if !new.is_empty() && !new.contains(['\\', '/', ':']) {
                                let from = ST.with_borrow(|st| usize::try_from(it.iItem).ok().and_then(|i| st.rows.get(i)).map(|r| st.dir.join(&r.name)));
                                if let Some(from) = from {
                                    if sh::rename(h as _, &from, &new).is_ok() && !desk() {
                                        PENDING_SEL.with_borrow_mut(|p| *p = Some(SelMemo { names: vec![new.clone()], focus: Some(new.clone()), all: false, at: None }));
                                    }
                                } // the shell reports failures itself
                                PostMessageW(h, WM_APP, 0, 0); // reload after the edit control is gone
                            }
                        }
                        if desk() { desk_alpha::request_render(list); }
                    }
                    _ => {}
                }
                0
            }
            WM_SETFOCUS => { SetFocus(ST.with_borrow(|st| st.list)); 0 }
            WM_APP => { reload(h); 0 }
            WM_SELECT => { select_row(&Box::from_raw(wp as *mut String)); 0 }
            shellwin::WM_SHELL_SELECT => { shell_select(h as isize, *Box::from_raw(lp as *mut PathBuf)); 0 }
            WM_FOUND => { found(h, *Box::from_raw(wp as *mut finder::Batch)); 0 }
            WM_JOB => {
                let err = *Box::from_raw(wp as *mut Option<String>);
                reload(h);
                ui::status_dirty(h);
                if let Some(e) = err { MessageBoxW(h, w(&e).as_ptr(), w("WinRust Explorer").as_ptr(), MB_ICONWARNING); }
                0
            }
            WM_NAV => {
                match wp {
                    1 => nav(h, true),
                    2 => nav(h, false),
                    3 if showing_drives() => {
                        let list = ST.with_borrow(|s| s.list);
                        if let Some(drive) = drive_at(put(list, LVM_GETNEXTITEM, usize::MAX, LVNI_SELECTED as isize)) { properties(&drive); }
                    }
                    3 => { let (_, dir, sel) = selected(); properties(&sel.first().cloned().unwrap_or(dir)); }
                    _ => if let Some(p) = up_target(&cur_dir()) { load(h, p) },
                }
                0
            }
            WM_DIRSIZE => {
                let (era, name, n) = *Box::from_raw(wp as *mut (u32, String, u64));
                if era == GEN.load(Relaxed) {
                    let (list, row) = ST.with_borrow_mut(|st| (st.list, st.rows.iter_mut().position(|r| r.dir && r.name == name).inspect(|&i| st.rows[i].size = n)));
                    if let Some(i) = row { put(list, LVM_REDRAWITEMS, i, i as isize); }
                }
                0
            }
            WM_THUMB => {
                let d = Box::from_raw(wp as *mut ThumbDone);
                thumb_store(&d);
                if d.bmp != 0 { windows_sys::Win32::Graphics::Gdi::DeleteObject(d.bmp as _); }
                0
            }
            WM_GO => {
                let (edit, list) = ST.with_borrow(|st| (st.edit, st.list));
                if wp == 9 { set_scope(h, settings::search_scope().next()); return 0; } // Tab in the search box
                if wp == 13 {
                    let mut buf = vec![0u16; GetWindowTextLengthW(edit) as usize + 1];
                    let n = GetWindowTextW(edit, buf.as_mut_ptr(), buf.len() as i32) as usize;
                    let text = String::from_utf16_lossy(&buf[..n]);
                    let text = text.trim().trim_matches('"');
                    let query = if ui::asking() { Some(text.trim_start_matches('?')) } else { text.strip_prefix('?') };
                    if let Some(q) = query {
                        if !q.trim().is_empty() { search(h, q.trim()); SetFocus(list); return 0; } // keep the query in the bar
                    } else if is_this_pc_address(text) || text.eq_ignore_ascii_case(pc_label()) {
                        load(h, THIS_PC.into());
                    } else {
                        let p = PathBuf::from(text);
                        // \\server\share that is not open yet: Windows asks for the login (#23)
                        let s = p.to_string_lossy();
                        if s.starts_with(r"\\") && !s.starts_with(r"\\?\") && !p.is_dir() { net_connect(h, &p); }
                        if p.is_dir() || zipx::split_zip(&p).is_some() { load(h, p); } // also a path inside a .zip
                    }
                }
                SetWindowTextW(edit, w(&address_text(&cur_dir())).as_ptr()); // also undoes a bad path / Esc
                SetFocus(list);
                0
            }
            WM_CONTEXTMENU if desk() => {
                desk::context_menu(h, ST.with_borrow(|st| st.list), lp);
                0
            }
            WM_TIMER if !desk() && wp == 9 => {
                KillTimer(h, 9);
                jobs::clear_seek_cache();
                ui::nav_refresh();
                if showing_drives() { reload(h); }
                0
            }
            WM_DESKCHANGED => { SetTimer(h, 8, 300, None); 0 } // debounce
            WM_TIMER if !desk() && wp == 11 => { refresh_if_changed(h); 0 }
            // waits out a drag or an open name box
            WM_TIMER if desk() && wp == 8 => {
                if !desk::dragging() && put(ST.with_borrow(|st| st.list), LVM_GETEDITCONTROL, 0, 0) == 0 {
                    KillTimer(h, 8);
                    reload(h);
                }
                0
            }
            desk::SPAWN_WORKERW if desk() => { desk::spawn_workerw(h); 0 }
            WM_TIMER if desk() && wp == 9 => { KillTimer(h, 9); desk::check_live(h, ST.with_borrow(|st| st.list)); 0 }
            WM_TIMER if desk() && wp == 7 => {
                follow_wallpaper(h);
                let list = ST.with_borrow(|st| st.list);
                if set_desktop_spacing(list) { reload(h); }
                desk::check_live(h, list);
                follow_bin(list);
                0
            }
            // Alt+F4 on the desktop or its icon list (Windows passes it up to us) ends up here. Like Explorer's desktop it
            // offers to shut down; DefWindowProcW would destroy the desktop, wallpaper and icons included (#189)
            WM_CLOSE if desk() => { power::ask(); 0 }
            WM_DESTROY => { if !desk() { save_place(h); session_save(); } shellwin::revoke(); PostQuitMessage(0); 0 }
            _ => DefWindowProcW(h, m, wp, lp),
        }
    }
}

/// Tab keys and the wheel over the tab bar, whichever child has the focus. True: the message is used up.
/// Ctrl+PageDown / Ctrl+Tab: next tab. Ctrl+PageUp / Ctrl+Shift+Tab: previous. Alt+PageUp / PageDown: move the tab.
/// Ctrl+P: tab search. Wheel over the tabs: switch; with Shift: slide the bar without switching.
unsafe fn tab_input(h: HWND, msg: &MSG) -> bool {
    let down = |vk: u16| unsafe { GetKeyState(vk as i32) < 0 };
    match msg.message {
        WM_KEYDOWN if down(VK_CONTROL) && !down(VK_MENU) => {
            match msg.wParam {
                0x22 => tab_step(h, 1),
                0x21 => tab_step(h, -1),
                0x09 => tab_step(h, if down(VK_SHIFT) { -1 } else { 1 }),
                0x50 if !down(VK_SHIFT) => unsafe { tabsearch::open(h) },
                _ => return false,
            }
            true
        }
        WM_SYSKEYDOWN if matches!(msg.wParam, 0x21 | 0x22) && down(VK_MENU) => {
            tab_shift(if msg.wParam == 0x21 { -1 } else { 1 });
            true
        }
        WM_MOUSEWHEEL => unsafe {
            let chrome = ST.with_borrow(|st| st.tab);
            let at = POINT { x: (msg.lParam & 0xFFFF) as i16 as i32, y: ((msg.lParam >> 16) & 0xFFFF) as i16 as i32 };
            let mut r: RECT = std::mem::zeroed();
            if chrome.is_null() || GetWindowRect(chrome, &mut r) == 0 { return false; }
            if at.x < r.left || at.x >= r.right || at.y < r.top || at.y >= r.top + ui::sc(40) || WindowFromPoint(at) != chrome { return false; }
            let delta = |wp: usize| i32::from((wp >> 16) as u16 as i16);
            let mut turned = delta(msg.wParam);
            // a fast spin goes straight to the last tab instead of reading every folder on the way
            let mut more: MSG = std::mem::zeroed();
            while PeekMessageW(&mut more, msg.hwnd, WM_MOUSEWHEEL, WM_MOUSEWHEEL, PM_REMOVE) != 0 { turned += delta(more.wParam); }
            if msg.wParam & 0x0004 != 0 { // MK_SHIFT
                ui::scroll_tabs(chrome, -turned * ui::sc(120) / 120);
                return true;
            }
            thread_local!(static REST: std::cell::Cell<i32> = const { std::cell::Cell::new(0) }); // touchpads send small steps
            let sum = REST.get() + turned;
            REST.set(sum % 120);
            if sum / 120 != 0 { tab_step(h, -(sum / 120) as isize); }
            true
        }
        _ => false,
    }
}

/// Named shell locations arrive as `::{GUID}` or `shell:...`, not file-system paths.
fn namespace_target() -> Option<String> {
    env::args().skip(1).find_map(|a| {
        let t = a.trim_matches('"').rsplit(',').next().unwrap_or("").to_string(); // `/e,::{...}`
        let l = t.to_lowercase();
        (l.starts_with("::{") || l.starts_with("shell:")).then_some(t)
    })
}

/// `--bin`, or the Recycle Bin's own address (`::{645FF040-...}`, `shell:RecycleBinFolder`) from Start, search or a shortcut.
fn bin_wanted() -> bool {
    env::args().any(|a| a == "--bin") || namespace_target().is_some_and(|t| { let l = t.to_lowercase(); l.contains("645ff040-5081-101b-9f08-00aa002f954e") || l.ends_with("recyclebinfolder") })
}

fn main() {
    if env::args().nth(1).as_deref() == Some("--settings") {
        return winrust_common::settings::open_and_wait(&env::args().nth(2).unwrap_or_default());
    }
    let bin = bin_wanted();
    if let Some(t) = namespace_target().filter(|t| !bin && !is_this_pc_address(t)) {
        // control.exe opens its own window; explorer.exe given a namespace address opens it directly (no folder verb involved)
        // Only the "open" verb of folders is ours: control.exe and explorer.exe <address> both come back here through it
        // (an endless control.exe <-> rust-explorer loop, flickering cursor). The "explore" verb still has Explorer's own
        // handler, so it shows the panel / Recycle Bin in a real Explorer window. The hop mark stops any loop that remains.
        if env::var_os("RX_NS_HOP").is_none() {
            let addr = if t.starts_with("::") { format!("shell:{t}") } else { t };
            unsafe { env::set_var("RX_NS_HOP", "1") }; // inherited by whatever the shell starts from here
            let (f, v) = (w(&addr), w("explore"));
            let mut sei: SHELLEXECUTEINFOW = unsafe { std::mem::zeroed() };
            sei.cbSize = size_of::<SHELLEXECUTEINFOW>() as u32;
            sei.fMask = 0x0000_0100 | 0x0000_0400; // SEE_MASK_NOASYNC (we exit right after) | SEE_MASK_FLAG_NO_UI
            sei.lpVerb = v.as_ptr();
            sei.lpFile = f.as_ptr();
            sei.nShow = SW_SHOWNORMAL;
            unsafe { ShellExecuteExW(&mut sei) };
        }
        return;
    }
    let new_window = env::args().skip(1).any(|arg| arg == "--new-window");
    if !bin && !new_window && env::args().nth(1).as_deref() != Some("--desktop") && single_marker().exists() && give_to_open_window() { return; }
    sh::init();
    settings::load();
    unsafe {
        // DPI awareness is declared in the manifest. The screen DPI is just the startup default.
        ui::init_scale();
        ui::gdiplus_start();
        ui::dark_mode();
        InitCommonControlsEx(&INITCOMMONCONTROLSEX { dwSize: size_of::<INITCOMMONCONTROLSEX>() as u32, dwICC: ICC_LISTVIEW_CLASSES });
        if bin { sh::init(); return recycle::run(); } // OLE: for dragging out
        let inst = GetModuleHandleW(ptr::null());
        let cls = w("RustExplorer");
        let desktop = env::args().nth(1).as_deref() == Some("--desktop");
        if desktop {
            // a Progman window of ours up before Explorer's kept a sign-in Explorer from becoming the shell (no Settings, no Win+I)
            winrust_common::settings::wait_for_explorer(std::time::Duration::from_secs(45));
        }
        // desktop without a wallpaper file shows black, not window white
        // desktop: COLOR_BACKGROUND, the user's solid colour when there is no picture, never black (#108, #111)
        let bg = if desktop { windows_sys::Win32::Graphics::Gdi::GetSysColorBrush(1) as _ } else { windows_sys::Win32::Graphics::Gdi::CreateSolidBrush(ui::pal().bg) };
        RegisterClassW(&WNDCLASSW { lpfnWndProc: Some(ui::proc), hInstance: inst, lpszClassName: w("RxChrome").as_ptr(), hCursor: LoadCursorW(0 as _, IDC_ARROW), ..std::mem::zeroed() });
        RegisterClassW(&WNDCLASSW { lpfnWndProc: Some(ui::nav_proc), hInstance: inst, lpszClassName: w("RxNav").as_ptr(), hCursor: LoadCursorW(0 as _, IDC_ARROW), ..std::mem::zeroed() });
        RegisterClassW(&WNDCLASSW { lpfnWndProc: Some(proc), hInstance: inst, lpszClassName: cls.as_ptr(), hCursor: LoadCursorW(0 as _, IDC_ARROW), hIcon: LoadIconW(inst, 1 as _), hbrBackground: bg, ..std::mem::zeroed() });
        let browser = if desktop {
            DESKTOP.store(true, Relaxed);
            // the whole screen: it paints the wallpaper too; the icon list sits above the bar (desk_top / desk_bottom)
            // class "Progman" like explorer's desktop, so Wallpaper Engine & co. find it; title "rs-desktop" tells it apart
            // from explorer's ("Program Manager") for rs-shell
            let pm = w("Progman");
            RegisterClassW(&WNDCLASSW { lpfnWndProc: Some(proc), hInstance: inst, lpszClassName: pm.as_ptr(), hCursor: LoadCursorW(0 as _, IDC_ARROW), hIcon: LoadIconW(inst, 1 as _), hbrBackground: bg, ..std::mem::zeroed() });
            RegisterClassW(&WNDCLASSW { lpfnWndProc: Some(desk::workerw_proc), hInstance: inst, lpszClassName: w("WorkerW").as_ptr(), ..std::mem::zeroed() });
            RegisterClassW(&WNDCLASSW { lpfnWndProc: Some(DefWindowProcW), hInstance: inst, lpszClassName: w("SHELLDLL_DefView").as_ptr(), ..std::mem::zeroed() });
            let (vx, vy, vw, vh) = virt(); // every monitor: the wallpaper reaches the secondary ones too (#67)
            let d = CreateWindowExW(WS_EX_TOOLWINDOW, pm.as_ptr(), w("rs-desktop").as_ptr(), WS_POPUP, vx, vy, vw, vh, 0 as _, 0 as _, inst, ptr::null());
            SetWindowPos(d, HWND_BOTTOM, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_SHOWWINDOW);
            ptr::null_mut()
        } else {
            // the order the last window of an older version had (#218) becomes the default, once
            if !settings::has_default_sort() && let Some((col, asc)) = fs::read_to_string(sort_file()).ok().as_deref().and_then(parse_sort) {
                settings::set_default_view(folder_view::View { col, asc, thumbs: settings::thumb_view() });
            }
            // where it was last closed, maximized again if it was (#71); a first start gets the default size
            let win = CreateWindowExW(0, cls.as_ptr(), ptr::null(), WS_OVERLAPPEDWINDOW | WS_CLIPCHILDREN, CW_USEDEFAULT, CW_USEDEFAULT, ui::sc(1000), ui::sc(660), 0 as _, 0 as _, inst, ptr::null());
            match saved_place() {
                // the same API that saved it: rcNormalPosition is in work-area coordinates, which CreateWindow does not use
                Some((max, r)) => {
                    let mut wp: WINDOWPLACEMENT = std::mem::zeroed();
                    wp.length = size_of::<WINDOWPLACEMENT>() as u32;
                    wp.showCmd = if max { SW_SHOWMAXIMIZED } else { SW_SHOWNORMAL } as u32;
                    wp.rcNormalPosition = r;
                    SetWindowPlacement(win, &wp);
                }
                None => { ShowWindow(win, SW_SHOWNORMAL); }
            }
            win
        };
        let mut msg = std::mem::zeroed();
        while GetMessageW(&mut msg, 0 as _, 0, 0) > 0 {
            // Before translating or dispatching to the focused child: the list, address/search
            // edit and navigation all share this shortcut, but owned dialogs have their own root.
            if msg.message == WM_KEYDOWN && msg.wParam == b'W' as usize
                && !browser.is_null() && GetAncestor(msg.hwnd, GA_ROOT) == browser && IsWindowEnabled(browser) != 0
                && GetKeyState(VK_CONTROL as i32) < 0
                && [VK_SHIFT, VK_MENU, VK_LWIN, VK_RWIN].into_iter().all(|vk| GetKeyState(vk as i32) >= 0)
            {
                if msg.lParam & (1 << 30) == 0 { tab_close(browser); } // only the first key-down, never auto-repeat
                continue;
            }
            if desk() && desk::context_key(&msg) { continue; }
            if !desk() && !browser.is_null() && GetAncestor(msg.hwnd, GA_ROOT) == browser && IsWindowEnabled(browser) != 0
                && tab_input(browser, &msg) { continue; }
            // Alt+Left / Right / Up / Enter arrive as WM_SYSKEYDOWN at the list, which never reports them: handle them here
            if msg.message == WM_SYSKEYDOWN && !desk() {
                let act = match msg.wParam { 0x25 => 1, 0x27 => 2, 0x0D => 3, 0x26 => 4, _ => 0 };
                if act != 0 { PostMessageW(GetAncestor(msg.hwnd, GA_ROOT), WM_NAV, act, 0); continue; }
            }
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}


#[cfg(test)]
mod tests {
    #[test]
    fn coming_back_up_selects_the_folder_we_left_unless_the_folder_has_its_own_memory() {
        let memo = |n: &str| super::SelMemo { names: vec![n.into()], focus: Some(n.into()), all: false, at: None };
        let (a, deep) = (Path::new("C:\\a"), Path::new("C:\\a\\b\\c"));
        // Up / a path part of the address pill into a folder that remembers nothing: the folder we came out of
        assert_eq!(super::sel_wanted(a, deep, None), Some(memo("b")));
        // a folder that remembers a selection gets that selection back, whichever way we arrive (tab, Back, Up)
        assert_eq!(super::sel_wanted(a, deep, Some(memo("x"))), Some(memo("x")));
        assert_eq!(super::sel_wanted(a, Path::new("D:\\z"), Some(memo("x"))), Some(memo("x")));
        // nothing remembered and nothing to infer: nothing is selected
        assert_eq!(super::sel_wanted(a, Path::new("D:\\z"), None), None);
        assert_eq!(super::sel_wanted(a, a, None), None);
        assert_eq!(super::sel_wanted(a, Path::new(""), None), None);
        assert_eq!(super::sel_wanted(Path::new("C:\\"), Path::new("C:\\Users"), None), Some(memo("Users")));
    }

    #[test]
    fn the_folder_we_come_out_of_is_found_whatever_the_case_of_the_path() {
        let memo = |n: &str| super::SelMemo { names: vec![n.into()], focus: Some(n.into()), all: false, at: None };
        // typed as c:\\users in the address bar, left as C:\\Users\\Bob
        assert_eq!(super::sel_wanted(Path::new("c:\\users"), Path::new("C:\\Users\\Bob\\Docs"), None), Some(memo("Bob")));
        assert_eq!(super::sel_wanted(Path::new("C:\\Users\\"), Path::new("C:\\users\\bob"), None), Some(memo("bob")));
        // a sibling that only starts with the same letters is not inside it
        assert_eq!(super::sel_wanted(Path::new("C:\\Use"), Path::new("C:\\Users\\Bob"), None), None);
        // Up from a drive: This PC selects the drive
        assert_eq!(super::sel_wanted(Path::new(super::THIS_PC), Path::new("d:\\Music"), None), Some(memo("d:\\")));
        assert_eq!(super::sel_wanted(Path::new(super::THIS_PC), Path::new(super::THIS_PC), None), None);
    }

    #[test]
    fn one_memory_key_per_folder_and_the_least_used_one_is_dropped_when_full() {
        assert_eq!(super::mem_key(Path::new("C:\\A\\")), super::mem_key(Path::new("c:\\a")));
        assert!(super::same_dir(Path::new("C:\\"), Path::new("c:")));
        let mut m = super::Lru::new(3);
        for k in ["a", "b", "c"] { m.put(k.into(), k.len()); }
        m.put("a".into(), 7); // used again: "b" is now the oldest
        m.put("d".into(), 1);
        assert_eq!(m.get("b"), None);
        assert_eq!((m.get("a"), m.get("c"), m.get("d")), (Some(7), Some(1), Some(1)));
        m.remove("a");
        assert_eq!(m.get("a"), None);
    }

    #[test]
    fn a_deleted_focus_hands_it_to_the_next_row_and_never_to_a_heading() {
        let row = |hdr: bool| super::Row { name: String::new(), dir: false, size: 0, time: 0, icon: -1, thumb: -2, hdr };
        let rows = [row(true), row(false), row(false), row(true), row(false)];
        assert_eq!(super::nearest_row(&rows, 2), Some(2));
        assert_eq!(super::nearest_row(&rows, 3), Some(4), "a heading goes on to the next file");
        assert_eq!(super::nearest_row(&rows, 0), Some(1));
        assert_eq!(super::nearest_row(&rows, 99), Some(4), "the folder got shorter: the last file");
        assert_eq!(super::nearest_row(&[row(true)], 0), None);
        assert_eq!(super::nearest_row(&[], 0), None);
    }

    #[test]
    fn start_args_selects_files_and_folders_from_any_explorer_syntax() {
        let parse = |items: &[&str]| super::parse_start_target(items.iter().map(|s| s.to_string()));
        assert_eq!(
            parse(&["/select,C:\\Users\\Alice\\file.txt"]),
            (PathBuf::from("C:\\Users\\Alice"), Some("file.txt".into()))
        );
        assert_eq!(
            parse(&["/select", "C:\\Users\\Alice\\My Folder"]),
            (PathBuf::from("C:\\Users\\Alice"), Some("My Folder".into()))
        );
        assert_eq!(
            parse(&["/n", "/select,\"D:\\Media\\clip.mp4\""]),
            (PathBuf::from("D:\\Media"), Some("clip.mp4".into()))
        );
        assert_eq!(
            parse(&["/e,/select,D:\\Projects\\WinRust\\"]),
            (PathBuf::from("D:\\Projects"), Some("WinRust".into()))
        );
        assert_eq!(
            parse(&["--select=C:\\Program", "Files\\App\\app.exe"]),
            (PathBuf::from("C:\\Program Files\\App"), Some("app.exe".into()))
        );
        assert_eq!(parse(&["D:\\Folder\\"]), (PathBuf::from("D:\\Folder"), None));
        assert_eq!(parse(&["C:\\"]), (PathBuf::from("C:\\"), None));
    }

    #[test]
    fn new_window_keeps_the_default_folder_and_file_selection() {
        use std::path::PathBuf;
        let parse = |args: &[&str]| super::parse_start_target(args.iter().map(|a| (*a).to_string()));
        assert_eq!(parse(&["--new-window"]), (PathBuf::from(r"C:\"), None));
        assert_eq!(parse(&[r"D:\my folder", "--new-window"]), (PathBuf::from(r"D:\my folder"), None));
        assert_eq!(parse(&["--select", "Cargo.toml", "--new-window"]),
            (PathBuf::new(), Some("Cargo.toml".into())));
    }
    #[test]
    fn a_tab_request_names_the_folder_and_the_file() {
        assert_eq!(super::parse_tab("C:\\a\0b.txt"), Some(("C:\\a".into(), Some("b.txt".into()))));
        assert_eq!(super::parse_tab("C:\\a\0"), Some(("C:\\a".into(), None)));
        assert_eq!(super::parse_tab("\0b"), None);
        assert_eq!(super::parse_tab("junk"), None);
    }

    #[test]
    fn desktop_grid_reaches_the_bottom_row() {
        let cy = super::desktop_row_spacing(1038, 82);
        assert_eq!(cy, 79);
        assert_eq!(1038 / cy, 13);
        assert_eq!(super::desktop_row_spacing(120, 96), 96); // do not squeeze short views excessively
    }

    #[test]
    fn desktop_icons_render_in_a_custom_size_list() {
        unsafe {
            let _ = super::InitCommonControlsEx(&super::INITCOMMONCONTROLSEX {
                dwSize: std::mem::size_of::<super::INITCOMMONCONTROLSEX>() as u32,
                dwICC: super::ICC_LISTVIEW_CLASSES,
            });
            let list = super::ImageList_Create(27, 27, super::ILC_COLOR32 | super::ILC_MASK, 1, 1);
            assert_ne!(list, 0);
            super::DESK_IL.set(list as isize);
            let index = super::desktop_icon(0);
            assert!(index >= 0);
            let icon = super::ImageList_GetIcon(list, index, super::ILD_NORMAL as u32);
            assert!(!icon.is_null());
            super::DestroyIcon(icon);
            super::ImageList_Destroy(list);
            super::DESK_IL.set(0);
        }
    }

    #[test]
    fn desktop_follows_the_bars_current_edge() {
        use winrust_common::style::{Side, Style};
        let top = super::RECT { left: 0, top: 0, right: 1920, bottom: 34 };
        let bottom = super::RECT { left: 0, top: 1046, right: 1920, bottom: 1080 };
        assert_eq!(super::bar_strips(Side::Top, Style::Normal, false, top, 1080), (34, 0));
        assert_eq!(super::bar_strips(Side::Bottom, Style::Normal, false, bottom, 1080), (0, 34));
        assert_eq!(super::bar_strips(Side::Bottom, Style::Tiling, false, top, 1080), (34, 0));
        assert_eq!(super::bar_strips(Side::Top, Style::Normal, true, top, 1080), (0, 0));
    }

    #[test]
    fn typing_a_name_finds_the_row_not_the_first_one() {
        let rows = [None, Some("Apps"), Some("Documentos"), Some("docs.txt"), None, Some("Música"), Some("zip")];
        let at = |i: usize| rows[i].map(str::to_string);
        let find = |start, typed| super::find_row(rows.len(), start, typed, at);
        assert_eq!(find(0, "z"), Some(6)); // used to land on row 0
        assert_eq!(find(0, "DOC"), Some(2)); // case is ignored
        assert_eq!(find(3, "doc"), Some(3)); // the search starts at the given row ...
        assert_eq!(find(4, "doc"), Some(2)); // ... and wraps round to the top
        assert_eq!(find(0, "mú"), Some(5)); // accents are plain characters
        assert_eq!(find(0, "x"), None); // no match: the selection stays
        assert_eq!(find(0, ""), None);
        assert_eq!(find(99, "a"), Some(1)); // a stale start row is clamped
        assert_eq!(super::find_row(0, 0, "a", |_| None), None);
    }

    #[test]
    fn window_place_parses_and_rejects_junk() {
        let (max, r) = super::parse_place("max 10 20 1010 680").unwrap();
        assert!(max);
        assert_eq!((r.left, r.top, r.right, r.bottom), (10, 20, 1010, 680));
        assert!(!super::parse_place("normal -1900 5 -900 700").unwrap().0); // a monitor left of the primary
        assert!(super::parse_place("max 0 0 50 50").is_none()); // collapsed
        assert!(super::parse_place("max 0 0 800").is_none());
        assert!(super::parse_place("big 0 0 800 600").is_none());
        assert!(super::parse_place("").is_none());
        assert_eq!(super::parse_sort("1 0\n"), Some((1, false)));
        assert_eq!(super::parse_sort("3 1"), Some((3, true)));
        assert!(super::parse_sort("9 1").is_none() && super::parse_sort("").is_none());
    }

    #[test]
    fn a_zip_opens_like_a_folder_and_gives_real_files() {
        let d = std::env::temp_dir().join(format!("rx-zipview-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        fs::write(d.join("f.txt"), "hello").unwrap();
        let z = d.join("a.zip");
        let mut w = zipx::Writer::new(fs::File::create(&z).unwrap());
        w.add_prepared(zipx::prepare("inner/f.txt".into(), &d.join("f.txt")).unwrap()).unwrap();
        w.add_prepared(zipx::prepare("top.txt".into(), &d.join("f.txt")).unwrap()).unwrap();
        w.finish().unwrap();
        let names = |dir: &PathBuf| rows_of(dir).unwrap().into_iter().map(|r| format!("{}{}", r.name, if r.dir { "/" } else { "" })).collect::<Vec<_>>();
        assert_eq!(names(&z), ["inner/", "top.txt"]); // folders first
        assert_eq!(names(&z.join("inner")), ["f.txt"]);
        assert!(rows_of(&d.join("nothing.zip")).is_none());
        let paths = [z.join("inner").join("f.txt"), z.join("top.txt")];
        let real = real_paths(&paths).unwrap();
        assert!(real.iter().all(|p| p.is_file() && fs::read_to_string(p).unwrap() == "hello"), "{real:?}");
        assert_eq!(real_paths(&[d.join("f.txt")]).unwrap(), [d.join("f.txt")], "ordinary files stay as they are");
        assert!(zip_names(&[z.join("top.txt"), d.join("f.txt")]).is_none(), "mixed selections are not archive selections");
        let _ = fs::remove_dir_all(&d);
        let _ = fs::remove_dir_all(real[0].parent().unwrap());
    }

    /// By hand (needs the real shell): `cargo test -p rust-explorer system_zip -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn system_zip_is_not_in_the_menu() {
        sh::init();
        let f = std::env::temp_dir().join("rx-menu-dump.txt");
        std::fs::write(&f, "x").unwrap();
        let menu = sh::menu_dump(&[f.clone()]);
        let _ = std::fs::remove_file(f);
        println!("{}", menu.join("
"));
        assert!(menu.iter().any(|l| l.contains("Se&nd to") || l.contains("Send to") || l.contains("&Delete") || l.contains("Delete")), "the menu is there");
        if let Some(n) = sh::system_zip_name() { assert!(!menu.iter().any(|l| l.trim().starts_with(&n)), "{n} should be gone"); }
    }

    use super::*;

    fn r(name: &str, dir: bool, size: u64, time: u64) -> Row { Row { name: name.into(), dir, size, time, icon: -1, thumb: -2 , hdr: false } }
    fn names(v: &[Row]) -> Vec<&str> { v.iter().map(|r| r.name.as_str()).collect() }

    /// A folder name full of what cmd and PowerShell treat as code: both consoles must land in it and run nothing else.
    #[test]
    fn admin_consoles_take_any_folder_name_literally() {
        use std::os::windows::process::CommandExt;
        assert_eq!(ps_cd("a’b'c"), "Set-Location -LiteralPath 'a’’b''c'"); // the console output below is ASCII only
        // the long form: CI's temp folder is a short name (RUNNER~1), which PowerShell prints expanded
        let tmp = fs::canonicalize(env::temp_dir()).unwrap().to_string_lossy().trim_start_matches(r"\\?\").to_string();
        let d = PathBuf::from(tmp).join(format!("rx {} a&b'c;d%PATH%e (f)^g!h$i`j", std::process::id()));
        fs::create_dir_all(&d).unwrap();
        let sys = PathBuf::from(env::var_os("SystemRoot").unwrap()).join("System32");
        let ds = d.to_string_lossy().into_owned();
        let out = std::process::Command::new(sys.join("cmd.exe")).raw_arg(format!("{} && cd", cmd_args(&ds))).stdin(std::process::Stdio::null()).output().unwrap();
        assert_eq!(String::from_utf8_lossy(&out.stdout).lines().find(|l| !l.trim().is_empty()).map(str::trim), Some(ds.as_str()));
        let out = std::process::Command::new(sys.join(r"WindowsPowerShell\v1.0\powershell.exe"))
            .raw_arg(format!("-NoProfile -Command \"{}; (Get-Location).Path\"", ps_cd(&ds)))
            .stdin(std::process::Stdio::null()).output().unwrap();
        let _ = fs::remove_dir(&d);
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), ds);
        assert!(!console_dir(Path::new(r"Portable devices\Phone")) && !console_dir(&d.join(super::BIN)));
    }

    #[test]
    fn desktop_rows_show_file_names_without_shortcut_extensions() {
        assert_eq!(shown_name(r"C:\Users\Public\Desktop\Steam.lnk", true), "Steam");
        assert_eq!(shown_name("Notes.txt", true), "Notes.txt");
        assert_eq!(shown_name(super::BIN, true), "Корзина");
        assert_eq!(shown_name(r"C:\x\Game.URL", true), "Game");
        assert_eq!(shown_name(r"C:\x\Steam.lnk", false), r"C:\x\Steam.lnk");
    }

    #[test]
    fn folders_first_then_by_the_chosen_column() {
        let mut v = vec![r("b.txt", false, 5, 1), r("A", true, 0, 2), r("a.txt", false, 9, 3)];
        sort_rows(&mut v, 0, true);
        assert_eq!(names(&v), ["A", "a.txt", "b.txt"]);
        sort_rows(&mut v, 3, false); // biggest first, the folder still on top
        assert_eq!(names(&v), ["A", "a.txt", "b.txt"]);
        sort_rows(&mut v, 1, true); // oldest first
        assert_eq!(names(&v), ["A", "b.txt", "a.txt"]);
    }

    #[test]
    fn names_compare_naturally() {
        use std::cmp::Ordering::{Equal, Greater, Less};
        use super::natural_cmp as n;
        assert_eq!(n("file2.txt", "file10.txt"), Less);
        assert_eq!(n("file10.txt", "file2.txt"), Greater);
        assert_eq!(n("img 9", "img 10"), Less);
        assert_eq!(n("a", "a"), Equal);
        assert_eq!(n("a", "a1"), Less, "a shorter name goes first");
        assert_eq!(n("1.txt", "a.txt"), Less, "digits come before letters");
        assert_eq!(n("file1", "file01"), Less, "same value: the shorter spelling first");
        assert_eq!(n("file01", "file2"), Less, "leading zeros do not change the value");
        // numbers longer than any integer type still compare by value
        assert_eq!(n("x99999999999999999999999", "x100000000000000000000000"), Less);
        assert_eq!(n("v1.10", "v1.9"), Greater, "each run of digits counts alone");
        assert_eq!(n("\u{43f}\u{440}1", "\u{43f}\u{440}2"), Less, "non-Latin names work too");
    }

    #[test]
    fn natural_order_in_the_list() {
        let mut v = vec![r("f10.txt", false, 0, 0), r("F2.txt", false, 0, 0), r("f1.txt", false, 0, 0), r("d10", true, 0, 0), r("d9", true, 0, 0)];
        sort_rows(&mut v, 0, true);
        assert_eq!(names(&v), ["d9", "d10", "f1.txt", "F2.txt", "f10.txt"]);
        sort_rows(&mut v, 0, false);
        assert_eq!(names(&v), ["d10", "d9", "f10.txt", "F2.txt", "f1.txt"], "descending flips the files, the folders stay on top");
    }

    #[test]
    fn a_command_line_without_a_place_is_this_pc_not_c() {
        let none = |items: &[&str]| super::parse_start_target_opt(items.iter().map(|s| s.to_string()));
        assert!(none(&[]).is_none());
        assert!(none(&["--new-window"]).is_none());
        assert!(none(&["/e"]).is_none());
        assert_eq!(none(&["--new-window", r"D:\x"]).map(|t| t.0), Some(PathBuf::from(r"D:\x")));
    }

    #[test]
    fn search_hit_paths_sort_by_file_name() {
        let mut v = vec![r("C:\\z\\b.txt", false, 1, 1), r("D:\\a\\a.txt", false, 1, 1)];
        sort_rows(&mut v, 0, true);
        assert_eq!(names(&v), ["D:\\a\\a.txt", "C:\\z\\b.txt"]);
    }

    #[test]
    fn history_goes_back_and_forward_and_a_new_visit_drops_the_forward_trail() {
        let mut h = Hist::default();
        for p in ["a", "b", "c"] { h.visit(p.into()); }
        assert_eq!(h.back(), Some("b".into()));
        assert_eq!(h.back(), Some("a".into()));
        assert_eq!(h.back(), None);
        assert_eq!(h.forward(), Some("b".into()));
        h.visit("x".into()); // from b: c is no longer ahead
        assert_eq!(h.forward(), None);
        assert_eq!(h.back(), Some("b".into()));
        h.visit("x".into()); h.visit("x".into()); // same folder twice is one step
        assert_eq!(h.v.len(), 3);
    }

    #[test]
    fn type_and_size_read_like_explorers() {
        // the tests run in Russian (lang!() in a test build), like Explorer's own Type column
        assert_eq!(type_text("x", true), "Папка с файлами");
        assert_eq!(type_text("a.txt", false), "Файл TXT");
        assert_eq!(type_text("C:\\d\\b.tar.gz", false), "Файл GZ");
        assert_eq!(type_text(".gitignore", false), "Файл"); // a dot file has no extension
        assert_eq!(type_text("Makefile", false), "Файл");
        assert_eq!(size_text(1), "1 KB");
        assert_eq!(size_text(2048), "2 KB");
        assert_eq!(size_text(5 << 20), "5.0 MB");
        assert_eq!(size_text(3 << 30), "3.00 GB");
    }

    #[test]
    fn dates_are_formatted_and_zero_is_blank() {
        assert_eq!(date_text(0), "");
        let t = date_text(132_000_000_000_000_000); // some day in 2019, local time zone
        assert!(t.len() == 16 && t.starts_with("20"), "{t}");
    }
}

#[cfg(test)]
mod search_tests {
    #[test]
    fn layout_flip_both_ways() {
        assert_eq!(super::flip_layout("сфкпщ"), "cargo");
        assert_eq!(super::flip_layout("ljrevtyns"), "документы");
        assert_eq!(super::flip_layout("Ыфму"), "Save");
    }
}

#[cfg(test)]
mod folder_change_tests {
    #[test]
    fn a_new_file_moves_the_folders_time() {
        let d = std::env::temp_dir().join(format!("winrust-changed-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        let before = super::changed_at(&d);
        std::thread::sleep(std::time::Duration::from_millis(50));
        std::fs::write(d.join("new.txt"), "x").unwrap();
        let after = super::changed_at(&d);
        let _ = std::fs::remove_dir_all(&d);
        assert_ne!(before, after);
    }
}
