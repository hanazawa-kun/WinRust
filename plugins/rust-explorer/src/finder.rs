//! Search on background threads: the window stays usable, hits arrive in batches (WM_FOUND) and a newer search, a navigation
//! or Esc stops the running one.
use std::{collections::VecDeque, fs, os::windows::fs::MetadataExt, path::{Path, PathBuf}, sync::{Arc, Condvar, Mutex, atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering::Relaxed}}, time::{Duration, Instant}};
use windows_sys::Win32::{Storage::FileSystem::GetDriveTypeW, UI::WindowsAndMessaging::PostMessageW};

/// What a search looks through.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Scope {
    /// The folder of the current tab and everything below it (the default).
    Tree = 0,
    /// Only the files and folders directly in the folder of the current tab.
    Here = 1,
    /// Every drive: the rust-search index where there is one, a walk of the other local disks.
    Drives = 2,
}

impl Scope {
    pub fn from_u8(v: u8) -> Scope { match v { 1 => Scope::Here, 2 => Scope::Drives, _ => Scope::Tree } }
    pub fn next(self) -> Scope { Scope::from_u8((self as u8 + 1) % 3) }
}

pub struct Hit { pub path: String, pub dir: bool, pub size: u64, pub time: u64 }
/// done = Some((stopped at the limit, the hits are for the query typed in the other keyboard layout)).
pub struct Batch { pub run: u32, pub hits: Vec<Hit>, pub done: Option<(bool, bool)> }

pub const MAX_HITS: usize = 5000;
static RUN: AtomicU32 = AtomicU32::new(0);
static RUNNING: AtomicBool = AtomicBool::new(false);

pub fn cancel() { RUN.fetch_add(1, Relaxed); RUNNING.store(false, Relaxed); }
pub fn running() -> bool { RUNNING.load(Relaxed) }

struct Job<'a> {
    q: String,
    alt: String,
    hidden: bool,
    deep: bool,
    found: AtomicUsize,
    cut: AtomicBool,
    other: Mutex<Vec<Hit>>,
    stale: &'a (dyn Fn() -> bool + Sync),
    emit: &'a (dyn Fn(Vec<Hit>) + Sync),
}

impl Job<'_> {
    fn stop(&self) -> bool { self.cut.load(Relaxed) || (self.stale)() }

    fn take(&self, name: &str, out: &mut Vec<Hit>, hit: impl FnOnce() -> Hit) {
        let name = name.to_lowercase();
        if name.contains(&self.q) {
            if self.found.fetch_add(1, Relaxed) < MAX_HITS { out.push(hit()); } else { self.cut.store(true, Relaxed); }
        } else if self.alt != self.q && name.contains(&self.alt) {
            let mut other = self.other.lock().unwrap_or_else(|e| e.into_inner());
            if other.len() < 500 { other.push(hit()); }
        }
    }

    /// One folder: its hits go to `out`, its subfolders to `subs`.
    fn folder(&self, dir: &Path, out: &mut Vec<Hit>, subs: &mut Vec<PathBuf>) {
        if let Some((arc, inner)) = super::zipx::split_zip(dir) {
            for i in super::zipx::list_dir(&arc, &inner).unwrap_or_default() {
                let path = dir.join(&i.name);
                if i.dir && self.deep { subs.push(path.clone()); }
                self.take(&i.name, out, || Hit { path: path.to_string_lossy().into_owned(), dir: i.dir, size: i.size, time: super::zipx::dos_to_filetime(i.time) });
            }
            return;
        }
        for e in fs::read_dir(dir).into_iter().flatten().flatten() {
            if self.stop() { return; }
            // on Windows the attributes, size and time come with the listing: no extra disk access per file
            let Ok(m) = e.metadata() else { continue };
            if !self.hidden && m.file_attributes() & 2 != 0 { continue; }
            if self.deep && m.is_dir() && !m.file_type().is_symlink() { subs.push(e.path()); } // no junction loops
            self.take(&e.file_name().to_string_lossy(), out, || Hit { path: e.path().to_string_lossy().into_owned(), dir: m.is_dir(), size: if m.is_dir() { 0 } else { m.len() }, time: m.last_write_time() });
        }
    }

    /// Breadth first over `roots`, several folders at a time.
    fn walk(&self, roots: Vec<PathBuf>) {
        // (folders waiting, workers busy)
        let queue = Mutex::new((VecDeque::from(roots), 0usize));
        let wake = Condvar::new();
        let workers = std::thread::available_parallelism().map_or(4, |n| n.get()).clamp(2, 8);
        std::thread::scope(|s| {
            for _ in 0..workers {
                s.spawn(|| {
                    let (mut out, mut sent) = (Vec::new(), Instant::now());
                    loop {
                        let dir = {
                            let mut g = queue.lock().unwrap_or_else(|e| e.into_inner());
                            loop {
                                if self.stop() { g.0.clear(); }
                                if let Some(d) = g.0.pop_front() { g.1 += 1; break Some(d); }
                                if g.1 == 0 { break None; }
                                if !out.is_empty() { (self.emit)(std::mem::take(&mut out)); }
                                g = wake.wait_timeout(g, Duration::from_millis(50)).unwrap_or_else(|e| e.into_inner()).0;
                            }
                        };
                        let Some(dir) = dir else { break };
                        let mut subs = Vec::new();
                        self.folder(&dir, &mut out, &mut subs);
                        if out.len() >= 200 || (!out.is_empty() && sent.elapsed() > Duration::from_millis(80)) {
                            (self.emit)(std::mem::take(&mut out));
                            sent = Instant::now();
                        }
                        let mut g = queue.lock().unwrap_or_else(|e| e.into_inner());
                        g.0.extend(subs);
                        g.1 -= 1;
                        wake.notify_all();
                    }
                    if !out.is_empty() { (self.emit)(out); }
                });
            }
        });
    }
}

