//! rust-explorer's own settings (thumbnail size, label lines, row height, the view, "restore the last session", natural
//! sort, what opens pictures and .zip files) and the saved session (the open tabs and the active one). Plain text files in
//! %APPDATA%\rust-explorer: `settings.txt` (`key=value` lines) and `session.txt` (`active=N`, then one `tab=path` line per tab).
use std::{fs, path::{Path, PathBuf}, sync::atomic::{AtomicBool, AtomicI32, AtomicU8, Ordering::Relaxed}};
use crate::{finder::Scope, folder_view::View};

pub const THUMB_MIN: i32 = 48;
pub const THUMB_MAX: i32 = 256;
pub const THUMB_STEP: i32 = 16;
pub const THUMB_DEFAULT: i32 = 96;
/// The size presets of the View menu (px).
pub const THUMB_PRESETS: [i32; 5] = [64, 96, 128, 192, 256];
/// The row heights of the details view (px at 100 %): compact, normal, comfortable.
pub const ROW_HEIGHTS: [i32; 3] = [28, 36, 44];
pub const ROW_DEFAULT: i32 = 36;

static THUMB: AtomicI32 = AtomicI32::new(THUMB_DEFAULT);
static LINES: AtomicI32 = AtomicI32::new(2);
static ROW: AtomicI32 = AtomicI32::new(ROW_DEFAULT);
static RESTORE: AtomicBool = AtomicBool::new(true);
static THUMB_VIEW: AtomicBool = AtomicBool::new(false);
/// Natural sort order of names (file2 before file10): on unless it is switched off.
static NATURAL: AtomicBool = AtomicBool::new(true);
static OPEN: AtomicU8 = AtomicU8::new(0);
/// Hidden files and folders are listed: on unless it is switched off (Ctrl+H).
static HIDDEN: AtomicBool = AtomicBool::new(true);
/// Every folder keeps its own sort order and view (folder_view.rs).
static REMEMBER: AtomicBool = AtomicBool::new(true);
/// The default sort of a folder: column (0 name, 1 modified, 2 type, 3 size) and direction. The default view is THUMB_VIEW.
static DEF_COL: AtomicU8 = AtomicU8::new(0);
static DEF_ASC: AtomicBool = AtomicBool::new(true);
/// finder::Scope as a number: 0 the folder and below (default), 1 this folder only, 2 every drive.
static SCOPE: AtomicU8 = AtomicU8::new(0);

/// Tab width: the limits (px at 100 %) and the two ways to choose it. Adaptive: a tab is as wide as its folder name, between
/// the minimum and the maximum. Fixed: every tab is `TAB_FIXED` wide. Either way the tabs never shrink to fit the window: when
/// they do not fit, the bar runs past the window edge and slides (wheel + Shift, the arrows at its ends, a drag).
pub const TAB_MIN_LIMIT: i32 = 60;
pub const TAB_MAX_LIMIT: i32 = 480;
pub const TAB_MIN_DEFAULT: i32 = 110;
pub const TAB_MAX_DEFAULT: i32 = 260;
pub const TAB_FIXED_DEFAULT: i32 = 180;
/// Presets of the Settings menu (px at 100 %).
pub const TAB_MIN_PRESETS: [i32; 4] = [80, 110, 140, 180];
pub const TAB_MAX_PRESETS: [i32; 4] = [200, 260, 340, 440];
pub const TAB_FIXED_PRESETS: [i32; 4] = [140, 180, 220, 280];
static TAB_ADAPTIVE: AtomicBool = AtomicBool::new(true);
static TAB_MIN: AtomicI32 = AtomicI32::new(TAB_MIN_DEFAULT);
static TAB_MAX: AtomicI32 = AtomicI32::new(TAB_MAX_DEFAULT);
static TAB_FIXED: AtomicI32 = AtomicI32::new(TAB_FIXED_DEFAULT);
/// A folder shows up to four pictures from inside it in the thumbnail view: on unless it is switched off.
static FOLDER_PREVIEW: AtomicBool = AtomicBool::new(true);

/// What a double click / Enter does with the kinds of files rust-explorer can show itself (pictures in the photo viewer,
/// .zip as a folder).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum OpenMode {
    /// The default: the app the user picked in Windows ("Open with" > "Always") wins; without such a choice the built-in viewer opens it.
    Auto = 0,
    /// Always the app Windows has for the file type, as Explorer does.
    System = 1,
    /// Always the built-in viewer (photo viewer, .zip as a folder).
    Builtin = 2,
}

