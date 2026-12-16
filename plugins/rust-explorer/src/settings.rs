//! rust-explorer's own settings (thumbnail size, label lines, row height, the view, "restore the last session") and the
//! saved session (the open tabs and the active one). Plain text files in %APPDATA%\rust-explorer: `settings.txt`
//! (`key=value` lines) and `session.txt` (`active=N`, then one `tab=path` line per tab).
use std::{fs, path::{Path, PathBuf}, sync::atomic::{AtomicBool, AtomicI32, Ordering::Relaxed}};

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

pub fn set_thumb_size(v: i32) { THUMB.store(clamp_thumb(v), Relaxed); save(); }
pub fn set_label_lines(v: i32) { LINES.store(v.clamp(1, 2), Relaxed); save(); }
pub fn set_row_height(v: i32) { ROW.store(if ROW_HEIGHTS.contains(&v) { v } else { ROW_DEFAULT }, Relaxed); save(); }
pub fn set_restore_session(on: bool) { RESTORE.store(on, Relaxed); save(); }
pub fn set_thumb_view(on: bool) { if THUMB_VIEW.swap(on, Relaxed) != on { save(); } }

/// Everything back to the defaults (the saved session stays).
pub fn reset() {
    THUMB.store(THUMB_DEFAULT, Relaxed);
    LINES.store(2, Relaxed);
    ROW.store(ROW_DEFAULT, Relaxed);
    RESTORE.store(true, Relaxed);
    save();
}

fn render() -> String {
    format!(
        "thumb={}\nlines={}\nrows={}\nrestore={}\nview={}\n",
        thumb_size(), label_lines(), row_height(), u8::from(restore_session()), if thumb_view() { "thumbs" } else { "details" }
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

pub fn parse_session(text: &str) -> Option<(Vec<PathBuf>, usize)> {
    let mut active = 0usize;
    let mut tabs = Vec::new();
    for line in text.lines() {
        if let Some(v) = line.strip_prefix("active=") { active = v.trim().parse().unwrap_or(0); }
        else if let Some(p) = line.strip_prefix("tab=") { if !p.trim().is_empty() { tabs.push(PathBuf::from(p.trim_end_matches('\r'))); } }
    }
    (!tabs.is_empty()).then(|| { let a = active.min(tabs.len() - 1); (tabs, a) })
}

pub fn read_session() -> Option<(Vec<PathBuf>, usize)> { parse_session(&fs::read_to_string(session_file()).ok()?) }

/// Writes the session when it changed since the last write (it is called after every navigation).
pub fn write_session(tabs: &[PathBuf], active: usize) {
    thread_local!(static LAST: std::cell::RefCell<String> = const { std::cell::RefCell::new(String::new()) });
    let text = render_session(tabs, active);
    if text == "active=0\n" { return; } // nothing worth keeping (no tab yet)
    if LAST.with_borrow(|l| *l == text) { return; }
    let f = session_file();
    let _ = fs::create_dir_all(f.parent().unwrap_or(&f));
    if fs::write(f, &text).is_ok() { LAST.with_borrow_mut(|l| *l = text); }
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
    fn session_junk_gives_nothing() {
        assert!(parse_session("").is_none());
        assert!(parse_session("active=3\n").is_none());
        let (tabs, active) = parse_session("active=9\ntab=C:\\x\n").unwrap();
        assert_eq!((tabs.len(), active), (1, 0));
    }
}