/// (stopped at the limit, other keyboard layout). `alt` is the query typed in the other layout: used only if `q` finds nothing.
pub fn run(root: &Path, q: &str, alt: &str, scope: Scope, hidden: bool, stale: &(dyn Fn() -> bool + Sync), emit: &(dyn Fn(Vec<Hit>) + Sync)) -> (bool, bool) {
    let job = Job { q: q.to_lowercase(), alt: alt.to_lowercase(), hidden, deep: scope != Scope::Here, found: AtomicUsize::new(0), cut: AtomicBool::new(false), other: Mutex::new(Vec::new()), stale, emit };
    let mut roots = vec![];
    let mut more = false;
    if scope == Scope::Drives {
        for d in 'A'..='Z' {
            if job.stop() { break; }
            if let Some(reply) = super::ask(d, q) {
                let mut hits = vec![];
                for line in reply.lines() {
                    if line.starts_with("... ") { more = true; continue; }
                    let m = fs::metadata(line).ok();
                    if job.found.fetch_add(1, Relaxed) >= MAX_HITS { more = true; break; }
                    hits.push(Hit { path: line.to_string(), dir: m.as_ref().is_some_and(|m| m.is_dir()), size: m.as_ref().map_or(0, |m| if m.is_dir() { 0 } else { m.len() }), time: m.map_or(0, |m| m.last_write_time()) });
                }
                if !hits.is_empty() { (job.emit)(hits); }
                continue;
            }
            let root: Vec<u16> = format!("{d}:\\\0").encode_utf16().collect();
            // removable and fixed disks; network and optical drives would stall the search
            if matches!(unsafe { GetDriveTypeW(root.as_ptr()) }, 2 | 3) { roots.push(PathBuf::from(format!("{d}:\\"))); }
        }
    } else {
        roots.push(root.to_path_buf());
    }
    job.walk(roots);
    let cut = job.cut.load(Relaxed) || more;
    if job.found.load(Relaxed) == 0 {
        let other = std::mem::take(&mut *job.other.lock().unwrap_or_else(|e| e.into_inner()));
        if !other.is_empty() { (job.emit)(other); return (cut, true); }
    }
    (cut, false)
}

/// Starts a search; batches arrive at `hwnd` as `msg` with wp = Box<Batch>. Returns the run number.
pub fn start(hwnd: isize, msg: u32, root: PathBuf, q: String, alt: String, scope: Scope, hidden: bool) -> u32 {
    cancel();
    let run_no = RUN.load(Relaxed);
    RUNNING.store(true, Relaxed);
    std::thread::spawn(move || {
        let q = Arc::new(q);
        let stale = || RUN.load(Relaxed) != run_no;
        let post = |hits: Vec<Hit>, done: Option<(bool, bool)>| {
            if stale() { return; }
            let p = Box::into_raw(Box::new(Batch { run: run_no, hits, done }));
            if unsafe { PostMessageW(hwnd as _, msg, p as usize, 0) } == 0 { drop(unsafe { Box::from_raw(p) }); }
        };
        let done = run(&root, &q, &alt, scope, hidden, &stale, &|h| post(h, None));
        post(Vec::new(), Some(done));
        if !stale() { RUNNING.store(false, Relaxed); }
    });
    run_no
}

pub fn current() -> u32 { RUN.load(Relaxed) }

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn this_folder_only_stays_out_of_subfolders() {
        let d = std::env::temp_dir().join(format!("rx-finder-{}", std::process::id()));
        fs::create_dir_all(d.join("sub")).unwrap();
        fs::write(d.join("a-report.txt"), "x").unwrap();
        fs::write(d.join("sub").join("b-report.txt"), "x").unwrap();
        let count = |scope| {
            let n = AtomicUsize::new(0);
            run(&d, "report", "report", scope, true, &|| false, &|h| { n.fetch_add(h.len(), Relaxed); });
            n.load(Relaxed)
        };
        let got = (count(Scope::Here), count(Scope::Tree));
        let _ = fs::remove_dir_all(&d);
        assert_eq!(got, (1, 2));
    }
}