fn dir() -> PathBuf { PathBuf::from(std::env::var_os("APPDATA").unwrap_or_default()).join("rust-explorer") }
fn settings_file() -> PathBuf { dir().join("settings.txt") }
fn session_file() -> PathBuf { dir().join("session.txt") }

/// Thumbnail edge in px, always inside THUMB_MIN..=THUMB_MAX and a multiple of 8 (image lists like round sizes).
pub fn clamp_thumb(v: i32) -> i32 { ((v.clamp(THUMB_MIN, THUMB_MAX) + 4) / 8 * 8).clamp(THUMB_MIN, THUMB_MAX) }

pub fn thumb_size() -> i32 { THUMB.load(Relaxed) }
/// Lines of the file name under a thumbnail: 1 or 2.
pub fn label_lines() -> i32 { LINES.load(Relaxed) }
pub fn row_height() -> i32 { ROW.load(Relaxed) }
pub fn restore_session() -> bool { RESTORE.load(Relaxed) }
pub fn thumb_view() -> bool { THUMB_VIEW.load(Relaxed) }
impl OpenMode {
    /// The word in settings.txt; an unknown word is the default.
    fn parse(v: &str) -> OpenMode { match v { "system" => OpenMode::System, "builtin" => OpenMode::Builtin, _ => OpenMode::Auto } }
    fn word(self) -> &'static str { match self { OpenMode::Auto => "auto", OpenMode::System => "system", OpenMode::Builtin => "builtin" } }
}

pub fn natural_sort() -> bool { NATURAL.load(Relaxed) }
pub fn open_mode() -> OpenMode { match OPEN.load(Relaxed) { 1 => OpenMode::System, 2 => OpenMode::Builtin, _ => OpenMode::Auto } }

pub fn set_thumb_size(v: i32) { THUMB.store(clamp_thumb(v), Relaxed); save(); }
pub fn set_label_lines(v: i32) { LINES.store(v.clamp(1, 2), Relaxed); save(); }
pub fn set_row_height(v: i32) { ROW.store(if ROW_HEIGHTS.contains(&v) { v } else { ROW_DEFAULT }, Relaxed); save(); }
pub fn set_restore_session(on: bool) { RESTORE.store(on, Relaxed); save(); }
pub fn show_hidden() -> bool { HIDDEN.load(Relaxed) }
pub fn set_show_hidden(on: bool) { HIDDEN.store(on, Relaxed); save(); }
pub fn remember_views() -> bool { REMEMBER.load(Relaxed) }
pub fn set_remember_views(on: bool) { REMEMBER.store(on, Relaxed); save(); }
pub fn default_view() -> View { View { col: DEF_COL.load(Relaxed) as usize, asc: DEF_ASC.load(Relaxed), thumbs: thumb_view() } }
pub fn set_default_view(v: View) {
    DEF_COL.store(v.col.min(3) as u8, Relaxed);
    DEF_ASC.store(v.asc, Relaxed);
    THUMB_VIEW.store(v.thumbs, Relaxed);
    save();
}
pub fn search_scope() -> Scope { Scope::from_u8(SCOPE.load(Relaxed)) }
pub fn set_search_scope(s: Scope) { SCOPE.store(s as u8, Relaxed); save(); }
/// False for a settings file written before the default sort existed.
pub fn has_default_sort() -> bool { fs::read_to_string(settings_file()).is_ok_and(|t| t.contains("defcol=")) }
pub fn set_natural_sort(on: bool) { NATURAL.store(on, Relaxed); save(); }
pub fn set_open_mode(m: OpenMode) { OPEN.store(m as u8, Relaxed); save(); }

pub fn tab_adaptive() -> bool { TAB_ADAPTIVE.load(Relaxed) }
pub fn tab_min() -> i32 { TAB_MIN.load(Relaxed) }
pub fn tab_max() -> i32 { TAB_MAX.load(Relaxed) }
pub fn tab_fixed() -> i32 { TAB_FIXED.load(Relaxed) }
pub fn folder_preview() -> bool { FOLDER_PREVIEW.load(Relaxed) }
pub fn set_folder_preview(on: bool) { FOLDER_PREVIEW.store(on, Relaxed); save(); }
pub fn set_tab_adaptive(on: bool) { TAB_ADAPTIVE.store(on, Relaxed); save(); }
/// The minimum never passes the maximum (and the other way round): the one that was not changed gives way.
pub fn set_tab_min(v: i32) {
    let v = v.clamp(TAB_MIN_LIMIT, TAB_MAX_LIMIT);
    TAB_MIN.store(v, Relaxed);
    if TAB_MAX.load(Relaxed) < v { TAB_MAX.store(v, Relaxed); }
    save();
}
pub fn set_tab_max(v: i32) {
    let v = v.clamp(TAB_MIN_LIMIT, TAB_MAX_LIMIT);
    TAB_MAX.store(v, Relaxed);
    if TAB_MIN.load(Relaxed) > v { TAB_MIN.store(v, Relaxed); }
    save();
}
pub fn set_tab_fixed(v: i32) { TAB_FIXED.store(v.clamp(TAB_MIN_LIMIT, TAB_MAX_LIMIT), Relaxed); save(); }

