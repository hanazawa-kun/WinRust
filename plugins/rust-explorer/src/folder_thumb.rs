//! The picture of a folder in the thumbnail view: up to four pictures picked at random from inside it, as a 2 x 2 mosaic, so a
//! folder tells what it holds without being opened. The picking, the mosaic and the pixel conversion live here; the shell
//! thumbnails of the pictures are asked for by `sh::folder_mosaic` (main.rs), which hands them over as `Cell`s.
//!
//! Pixels are 0xAARRGGBB with premultiplied alpha (what the shell's thumbnails and the image list use).
#![allow(unsafe_op_in_unsafe_fn)]
use std::{ffi::c_void, fs, path::{Path, PathBuf}};
use windows_sys::Win32::Graphics::Gdi::*;

/// The kinds of file that make a folder's mosaic (the ones the photo viewer opens).
const PICTURES: [&str; 11] = ["jpg", "jpeg", "jfif", "png", "bmp", "gif", "tif", "tiff", "webp", "heic", "avif"];
/// A folder with more entries than this is only read up to here: the mosaic must not wait for a huge listing.
const SCAN_LIMIT: usize = 4000;

/// What is under the cells: the card the mosaic sits on, and a cell that has no picture.
const PLATE: u32 = 0x382C_2C2C;
const EMPTY: u32 = 0x503C_3C3C;
/// A picture with see-through parts is laid on this grey, so the cell is solid.
const BACKDROP: u32 = 0x2B;

/// One picture, as the shell made it.
pub struct Cell { pub w: i32, pub h: i32, pub px: Vec<u32> }

impl Cell {
    /// A bitmap without an alpha channel comes out of GetDIBits with every alpha 0: it is a solid picture, not an invisible one.
    pub fn new(w: i32, h: i32, mut px: Vec<u32>) -> Option<Cell> {
        if w <= 0 || h <= 0 || px.len() < (w as usize) * (h as usize) { return None; }
        if px.iter().all(|p| p >> 24 == 0) { px.iter_mut().for_each(|p| *p |= 0xFF00_0000); }
        Some(Cell { w, h, px })
    }
}

fn is_picture(p: &Path) -> bool {
    p.extension().and_then(|e| e.to_str()).is_some_and(|e| PICTURES.contains(&e.to_ascii_lowercase().as_str()))
}

/// xorshift64*: enough randomness to vary the pick, and no crate for it.
struct Rng(u64);
impl Rng {
    fn new(seed: u64) -> Rng { Rng(seed | 1) }
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }
    fn below(&mut self, n: usize) -> usize { (self.next() % n.max(1) as u64) as usize }
}

/// Up to `n` pictures straight inside `dir`, picked at random and in random order (a different pick every time). Empty when the
/// folder has no pictures, cannot be read, or is not a plain local folder (a share, a phone, the inside of a .zip).
pub fn pick(dir: &Path, n: usize) -> Vec<PathBuf> {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    dir.hash(&mut h);
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos() as u64);
    pick_with(dir, n, h.finish() ^ nanos)
}

pub fn pick_with(dir: &Path, n: usize, seed: u64) -> Vec<PathBuf> {
    let s = dir.to_string_lossy();
    if n == 0 || !dir.is_absolute() || s.starts_with(r"\\") { return Vec::new(); }
    let Ok(read) = fs::read_dir(dir) else { return Vec::new() };
    let mut rng = Rng::new(seed);
    let (mut kept, mut seen): (Vec<PathBuf>, usize) = (Vec::new(), 0);
    for entry in read.flatten().take(SCAN_LIMIT) {
        if !entry.file_type().is_ok_and(|t| t.is_file()) { continue; }
        let p = entry.path();
        if !is_picture(&p) { continue; }
        // reservoir sampling: every picture of the folder has the same chance to stay
        if kept.len() < n { kept.push(p); } else { let j = rng.below(seen + 1); if j < n { kept[j] = p; } }
        seen += 1;
    }
    for i in (1..kept.len()).rev() { kept.swap(i, rng.below(i + 1)); }
    kept
}

