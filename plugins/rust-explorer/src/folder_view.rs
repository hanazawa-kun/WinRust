//! The sort order and view of every folder: %APPDATA%\rust-explorer\folders.txt, one `column ascending thumbs<TAB>path` line
//! per folder, the last changed last. A folder that is not listed opens with the default of the Settings menu.
use std::{fs, path::{Path, PathBuf}};

/// column: 0 name, 1 modified, 2 type, 3 size (as sort_rows).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct View { pub col: usize, pub asc: bool, pub thumbs: bool }

/// The oldest entries are dropped beyond this.
const MAX: usize = 3000;

fn file() -> PathBuf { PathBuf::from(std::env::var_os("APPDATA").unwrap_or_default()).join(r"rust-explorer\folders.txt") }

/// Windows paths ignore case, and "C:\a\" is "C:\a".
fn key(p: &Path) -> String { p.to_string_lossy().trim_end_matches('\\').to_lowercase() }

fn parse(text: &str) -> Vec<(String, View)> {
    text.lines().filter_map(|line| {
        let (v, path) = line.split_once('\t')?;
        let mut n = v.split(' ');
        let col: usize = n.next()?.parse().ok().filter(|&c| c <= 3)?;
        let (asc, thumbs) = (n.next()? == "1", n.next()? == "1");
        Some((path.to_string(), View { col, asc, thumbs }))
    }).collect()
}

fn render(all: &[(String, View)]) -> String {
    all.iter().map(|(p, v)| format!("{} {} {}\t{p}\n", v.col, u8::from(v.asc), u8::from(v.thumbs))).collect()
}

fn put(all: &mut Vec<(String, View)>, path: String, v: View) {
    all.retain(|(p, _)| *p != path);
    all.push((path, v));
    if all.len() > MAX { all.drain(..all.len() - MAX); }
}

// The file is read every time: it is small, and several windows share it.
fn read() -> Vec<(String, View)> { parse(&fs::read_to_string(file()).unwrap_or_default()) }

pub fn lookup(dir: &Path) -> Option<View> {
    let k = key(dir);
    read().into_iter().find(|(p, _)| *p == k).map(|(_, v)| v)
}

pub fn remember(dir: &Path, v: View) {
    let mut all = read();
    put(&mut all, key(dir), v);
    let f = file();
    let _ = fs::create_dir_all(f.parent().unwrap_or(&f));
    let tmp = f.with_extension("tmp");
    if fs::write(&tmp, render(&all)).is_ok() { let _ = fs::rename(&tmp, &f); }
}

/// Every folder opens with the default again.
pub fn forget_all() { let _ = fs::remove_file(file()); }

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn views_round_trip_and_the_last_change_wins() {
        let a = View { col: 3, asc: false, thumbs: true };
        let b = View { col: 1, asc: true, thumbs: false };
        let mut all = Vec::new();
        put(&mut all, key(Path::new(r"C:\A\")), a);
        put(&mut all, key(Path::new(r"c:\a")), b);
        assert_eq!(parse(&render(&all)), vec![(r"c:\a".to_string(), b)]);
        assert!(parse("junk\n9 1 1\tc:\\x\n").is_empty());
    }
}