/// The width of a tab whose label needs `text_w` px: the fixed width, or the text plus `pad` (the room for the padding and the
/// close button), kept between the minimum and the maximum. Every argument is in the same unit (the caller's device px).
pub fn tab_width_with(adaptive: bool, min: i32, max: i32, fixed: i32, text_w: i32, pad: i32) -> i32 {
    let (lo, hi) = (min.min(max), min.max(max));
    if adaptive { (text_w + pad).clamp(lo, hi) } else { fixed }
}
/// Left padding (14) + close button side (30) of a tab, px at 100 %.
pub const TAB_PAD: i32 = 44;

/// Everything back to the defaults (the saved session stays).
pub fn reset() {
    THUMB.store(THUMB_DEFAULT, Relaxed);
    LINES.store(2, Relaxed);
    ROW.store(ROW_DEFAULT, Relaxed);
    RESTORE.store(true, Relaxed);
    NATURAL.store(true, Relaxed);
    OPEN.store(OpenMode::Auto as u8, Relaxed);
    HIDDEN.store(true, Relaxed);
    REMEMBER.store(true, Relaxed);
    DEF_COL.store(0, Relaxed);
    DEF_ASC.store(true, Relaxed);
    THUMB_VIEW.store(false, Relaxed);
    SCOPE.store(0, Relaxed);
    TAB_ADAPTIVE.store(true, Relaxed);
    TAB_MIN.store(TAB_MIN_DEFAULT, Relaxed);
    TAB_MAX.store(TAB_MAX_DEFAULT, Relaxed);
    TAB_FIXED.store(TAB_FIXED_DEFAULT, Relaxed);
    FOLDER_PREVIEW.store(true, Relaxed);
    save();
}

fn render() -> String {
    format!(
        "thumb={}\nlines={}\nrows={}\nrestore={}\nview={}\nnatural={}\nopen={}\nhidden={}\nremember={}\ndefcol={}\ndefasc={}\nscope={}\ntabfit={}\ntabmin={}\ntabmax={}\ntabfixed={}\nfolderpreview={}\n",
        thumb_size(), label_lines(), row_height(), u8::from(restore_session()), if thumb_view() { "thumbs" } else { "details" },
        u8::from(natural_sort()), open_mode().word(),
        u8::from(show_hidden()), u8::from(remember_views()), DEF_COL.load(Relaxed), u8::from(DEF_ASC.load(Relaxed)), SCOPE.load(Relaxed),
        if tab_adaptive() { "adaptive" } else { "fixed" }, tab_min(), tab_max(), tab_fixed(), u8::from(folder_preview())
    )
}

/// Applies the lines of a settings file; unknown keys and junk values are ignored (a hand-edited file must not break the start).
fn apply(text: &str) {
    for line in text.lines() {
        let Some((k, v)) = line.split_once('=') else { continue };
        let v = v.trim();
        match k.trim() {
            "thumb" => if let Ok(n) = v.parse::<i32>() { THUMB.store(clamp_thumb(n), Relaxed) },
            "lines" => if let Ok(n) = v.parse::<i32>() { LINES.store(n.clamp(1, 2), Relaxed) },
            "rows" => if let Ok(n) = v.parse::<i32>() { ROW.store(if ROW_HEIGHTS.contains(&n) { n } else { ROW_DEFAULT }, Relaxed) },
            "restore" => RESTORE.store(v != "0", Relaxed),
            "view" => THUMB_VIEW.store(v == "thumbs", Relaxed),
            "natural" => NATURAL.store(v != "0", Relaxed),
            "open" => OPEN.store(OpenMode::parse(v) as u8, Relaxed),
            "hidden" => HIDDEN.store(v != "0", Relaxed),
            "remember" => REMEMBER.store(v != "0", Relaxed),
            "defcol" => if let Ok(n) = v.parse::<u8>() { DEF_COL.store(n.min(3), Relaxed) },
            "defasc" => DEF_ASC.store(v != "0", Relaxed),
            "scope" => if let Ok(n) = v.parse::<u8>() { SCOPE.store(n.min(2), Relaxed) },
            "tabfit" => TAB_ADAPTIVE.store(v != "fixed", Relaxed),
            "tabmin" => if let Ok(n) = v.parse::<i32>() { TAB_MIN.store(n.clamp(TAB_MIN_LIMIT, TAB_MAX_LIMIT), Relaxed) },
            "tabmax" => if let Ok(n) = v.parse::<i32>() { TAB_MAX.store(n.clamp(TAB_MIN_LIMIT, TAB_MAX_LIMIT), Relaxed) },
            "tabfixed" => if let Ok(n) = v.parse::<i32>() { TAB_FIXED.store(n.clamp(TAB_MIN_LIMIT, TAB_MAX_LIMIT), Relaxed) },
            "folderpreview" => FOLDER_PREVIEW.store(v != "0", Relaxed),
            _ => {}
        }
    }
}