/// (edge of a cell, left / top of the grid, gap between the cells) for a mosaic `edge` px square.
pub fn geometry(edge: i32) -> (i32, i32, i32) {
    let (margin, gap) = ((edge / 16).max(2), (edge / 32).max(2));
    let cell = ((edge - 2 * margin - gap) / 2).max(1);
    (cell, (edge - (2 * cell + gap)) / 2, gap)
}

fn argb(a: u32, r: u32, g: u32, b: u32) -> u32 { a << 24 | r << 16 | g << 8 | b }

/// The picture's colour at (u, v) in its own pixels, between the four pixels around it.
fn sample(c: &Cell, u: f32, v: f32) -> [f32; 4] {
    let (x0, y0) = (u.floor(), v.floor());
    let (fx, fy) = (u - x0, v - y0);
    let at = |x: f32, y: f32| {
        let (x, y) = ((x as i32).clamp(0, c.w - 1), (y as i32).clamp(0, c.h - 1));
        let p = c.px[(y * c.w + x) as usize];
        [(p >> 24) as f32, ((p >> 16) & 255) as f32, ((p >> 8) & 255) as f32, (p & 255) as f32]
    };
    let (a, b, d, e) = (at(x0, y0), at(x0 + 1.0, y0), at(x0, y0 + 1.0), at(x0 + 1.0, y0 + 1.0));
    let mut out = [0.0; 4];
    for k in 0..4 { out[k] = (a[k] * (1.0 - fx) + b[k] * fx) * (1.0 - fy) + (d[k] * (1.0 - fx) + e[k] * fx) * fy; }
    out
}

/// Is (x, y) inside a w x h box whose corners are rounded with radius r?
fn in_round(x: i32, y: i32, w: i32, h: i32, r: i32) -> bool {
    if x < 0 || y < 0 || x >= w || y >= h { return false; }
    let (cx, cy) = (if x < r { r } else if x >= w - r { w - 1 - r } else { x }, if y < r { r } else if y >= h - r { h - 1 - r } else { y });
    let (dx, dy) = (x - cx, y - cy);
    dx * dx + dy * dy <= r * r
}

/// The mosaic: a soft card, and on it the pictures, each cropped square from its middle, in a 2 x 2 grid. A cell that has no
/// picture stays an empty, softer square.
pub fn compose(cells: &[Cell], edge: i32) -> Vec<u32> {
    let e = edge.max(8);
    let mut out = vec![0u32; (e * e) as usize];
    let round = e / 10;
    for y in 0..e { for x in 0..e { if in_round(x, y, e, e, round) { out[(y * e + x) as usize] = PLATE; } } }
    let (cell, x0, gap) = geometry(e);
    for i in 0..4i32 {
        let (cx, cy) = (x0 + (i % 2) * (cell + gap), x0 + (i / 2) * (cell + gap));
        let pic = cells.get(i as usize);
        for dy in 0..cell { for dx in 0..cell {
            let px = match pic {
                None => EMPTY,
                Some(c) => {
                    // "cover": the shorter side of the picture fills the cell, the longer one is cut evenly at both ends
                    let side = c.w.min(c.h) as f32;
                    let (ox, oy) = ((c.w as f32 - side) / 2.0, (c.h as f32 - side) / 2.0);
                    let u = ox + (dx as f32 + 0.5) / cell as f32 * side - 0.5;
                    let v = oy + (dy as f32 + 0.5) / cell as f32 * side - 0.5;
                    let [a, r, g, b] = sample(c, u, v);
                    let under = (255.0 - a) / 255.0 * BACKDROP as f32;
                    argb(255, ((r + under).round() as u32).min(255), ((g + under).round() as u32).min(255), ((b + under).round() as u32).min(255))
                }
            };
            out[((cy + dy) * e + cx + dx) as usize] = px;
        } }
    }
    out
}

