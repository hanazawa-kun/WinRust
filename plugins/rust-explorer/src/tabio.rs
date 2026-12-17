//! Tab paths as plain text (one full path per line, one line per tab), to and from a .txt file or the clipboard.
use std::path::PathBuf;
use windows::{core::{HSTRING, w}, Win32::{Foundation::{GlobalFree, HANDLE, HGLOBAL, HWND}, System::{Com::{CLSCTX_INPROC_SERVER, CoCreateInstance, CoTaskMemFree}, DataExchange::{CloseClipboard, EmptyClipboard, GetClipboardData, OpenClipboard, SetClipboardData}, Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock}}, UI::Shell::{Common::COMDLG_FILTERSPEC, FileOpenDialog, FileSaveDialog, IFileDialog, SIGDN_FILESYSPATH}}};
use winrust_common::{THIS_PC, is_this_pc_address};

const CF_UNICODETEXT: u32 = 13;
const PC: &str = "This PC";

/// CRLF, so Notepad shows one tab per line.
pub fn render(tabs: &[PathBuf]) -> String {
    tabs.iter().filter(|p| !p.as_os_str().is_empty()).map(|p| if p.as_os_str() == THIS_PC { format!("{PC}\r\n") } else { format!("{}\r\n", p.display()) }).collect()
}

/// Blank lines are skipped; quotes of "Copy as path" are removed.
pub fn parse(text: &str) -> Vec<PathBuf> {
    text.trim_start_matches('\u{feff}').lines().map(|l| l.trim().trim_matches('"').trim()).filter(|l| !l.is_empty())
        .map(|l| if l.eq_ignore_ascii_case(PC) || is_this_pc_address(l) { PathBuf::from(THIS_PC) } else { PathBuf::from(l) })
        .collect()
}

/// UTF-8, or UTF-16 as Notepad's "Unicode" writes it.
pub fn decode(b: &[u8]) -> String {
    let wide = |le: bool| String::from_utf16_lossy(&b[2..].chunks_exact(2).map(|c| if le { u16::from_le_bytes([c[0], c[1]]) } else { u16::from_be_bytes([c[0], c[1]]) }).collect::<Vec<_>>());
    match b {
        [0xFF, 0xFE, ..] => wide(true),
        [0xFE, 0xFF, ..] => wide(false),
        _ => String::from_utf8_lossy(b).into_owned(),
    }
}

/// The system Save / Open dialog for a .txt file; None = cancelled.
pub fn pick(owner: *mut std::ffi::c_void, save: bool) -> Option<PathBuf> {
    unsafe {
        let d: IFileDialog = CoCreateInstance(if save { &FileSaveDialog } else { &FileOpenDialog }, None, CLSCTX_INPROC_SERVER).ok()?;
        let types = [COMDLG_FILTERSPEC { pszName: w!("Text (*.txt)"), pszSpec: w!("*.txt") }, COMDLG_FILTERSPEC { pszName: w!("All files"), pszSpec: w!("*.*") }];
        d.SetFileTypes(&types).ok()?;
        d.SetDefaultExtension(w!("txt")).ok()?;
        if save { d.SetFileName(&HSTRING::from("tabs.txt")).ok()?; }
        d.Show(Some(HWND(owner))).ok()?;
        let p = d.GetResult().ok()?.GetDisplayName(SIGDN_FILESYSPATH).ok()?;
        let s = p.to_string().ok();
        CoTaskMemFree(Some(p.0 as _));
        s.map(PathBuf::from)
    }
}

pub fn clip_write(owner: *mut std::ffi::c_void, text: &str) -> bool {
    let u: Vec<u16> = text.encode_utf16().chain([0]).collect();
    unsafe {
        if OpenClipboard(Some(HWND(owner))).is_err() { return false; }
        let ok = (|| {
            EmptyClipboard().ok()?;
            let mem: HGLOBAL = GlobalAlloc(GMEM_MOVEABLE, u.len() * 2).ok()?;
            let p = GlobalLock(mem) as *mut u16;
            if p.is_null() { let _ = GlobalFree(Some(mem)); return None; }
            std::ptr::copy_nonoverlapping(u.as_ptr(), p, u.len());
            let _ = GlobalUnlock(mem);
            // the clipboard owns the memory once this succeeds
            if SetClipboardData(CF_UNICODETEXT, Some(HANDLE(mem.0))).is_err() { let _ = GlobalFree(Some(mem)); return None; }
            Some(())
        })().is_some();
        let _ = CloseClipboard();
        ok
    }
}

pub fn clip_read(owner: *mut std::ffi::c_void) -> Option<String> {
    unsafe {
        OpenClipboard(Some(HWND(owner))).ok()?;
        let text = (|| {
            let h = GetClipboardData(CF_UNICODETEXT).ok()?;
            let mem = HGLOBAL(h.0);
            let p = GlobalLock(mem) as *const u16;
            if p.is_null() { return None; }
            let all = std::slice::from_raw_parts(p, GlobalSize(mem) / 2);
            let s = String::from_utf16_lossy(&all[..all.iter().position(|&c| c == 0).unwrap_or(all.len())]);
            let _ = GlobalUnlock(mem);
            Some(s)
        })();
        let _ = CloseClipboard();
        text
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_line_is_one_tab() {
        let text = "\u{feff}C:\\Users\\Kei\\Downloads\r\n\r\n\"C:\\Users\\Kei\\Desktop\\Random\\-\"\nThis PC\n";
        let tabs = parse(text);
        assert_eq!(tabs, [PathBuf::from(r"C:\Users\Kei\Downloads"), PathBuf::from(r"C:\Users\Kei\Desktop\Random\-"), PathBuf::from(THIS_PC)]);
        assert_eq!(parse(&render(&tabs)), tabs);
        assert_eq!(decode(&[0xFF, 0xFE, b'a', 0]), "a");
    }
}