pub fn load() {
    if let Ok(text) = fs::read_to_string(settings_file()) { apply(&text); }
}

fn save() {
    let f = settings_file();
    let _ = fs::create_dir_all(f.parent().unwrap_or(&f));
    let _ = fs::write(f, render());
}

// ---------- the session ----------

/// A tab worth saving: a local path, "This PC" or a path inside a .zip. Network shares and phones are left out, because
/// a share that is gone would stall the next start.
pub fn savable(p: &Path) -> bool {
    let s = p.to_string_lossy();
    !s.is_empty() && !s.starts_with(r"\\") && (winrust_common::is_this_pc_address(&s) || p.is_absolute())
}

pub fn render_session(tabs: &[PathBuf], active: usize) -> String {
    // `active` counts only the tabs that are written, so it is moved when an unsavable tab in front of it is dropped
    let kept: Vec<&PathBuf> = tabs.iter().filter(|p| savable(p)).collect();
    let pos = tabs.iter().take(active).filter(|p| savable(p)).count();
    let mut out = format!("active={}\n", pos.min(kept.len().saturating_sub(1)));
    for p in kept { out.push_str(&format!("tab={}\n", p.to_string_lossy())); }
    out
}

/// More tabs than this in a session file is junk (or a runaway): the rest is ignored rather than opened.
pub const MAX_SESSION_TABS: usize = 100;

pub fn parse_session(text: &str) -> Option<(Vec<PathBuf>, usize)> {
    let mut active = 0usize;
    let mut tabs = Vec::new();
    for line in text.trim_start_matches('\u{feff}').lines() {
        if let Some(v) = line.strip_prefix("active=") { active = v.trim().parse().unwrap_or(0); }
        else if let Some(p) = line.strip_prefix("tab=") { if !p.trim().is_empty() && tabs.len() < MAX_SESSION_TABS { tabs.push(PathBuf::from(p.trim_end_matches('\r'))); } }
    }
    (!tabs.is_empty()).then(|| { let a = active.min(tabs.len() - 1); (tabs, a) })
}

pub fn read_session() -> Option<(Vec<PathBuf>, usize)> { parse_session(&fs::read_to_string(session_file()).ok()?) }

/// Writes the session when it changed since the last write (it is called after every navigation).
/// The file is written to a temp name and renamed over the old one, so a crash or a power cut in the middle of the write
/// never leaves a half-written session behind.
pub fn write_session(tabs: &[PathBuf], active: usize) {
    thread_local!(static LAST: std::cell::RefCell<String> = const { std::cell::RefCell::new(String::new()) });
    let text = render_session(tabs, active);
    if text == "active=0\n" { return; } // nothing worth keeping (no tab yet)
    if LAST.with_borrow(|l| *l == text) { return; }
    let f = session_file();
    let _ = fs::create_dir_all(f.parent().unwrap_or(&f));
    let tmp = f.with_extension("tmp");
    let ok = (fs::write(&tmp, &text).is_ok() && fs::rename(&tmp, &f).is_ok()) || fs::write(&f, &text).is_ok();
    if ok { LAST.with_borrow_mut(|l| *l = text); } else { let _ = fs::remove_file(&tmp); }
}

// ---------- who keeps the session ----------

static OWNER: AtomicBool = AtomicBool::new(false);