/// The pixels of a bitmap the shell gave: (width, height, pixels top row first). The bitmap is not deleted.
pub unsafe fn read_pixels(bmp: *mut c_void) -> Option<(i32, i32, Vec<u32>)> {
    let mut bm: BITMAP = std::mem::zeroed();
    if GetObjectW(bmp as _, size_of::<BITMAP>() as i32, &mut bm as *mut _ as _) == 0 { return None; }
    let (w, h) = (bm.bmWidth, bm.bmHeight);
    if w <= 0 || h <= 0 || w > 4096 || h > 4096 { return None; }
    let mut bi: BITMAPINFO = std::mem::zeroed();
    bi.bmiHeader = BITMAPINFOHEADER { biSize: size_of::<BITMAPINFOHEADER>() as u32, biWidth: w, biHeight: -h, biPlanes: 1, biBitCount: 32, biCompression: BI_RGB, ..std::mem::zeroed() };
    let mut px = vec![0u32; (w * h) as usize];
    let dc = CreateCompatibleDC(std::ptr::null_mut());
    let got = GetDIBits(dc, bmp as _, 0, h as u32, px.as_mut_ptr() as *mut c_void, &mut bi, DIB_RGB_COLORS);
    DeleteDC(dc);
    (got != 0).then_some((w, h, px))
}

/// A 32-bit bitmap holding `px` (`edge` x `edge`); the caller deletes it. Null when Windows has no memory for it.
pub unsafe fn to_bitmap(px: &[u32], edge: i32) -> *mut c_void {
    if px.len() < (edge * edge) as usize { return std::ptr::null_mut(); }
    let mut bi: BITMAPINFO = std::mem::zeroed();
    bi.bmiHeader = BITMAPINFOHEADER { biSize: size_of::<BITMAPINFOHEADER>() as u32, biWidth: edge, biHeight: -edge, biPlanes: 1, biBitCount: 32, biCompression: BI_RGB, ..std::mem::zeroed() };
    let mut bits = std::ptr::null_mut();
    let bmp = CreateDIBSection(std::ptr::null_mut(), &bi, DIB_RGB_COLORS, &mut bits, std::ptr::null_mut(), 0);
    if bmp.is_null() || bits.is_null() { return std::ptr::null_mut(); }
    std::ptr::copy_nonoverlapping(px.as_ptr(), bits as *mut u32, (edge * edge) as usize);
    bmp
}

#[cfg(test)]
mod tests {
    use super::*;

    fn solid(w: i32, h: i32, c: u32) -> Cell { Cell::new(w, h, vec![c; (w * h) as usize]).unwrap() }