/// Several windows are separate processes, and every one of them used to rewrite session.txt on each navigation (the last
/// one to move won) and to bring the whole last session back at its start: a second window then opened the same tabs again.
/// Now one window at a time owns the session: the first to ask gets a named mutex, and only the owner saves it and restores
/// it. Any other window starts on This PC with a single tab. The owner's process ending frees the name, so the next window
/// that asks (when it saves) takes over.
pub fn claim_session() -> bool {
    if OWNER.load(Relaxed) { return true; }
    use windows_sys::Win32::{Foundation::{CloseHandle, ERROR_ALREADY_EXISTS, GetLastError}, System::Threading::CreateMutexW};
    let name: Vec<u16> = "Local\\rust-explorer-session\0".encode_utf16().collect();
    unsafe {
        let h = CreateMutexW(std::ptr::null(), 0, name.as_ptr());
        if h.is_null() { return false; } // no access: another (elevated) rust-explorer owns it
        if GetLastError() == ERROR_ALREADY_EXISTS { CloseHandle(h); return false; }
        // the handle is kept on purpose: the mutex lives exactly as long as this process
    }
    OWNER.store(true, Relaxed);
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn thumb_sizes_are_clamped_and_rounded() {
        assert_eq!(clamp_thumb(10), THUMB_MIN);
        assert_eq!(clamp_thumb(1000), THUMB_MAX);
        assert_eq!(clamp_thumb(100), 104);
        assert_eq!(clamp_thumb(96), 96);
        assert_eq!(clamp_thumb(112), 112);
    }

    #[test]
    fn session_round_trips_and_moves_the_active_tab() {
        let tabs = vec![PathBuf::from(r"C:\a"), PathBuf::from(r"\\server\share"), PathBuf::from(r"D:\b")];
        let text = render_session(&tabs, 2);
        let (back, active) = parse_session(&text).unwrap();
        assert_eq!(back, vec![PathBuf::from(r"C:\a"), PathBuf::from(r"D:\b")]);
        assert_eq!(active, 1, "the share in front was dropped, so the active tab moves up");
    }

    #[test]
    fn session_reading_is_capped_and_survives_a_bom() {
        let mut text = String::from("\u{feff}active=1\n");
        for i in 0..(MAX_SESSION_TABS + 10) { text.push_str(&format!("tab=C:\\t{i}\n")); }
        let (tabs, active) = parse_session(&text).unwrap();
        assert_eq!((tabs.len(), active), (MAX_SESSION_TABS, 1));
    }

    #[test]
    fn open_mode_words_round_trip_and_junk_is_the_default() {
        for m in [OpenMode::Auto, OpenMode::System, OpenMode::Builtin] { assert_eq!(OpenMode::parse(m.word()), m); }
        assert_eq!(OpenMode::parse("junk"), OpenMode::Auto);
        assert_eq!(OpenMode::parse(""), OpenMode::Auto);
    }

    #[test]
    fn tab_width_follows_the_text_between_the_limits_or_is_fixed() {
        // adaptive: text + padding, never under the minimum, never over the maximum
        assert_eq!(tab_width_with(true, 110, 260, 180, 20, TAB_PAD), 110);
        assert_eq!(tab_width_with(true, 110, 260, 180, 100, TAB_PAD), 100 + TAB_PAD);
        assert_eq!(tab_width_with(true, 110, 260, 180, 900, TAB_PAD), 260);
        // fixed: the text does not matter
        assert_eq!(tab_width_with(false, 110, 260, 180, 20, TAB_PAD), 180);
        assert_eq!(tab_width_with(false, 110, 260, 180, 900, TAB_PAD), 180);
        // limits given the wrong way round still give a sane width
        assert_eq!(tab_width_with(true, 300, 200, 180, 50, TAB_PAD), 200);
    }

    #[test]
    fn tab_settings_are_clamped_and_round_trip() {
        apply("tabfit=fixed\ntabmin=5\ntabmax=99999\ntabfixed=200\nfolderpreview=0\n");
        assert!(!tab_adaptive());
        assert_eq!((tab_min(), tab_max(), tab_fixed()), (TAB_MIN_LIMIT, TAB_MAX_LIMIT, 200));
        assert!(!folder_preview());
        let text = render();
        assert!(text.contains("tabfit=fixed") && text.contains("folderpreview=0"));
        apply("tabfit=adaptive\ntabmin=110\ntabmax=260\ntabfixed=180\nfolderpreview=1\n");
        assert!(tab_adaptive() && folder_preview());
    }

    #[test]
    fn session_junk_gives_nothing() {
        assert!(parse_session("").is_none());
        assert!(parse_session("active=3\n").is_none());
        let (tabs, active) = parse_session("active=9\ntab=C:\\x\n").unwrap();
        assert_eq!((tabs.len(), active), (1, 0));
    }
}