    fn scratch(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("rx-folder-thumb-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn the_grid_fits_inside_the_tile_for_every_thumbnail_size() {
        for edge in [48, 64, 96, 128, 192, 256] {
            let (cell, x0, gap) = geometry(edge);
            assert!(cell >= 1 && gap >= 2 && x0 >= 0, "edge {edge}");
            assert!(x0 + 2 * cell + gap <= edge, "edge {edge}: the second column leaves the tile");
        }
    }

    #[test]
    fn four_pictures_fill_four_cells_and_the_corner_stays_see_through() {
        let colours = [0xFFFF_0000, 0xFF00_FF00, 0xFF00_00FF, 0xFFFF_FF00];
        let cells: Vec<Cell> = colours.iter().map(|&c| solid(40, 30, c)).collect();
        let edge = 96;
        let px = compose(&cells, edge);
        let (cell, x0, gap) = geometry(edge);
        for (i, want) in colours.iter().enumerate() {
            let (cx, cy) = (x0 + (i as i32 % 2) * (cell + gap) + cell / 2, x0 + (i as i32 / 2) * (cell + gap) + cell / 2);
            assert_eq!(px[(cy * edge + cx) as usize], *want, "cell {i}");
        }
        assert_eq!(px[0] >> 24, 0, "the rounded corner of the card shows what is behind");
        assert_eq!(px[((x0 + cell / 2) * edge + x0 + cell + gap / 2) as usize], PLATE, "the gap between two cells is the card");
    }

    #[test]
    fn a_missing_picture_leaves_a_soft_empty_cell() {
        let edge = 96;
        let px = compose(&[solid(10, 10, 0xFF11_2233)], edge);
        let (cell, x0, gap) = geometry(edge);
        let last = ((x0 + cell + gap + cell / 2) * edge + x0 + cell + gap + cell / 2) as usize;
        assert_eq!(px[last], EMPTY);
        let first = ((x0 + cell / 2) * edge + x0 + cell / 2) as usize;
        assert_eq!(px[first], 0xFF11_2233);
    }

    #[test]
    fn a_wide_picture_is_cut_from_its_middle() {
        // left third red, middle green, right third blue: the square cut from the middle is green
        let (w, h) = (90, 30);
        let mut px = vec![0u32; (w * h) as usize];
        for y in 0..h { for x in 0..w { px[(y * w + x) as usize] = if x < 30 { 0xFFFF_0000 } else if x < 60 { 0xFF00_FF00 } else { 0xFF00_00FF }; } }
        let cell = Cell::new(w, h, px).unwrap();
        let edge = 96;
        let out = compose(&[cell], edge);
        let (c, x0, _) = geometry(edge);
        for (dx, dy) in [(2, 2), (c / 2, c / 2), (c - 3, c - 3)] {
            assert_eq!(out[((x0 + dy) * edge + x0 + dx) as usize], 0xFF00_FF00);
        }
    }

    #[test]
    fn a_bitmap_without_alpha_is_solid() {
        let c = Cell::new(2, 2, vec![0x0011_2233; 4]).unwrap();
        assert!(c.px.iter().all(|p| p >> 24 == 0xFF));
        assert!(Cell::new(0, 5, vec![]).is_none());
        assert!(Cell::new(3, 3, vec![0; 4]).is_none());
    }

    #[test]
    fn a_see_through_picture_is_laid_on_the_grey_backdrop() {
        let c = Cell::new(4, 4, vec![0x0000_0000 | 1 << 24; 16]).unwrap(); // alpha 1, black
        let px = compose(&[c], 96);
        let (cell, x0, _) = geometry(96);
        let got = px[((x0 + cell / 2) * 96 + x0 + cell / 2) as usize];
        assert_eq!(got >> 24, 0xFF);
        assert!(((got >> 8) & 255) >= BACKDROP - 2, "almost fully see-through: the backdrop shows");
    }

    #[test]
    fn only_pictures_are_picked_at_most_n_and_without_repeats() {
        let d = scratch("pick");
        for i in 0..9 { fs::write(d.join(format!("p{i}.JPG")), b"x").unwrap(); }
        for name in ["notes.txt", "movie.mp4", "noext"] { fs::write(d.join(name), b"x").unwrap(); }
        fs::create_dir_all(d.join("sub.png")).unwrap(); // a folder called like a picture is no picture
        let got = pick_with(&d, 4, 7);
        assert_eq!(got.len(), 4);
        assert!(got.iter().all(|p| is_picture(p) && p.is_file()));
        let mut names: Vec<_> = got.iter().map(|p| p.file_name().unwrap().to_owned()).collect();
        names.sort();
        names.dedup();
        assert_eq!(names.len(), 4, "no picture twice");
        assert_eq!(pick_with(&d, 20, 7).len(), 9, "fewer pictures than asked: all of them");
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn the_pick_changes_with_the_seed_and_empty_or_missing_folders_give_nothing() {
        let d = scratch("seeds");
        for i in 0..30 { fs::write(d.join(format!("{i}.png")), b"x").unwrap(); }
        let picks: Vec<_> = (0..8u64).map(|s| pick_with(&d, 4, s * 7919 + 1)).collect();
        assert!(picks.windows(2).any(|w| w[0] != w[1]), "random: not the same four every time");
        let _ = fs::remove_dir_all(&d);
        assert!(pick_with(&d, 4, 1).is_empty(), "gone");
        let empty = scratch("empty");
        assert!(pick_with(&empty, 4, 1).is_empty());
        assert!(pick_with(Path::new(r"\\server\share\x"), 4, 1).is_empty(), "a share is not read for a thumbnail");
        assert!(pick_with(Path::new("relative"), 4, 1).is_empty());
        let _ = fs::remove_dir_all(&empty);
    }
}
