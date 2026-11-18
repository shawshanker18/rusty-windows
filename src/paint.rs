//! Paint: a canvas with Windows 11 Paint's everyday tools - pencil, brush, eraser, fill, line, rectangle,
//! ellipse, colour picker - a palette, sizes, undo / redo, open and save PNG. `shellbits --paint [file]`.
//! Keys: Ctrl+Z / Ctrl+Y, Ctrl+S, Ctrl+Shift+S, Ctrl+O, Ctrl+N, [ ] size, P pencil, B brush, E eraser,
//! K fill, L line, R rectangle, O ellipse, I picker.
//! ponytail: no text tool, selection, layers or resize/crop yet; a zoomed canvas bigger than the window is cut off (no scrollbars).

use std::cell::RefCell;
use std::ffi::c_void;
use std::sync::atomic::{AtomicIsize, Ordering::Relaxed};

use windows::core::{w, HSTRING};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Direct2D::Common::*;
use windows::Win32::Graphics::Direct2D::*;
use windows::Win32::Graphics::DirectWrite::*;
use windows::Win32::Graphics::Dwm::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::flyout::{rect, utf16};
use crate::quick::rgb;

pub static WIN: AtomicIsize = AtomicIsize::new(0);
const BAR: f32 = 92.0; // the ribbon
const C_BG: u32 = 0x202020;
const C_RIBBON: u32 = 0x2B2B2B;
const ACCENT: u32 = 0x4CC2FF;

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Tool { Pencil, Brush, Eraser, Fill, Line, Rect, Ellipse, Picker, Text, Select }

#[derive(Clone, Copy, PartialEq)]
enum Hit { Tool(Tool), Color(usize), Size(u32), Undo, Redo, Open, Save, New }

/// Windows Paint's palette, first rows.
const PALETTE: [u32; 20] = [
    0x000000, 0x7F7F7F, 0x880015, 0xED1C24, 0xFF7F27, 0xFFF200, 0x22B14C, 0x00A2E8, 0x3F48CC, 0xA349A4,
    0xFFFFFF, 0xC3C3C3, 0xB97A57, 0xFFAEC9, 0xFFC90E, 0xEFE4B0, 0xB5E61D, 0x99D9EA, 0x7092BE, 0xC8BFE7,
];

/// The picture: width, height, pixels as 0x00RRGGBB.
#[derive(Clone)]
pub struct Canvas { pub w: i32, pub h: i32, pub px: Vec<u32> }

impl Canvas {
    pub fn new(w: i32, h: i32) -> Self {
        Canvas { w, h, px: vec![0xFFFFFF; (w * h) as usize] }
    }
    pub fn get(&self, x: i32, y: i32) -> Option<u32> {
        (x >= 0 && y >= 0 && x < self.w && y < self.h).then(|| self.px[(y * self.w + x) as usize])
    }
    pub fn dot(&mut self, x: i32, y: i32, r: i32, c: u32) {
        for dy in -r..=r {
            for dx in -r..=r {
                if dx * dx + dy * dy <= r * r {
                    let (px, py) = (x + dx, y + dy);
                    if px >= 0 && py >= 0 && px < self.w && py < self.h {
                        self.px[(py * self.w + px) as usize] = c;
                    }
                }
            }
        }
    }
    /// A line of round dots from a to b (Bresenham steps).
    pub fn line(&mut self, a: (i32, i32), b: (i32, i32), r: i32, c: u32) {
        let (mut x, mut y) = a;
        let (dx, dy) = ((b.0 - a.0).abs(), -(b.1 - a.1).abs());
        let (sx, sy) = (if a.0 < b.0 { 1 } else { -1 }, if a.1 < b.1 { 1 } else { -1 });
        let mut err = dx + dy;
        loop {
            self.dot(x, y, r, c);
            if (x, y) == b {
                break;
            }
            let e2 = 2 * err;
            if e2 >= dy { err += dy; x += sx; }
            if e2 <= dx { err += dx; y += sy; }
        }
    }
    pub fn rect(&mut self, a: (i32, i32), b: (i32, i32), r: i32, c: u32) {
        self.line(a, (b.0, a.1), r, c);
        self.line((b.0, a.1), b, r, c);
        self.line(b, (a.0, b.1), r, c);
        self.line((a.0, b.1), a, r, c);
    }
    pub fn ellipse(&mut self, a: (i32, i32), b: (i32, i32), r: i32, c: u32) {
        let (cx, cy) = ((a.0 + b.0) as f32 / 2.0, (a.1 + b.1) as f32 / 2.0);
        let (rx, ry) = (((b.0 - a.0) as f32 / 2.0).abs(), ((b.1 - a.1) as f32 / 2.0).abs());
        let n = ((rx + ry) * 2.0).max(16.0) as i32;
        let mut prev = None;
        for k in 0..=n {
            let t = k as f32 / n as f32 * std::f32::consts::TAU;
            let p = ((cx + rx * t.cos()).round() as i32, (cy + ry * t.sin()).round() as i32);
            if let Some(q) = prev {
                self.line(q, p, r, c);
            }
            prev = Some(p);
        }
    }
    /// Flood fill from (x, y) with c (4-way, exact colour match).
    pub fn fill(&mut self, x: i32, y: i32, c: u32) {
        let Some(old) = self.get(x, y) else { return };
        if old == c {
            return;
        }
        let mut stack = vec![(x, y)];
        while let Some((x, y)) = stack.pop() {
            if self.get(x, y) != Some(old) {
                continue;
            }
            // run left and right along the row, then queue the rows above and below
            let (mut l, mut r) = (x, x);
            while self.get(l - 1, y) == Some(old) { l -= 1; }
            while self.get(r + 1, y) == Some(old) { r += 1; }
            for xx in l..=r {
                self.px[(y * self.w + xx) as usize] = c;
                if self.get(xx, y - 1) == Some(old) { stack.push((xx, y - 1)); }
                if self.get(xx, y + 1) == Some(old) { stack.push((xx, y + 1)); }
            }
        }
    }
}

struct State {
    canvas: Canvas,
    undo: Vec<Canvas>,
    redo: Vec<Canvas>,
    lifted: Option<(Vec<u32>, i32, i32, (i32, i32))>, // moving a selection: its pixels, w, h, its corner minus the grab point
    sel: Option<(i32, i32, i32, i32)>, // Select tool: the chosen area, x0 y0 x1 y1 (x1 y1 not included)
    before: Option<Canvas>, // the picture when a shape drag started (shapes are redrawn while dragging)
    tool: Tool,
    color: u32,
    size: u32,
    last: Option<(i32, i32)>,
    start: Option<(i32, i32)>,
    file: Option<String>,
    dirty: bool,
    hits: Vec<(D2D_RECT_F, Hit)>,
    hover: Option<Hit>,
    rt: Option<ID2D1DCRenderTarget>,
    dw: Option<IDWriteFactory>,
}

impl Default for State {
    fn default() -> Self {
        State { canvas: Canvas::new(1152, 648), undo: Vec::new(), redo: Vec::new(), lifted: None, sel: None, before: None, tool: Tool::Brush, color: 0x000000, size: 3, last: None, start: None, file: None, dirty: false, hits: Vec::new(), hover: None, rt: None, dw: None }
    }
}

thread_local! {
    static ST: RefCell<State> = RefCell::new(State::default());
}

fn request_file() -> std::path::PathBuf {
    std::env::temp_dir().join("shellbits-paint-open.txt")
}
pub fn request(path: &str) {
    let _ = std::fs::write(request_file(), path);
}
fn take_request() -> Option<String> {
    let f = request_file();
    let t = std::fs::read_to_string(&f).ok()?;
    let _ = std::fs::remove_file(&f);
    Some(t.trim().to_string()).filter(|t| !t.is_empty())
}

/// The canvas's place in the window (dips): left/top, with a margin like Paint's grey surround.
fn canvas_origin() -> (f32, f32) {
    let (x, y) = (SCROLL_X.load(std::sync::atomic::Ordering::Relaxed), SCROLL_Y.load(std::sync::atomic::Ordering::Relaxed));
    (24.0 - x as f32, BAR + 24.0 - y as f32)
}
// how far the canvas is scrolled (dips): the wheel scrolls, Shift+wheel sideways, when it is bigger than the window
static SCROLL_X: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(0);
static SCROLL_Y: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(0);
/// New scroll after a wheel step `d` (dips): kept between 0 and how far the content sticks out of the view.
pub fn scroll_clamp(at: i32, d: i32, content: i32, view: i32) -> i32 {
    (at + d).clamp(0, (content + 48 - view).max(0))
}

unsafe fn load(path: &str) -> Option<Canvas> {
    let (w, h, _, px) = crate::photos::decode(path, 8192)?;
    let px = px.chunks_exact(4).map(|p| (p[2] as u32) << 16 | (p[1] as u32) << 8 | p[0] as u32).collect();
    Some(Canvas { w: w as i32, h: h as i32, px })
}

unsafe fn save(c: &Canvas, path: &str) -> bool {
    let bmi = BITMAPINFO { bmiHeader: BITMAPINFOHEADER { biSize: size_of::<BITMAPINFOHEADER>() as u32, biWidth: c.w, biHeight: -c.h, biPlanes: 1, biBitCount: 32, ..Default::default() }, ..Default::default() };
    let mut bits: *mut c_void = std::ptr::null_mut();
    let Ok(hb) = CreateDIBSection(None, &bmi, DIB_RGB_COLORS, &mut bits, None, 0) else { return false };
    std::ptr::copy_nonoverlapping(c.px.as_ptr(), bits as *mut u32, c.px.len());
    let ok = crate::snip::save_png_at(hb, std::path::Path::new(path)).is_ok();
    let _ = DeleteObject(hb.into());
    ok
}

unsafe fn file_dialog(hwnd: HWND, save: bool) -> Option<String> {
    use windows::Win32::System::Com::*;
    use windows::Win32::UI::Shell::Common::COMDLG_FILTERSPEC;
    use windows::Win32::UI::Shell::*;
    let d: IFileDialog = if save { CoCreateInstance::<_, IFileSaveDialog>(&FileSaveDialog, None, CLSCTX_ALL).ok()?.into() } else { CoCreateInstance::<_, IFileOpenDialog>(&FileOpenDialog, None, CLSCTX_ALL).ok()?.into() };
    let specs = [COMDLG_FILTERSPEC { pszName: w!("Pictures"), pszSpec: if save { w!("*.png") } else { w!("*.png;*.jpg;*.jpeg;*.bmp;*.gif") } }];
    let _ = d.SetFileTypes(&specs);
    if save {
        let _ = d.SetDefaultExtension(w!("png"));
        let _ = d.SetFileName(w!("Untitled.png"));
    }
    d.Show(Some(hwnd)).ok()?;
    let item = d.GetResult().ok()?;
    let p = item.GetDisplayName(SIGDN_FILESYSPATH).ok()?;
    let s = p.to_string().ok();
    CoTaskMemFree(Some(p.0 as *const c_void));
    s
}

unsafe fn set_title(hwnd: HWND) {
    let (file, dirty) = ST.with(|s| { let s = s.borrow(); (s.file.clone(), s.dirty) });
    let name = file.as_deref().and_then(|f| std::path::Path::new(f).file_name()).map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "Untitled".into());
    let _ = SetWindowTextW(hwnd, &HSTRING::from(format!("{}{name} - Paint", if dirty { "*" } else { "" })));
}

unsafe fn act(hwnd: HWND, h: Hit) {
    let shift = GetKeyState(VK_SHIFT.0 as i32) < 0;
    match h {
        Hit::Tool(t) => ST.with(|s| s.borrow_mut().tool = t),
        Hit::Color(i) => ST.with(|s| s.borrow_mut().color = PALETTE[i]),
        Hit::Size(n) => ST.with(|s| s.borrow_mut().size = n),
        Hit::Undo => ST.with(|s| { let mut s = s.borrow_mut(); if let Some(c) = s.undo.pop() { let cur = std::mem::replace(&mut s.canvas, c); s.redo.push(cur); s.dirty = true; } }),
        Hit::Redo => ST.with(|s| { let mut s = s.borrow_mut(); if let Some(c) = s.redo.pop() { let cur = std::mem::replace(&mut s.canvas, c); s.undo.push(cur); s.dirty = true; } }),
        Hit::New => ST.with(|s| { let mut s = s.borrow_mut(); let cur = std::mem::replace(&mut s.canvas, Canvas::new(1152, 648)); s.undo.push(cur); s.file = None; s.dirty = false; }),
        Hit::Open => {
            if let Some(p) = file_dialog(hwnd, false) {
                open_path(&p);
            }
        }
        Hit::Save => {
            let file = ST.with(|s| s.borrow().file.clone()).filter(|f| f.to_lowercase().ends_with(".png") && !shift);
            let path = match file { Some(f) => Some(f), None => file_dialog(hwnd, true) };
            if let Some(p) = path {
                let c = ST.with(|s| s.borrow().canvas.clone());
                if save(&c, &p) {
                    ST.with(|s| { let mut s = s.borrow_mut(); s.file = Some(p); s.dirty = false; });
                }
            }
        }
    }
    set_title(hwnd);
    let _ = InvalidateRect(Some(hwnd), None, false);
}

unsafe fn open_path(p: &str) {
    if let Some(c) = load(p) {
        ST.with(|s| { let mut s = s.borrow_mut(); let cur = std::mem::replace(&mut s.canvas, c); s.undo.push(cur); s.file = Some(p.to_string()); s.dirty = false; });
    }
}

/// Canvas zoom in percent (Ctrl + / Ctrl - / Ctrl 0, Ctrl+wheel), like Paint's 12.5%..800% steps.
static ZOOM: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(100);
const ZOOMS: [u32; 10] = [12, 25, 50, 100, 200, 300, 400, 500, 600, 800];
fn zoom() -> f32 { ZOOM.load(std::sync::atomic::Ordering::Relaxed) as f32 / 100.0 }
/// The next zoom step up (+1) or down (-1) from `z`.
pub fn zoom_step(z: u32, d: i32) -> u32 {
    let i = ZOOMS.iter().position(|v| *v >= z).unwrap_or(ZOOMS.len() - 1) as i32;
    let i = if d > 0 && ZOOMS[i as usize] == z { i + 1 } else if d > 0 { i } else { i - 1 };
    ZOOMS[i.clamp(0, ZOOMS.len() as i32 - 1) as usize]
}
fn set_zoom(hwnd: HWND, z: u32) {
    ZOOM.store(z, std::sync::atomic::Ordering::Relaxed);
    let _ = unsafe { InvalidateRect(Some(hwnd), None, false) };
}

/// Window point (dips) -> canvas pixel.
fn to_canvas(x: f32, y: f32) -> (i32, i32) {
    let (ox, oy) = canvas_origin();
    let z = zoom();
    (((x - ox) / z).floor() as i32, ((y - oy) / z).floor() as i32)
}

/// Write `words` with GDI (Segoe UI, `px` tall) into the canvas, top-left at `p`, blended in `color` (0xRRGGBB).
unsafe fn put_text(c: &mut Canvas, p: (i32, i32), words: &str, color: u32, px: i32) {
    let dc = CreateCompatibleDC(None);
    let font = CreateFontW(-px, 0, 0, 0, 400, 0, 0, 0, DEFAULT_CHARSET, OUT_DEFAULT_PRECIS, CLIP_DEFAULT_PRECIS, ANTIALIASED_QUALITY, 0, windows::core::w!("Segoe UI"));
    let old_font = SelectObject(dc, font.into());
    let mut wide: Vec<u16> = words.encode_utf16().collect();
    let mut r = RECT::default();
    DrawTextW(dc, &mut wide, &mut r, DT_CALCRECT | DT_NOPREFIX);
    let (w, h) = (r.right.max(1), r.bottom.max(1));
    let bmi = BITMAPINFO { bmiHeader: BITMAPINFOHEADER { biSize: size_of::<BITMAPINFOHEADER>() as u32, biWidth: w, biHeight: -h, biPlanes: 1, biBitCount: 32, ..Default::default() }, ..Default::default() };
    let mut bits = std::ptr::null_mut();
    if let Ok(hb) = CreateDIBSection(Some(dc), &bmi, DIB_RGB_COLORS, &mut bits, None, 0) {
        let old_bmp = SelectObject(dc, hb.into());
        // white text on black: the red channel is then how much each pixel is covered
        SetBkColor(dc, COLORREF(0));
        SetTextColor(dc, COLORREF(0xFFFFFF));
        SetBkMode(dc, OPAQUE);
        DrawTextW(dc, &mut wide, &mut r, DT_NOPREFIX);
        let _ = GdiFlush();
        let mask = std::slice::from_raw_parts(bits as *const u32, (w * h) as usize);
        for y in 0..h {
            for x in 0..w {
                let a = (mask[(y * w + x) as usize] >> 16) & 0xFF;
                let (cx, cy) = (p.0 + x, p.1 + y);
                if a == 0 || cx < 0 || cy < 0 || cx >= c.w || cy >= c.h { continue; }
                let i = (cy * c.w + cx) as usize;
                c.px[i] = blend(c.px[i], color, a);
            }
        }
        SelectObject(dc, old_bmp);
        let _ = DeleteObject(hb.into());
    }
    SelectObject(dc, old_font);
    let _ = DeleteObject(font.into());
    let _ = DeleteDC(dc);
}

/// The area between two dragged corners, inside a w x h canvas (None when empty).
pub fn sel_rect(a: (i32, i32), b: (i32, i32), w: i32, h: i32) -> Option<(i32, i32, i32, i32)> {
    let (x0, x1) = (a.0.min(b.0).clamp(0, w), (a.0.max(b.0) + 1).clamp(0, w));
    let (y0, y1) = (a.1.min(b.1).clamp(0, h), (a.1.max(b.1) + 1).clamp(0, h));
    (x1 - x0 > 1 && y1 - y0 > 1).then_some((x0, y0, x1, y1))
}

/// Ctrl+A / Ctrl+C / Ctrl+X / Ctrl+V / Delete / Esc for the selection.
unsafe fn selection_key(hwnd: HWND, k: u8, ctrl: bool) {
    use windows::Win32::System::DataExchange::*;
    use windows::Win32::System::Memory::*;
    let push_undo = |s: &mut State| { let snap = s.canvas.clone(); s.undo.push(snap); if s.undo.len() > 40 { s.undo.remove(0); } s.redo.clear(); s.dirty = true; };
    match (ctrl, k) {
        (true, b'A') => ST.with(|s| { let mut s = s.borrow_mut(); let (w, h) = (s.canvas.w, s.canvas.h); s.sel = Some((0, 0, w, h)); s.tool = Tool::Select; }),
        (false, 0x1B) => ST.with(|s| s.borrow_mut().sel = None),
        (true, b'C') | (true, b'X') => {
            let Some((x0, y0, x1, y1)) = ST.with(|s| s.borrow().sel) else { return };
            let (w, h) = (x1 - x0, y1 - y0);
            let px: Vec<u32> = ST.with(|s| { let s = s.borrow(); (0..h).rev().flat_map(|y| { let row = ((y0 + y) * s.canvas.w + x0) as usize; s.canvas.px[row..row + w as usize].to_vec() }).collect() });
            if OpenClipboard(Some(hwnd)).is_ok() {
                let _ = EmptyClipboard();
                if let Ok(g) = GlobalAlloc(GMEM_MOVEABLE, 40 + px.len() * 4) {
                    let p = GlobalLock(g) as *mut u8;
                    if !p.is_null() {
                        let hdr = BITMAPINFOHEADER { biSize: 40, biWidth: w, biHeight: h, biPlanes: 1, biBitCount: 32, biSizeImage: (px.len() * 4) as u32, ..Default::default() };
                        std::ptr::copy_nonoverlapping(&hdr as *const _ as *const u8, p, 40);
                        std::ptr::copy_nonoverlapping(px.as_ptr() as *const u8, p.add(40), px.len() * 4);
                        let _ = GlobalUnlock(g);
                        let _ = SetClipboardData(8, Some(HANDLE(g.0))); // CF_DIB
                    }
                }
                let _ = CloseClipboard();
            }
            if k == b'X' { selection_key(hwnd, 0x2E, false); }
        }
        (false, 0x2E) => ST.with(|s| {
            let mut s = s.borrow_mut();
            let Some((x0, y0, x1, y1)) = s.sel else { return };
            push_undo(&mut s);
            let w = s.canvas.w;
            for y in y0..y1 { for x in x0..x1 { s.canvas.px[(y * w + x) as usize] = 0xFFFFFF; } }
        }),
        (true, b'V') => {
            // a 24- or 32-bit picture on the clipboard, pasted at the top left (or the selection's corner), selected
            if OpenClipboard(Some(hwnd)).is_err() { return; }
            if let Ok(hd) = GetClipboardData(8) {
                let g = HGLOBAL(hd.0);
                let p = GlobalLock(g) as *const u8;
                if !p.is_null() {
                    let hdr = &*(p as *const BITMAPINFOHEADER);
                    let (w, h, bpp) = (hdr.biWidth, hdr.biHeight, hdr.biBitCount);
                    let data = p.add(hdr.biSize as usize + if hdr.biCompression == 3 { 12 } else { 0 });
                    if (bpp == 24 || bpp == 32) && w > 0 && h != 0 {
                        let (ah, stride) = (h.abs(), ((w * bpp as i32 / 8 + 3) & !3) as usize);
                        ST.with(|s| {
                            let mut s = s.borrow_mut();
                            push_undo(&mut s);
                            let (ox, oy) = s.sel.map(|r| (r.0, r.1)).unwrap_or((0, 0));
                            let (cw, ch) = (s.canvas.w, s.canvas.h);
                            for y in 0..ah {
                                let src_row = if h > 0 { ah - 1 - y } else { y } as usize;
                                for x in 0..w {
                                    let (cx, cy) = (ox + x, oy + y);
                                    if cx >= cw || cy >= ch { continue; }
                                    let q = data.add(src_row * stride + (x * bpp as i32 / 8) as usize);
                                    s.canvas.px[(cy * cw + cx) as usize] = (*q.add(2) as u32) << 16 | (*q.add(1) as u32) << 8 | *q as u32;
                                }
                            }
                            s.sel = Some((ox, oy, (ox + w).min(cw), (oy + ah).min(ch)));
                            s.tool = Tool::Select;
                        });
                    }
                    let _ = GlobalUnlock(g);
                }
            }
            let _ = CloseClipboard();
        }
        _ => {}
    }
    set_title(hwnd);
    let _ = InvalidateRect(Some(hwnd), None, false);
}

/// Mix 0xRRGGBB `top` over `under` by `a`/255.
pub fn blend(under: u32, top: u32, a: u32) -> u32 {
    let ch = |s: u32| { let (u, t) = ((under >> s) & 0xFF, (top >> s) & 0xFF); ((u * (255 - a) + t * a) / 255) << s };
    ch(16) | ch(8) | ch(0)
}

/// Apply the tool at canvas point p (pressing, or dragging from the last point).
fn stroke(s: &mut State, p: (i32, i32), first: bool) {
    let r = (s.size as i32 / 2).max(0);
    if s.tool == Tool::Select {
        if let (Some((px, w, h, off)), Some(b)) = (s.lifted.clone(), s.before.clone()) {
            s.canvas = b;
            let (ox, oy) = (p.0 + off.0, p.1 + off.1);
            let (cw, ch) = (s.canvas.w, s.canvas.h);
            for y in 0..h { for x in 0..w {
                let (cx, cy) = (ox + x, oy + y);
                if cx >= 0 && cy >= 0 && cx < cw && cy < ch { s.canvas.px[(cy * cw + cx) as usize] = px[(y * w + x) as usize]; }
            } }
            s.sel = Some((ox.max(0), oy.max(0), (ox + w).min(cw), (oy + h).min(ch)));
        } else if let Some(a) = s.start {
            s.sel = sel_rect(a, p, s.canvas.w, s.canvas.h);
        }
        return;
    }
    match s.tool {
        Tool::Pencil | Tool::Brush | Tool::Eraser => {
            let c = if s.tool == Tool::Eraser { 0xFFFFFF } else { s.color };
            let r = match s.tool { Tool::Pencil => 0, Tool::Eraser => r.max(3), _ => r };
            let from = if first { p } else { s.last.unwrap_or(p) };
            s.canvas.line(from, p, r, c);
        }
        Tool::Fill if first => s.canvas.fill(p.0, p.1, s.color),
        Tool::Picker if first => {
            if let Some(c) = s.canvas.get(p.0, p.1) {
                s.color = c;
            }
        }
        Tool::Line | Tool::Rect | Tool::Ellipse => {
            // shapes: start from the picture as it was, and draw to the pointer
            if let (Some(b), Some(a)) = (s.before.clone(), s.start) {
                s.canvas = b;
                let c = s.color;
                match s.tool {
                    Tool::Line => s.canvas.line(a, p, r, c),
                    Tool::Rect => s.canvas.rect(a, p, r, c),
                    _ => s.canvas.ellipse(a, p, r, c),
                }
            }
        }
        _ => {}
    }
    s.last = Some(p);
}

unsafe fn draw(st: &mut State, w: f32) -> windows::core::Result<()> {
    let rt = st.rt.clone().unwrap();
    let dw = st.dw.clone().unwrap();
    let b = |c: u32| rt.CreateSolidColorBrush(&rgb(c), None);
    let small = dw.CreateTextFormat(w!("Segoe UI Variable Text"), None, DWRITE_FONT_WEIGHT_NORMAL, DWRITE_FONT_STYLE_NORMAL, DWRITE_FONT_STRETCH_NORMAL, 11.0, w!("en-us"))?;
    let _ = small.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_CENTER);
    let icons = dw.CreateTextFormat(w!("Segoe Fluent Icons"), None, DWRITE_FONT_WEIGHT_NORMAL, DWRITE_FONT_STYLE_NORMAL, DWRITE_FONT_STRETCH_NORMAL, 18.0, w!("en-us"))?;
    let _ = icons.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_CENTER);
    let _ = icons.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER);
    let text = |s: &str, f: &IDWriteTextFormat, r: D2D_RECT_F, c: u32| -> windows::core::Result<()> {
        rt.DrawText(&utf16(s), f, &r, &b(c)?, D2D1_DRAW_TEXT_OPTIONS_CLIP, DWRITE_MEASURING_MODE_NATURAL);
        Ok(())
    };
    let rr = |r: D2D_RECT_F, k: f32| D2D1_ROUNDED_RECT { rect: r, radiusX: k, radiusY: k };
    rt.Clear(Some(&rgb(C_RIBBON)));
    rt.FillRectangle(&rect(0.0, BAR - 1.0, w, BAR), &b(0x3A3A3A)?);
    let mut hits = Vec::new();
    let mut x = 12.0;
    // file / undo group
    for (h, g, label) in [(Hit::New, "\u{E8A5}", "New"), (Hit::Open, "\u{E8E5}", "Open"), (Hit::Save, "\u{E74E}", "Save"), (Hit::Undo, "\u{E7A7}", "Undo"), (Hit::Redo, "\u{E7A6}", "Redo")] {
        let r = rect(x, 10.0, x + 44.0, 78.0);
        if st.hover == Some(h) {
            rt.FillRoundedRectangle(&rr(r, 6.0), &b(0x3A3A3A)?);
        }
        text(g, &icons, rect(r.left, r.top + 4.0, r.right, r.top + 36.0), 0xFFFFFF)?;
        text(label, &small, rect(r.left - 4.0, r.top + 42.0, r.right + 4.0, r.bottom), 0xC8C8C8)?;
        hits.push((r, h));
        x += 48.0;
    }
    rt.FillRectangle(&rect(x + 4.0, 16.0, x + 5.0, 72.0), &b(0x454545)?);
    x += 16.0;
    // tools
    for (t, g, label) in [(Tool::Pencil, "\u{ED63}", "Pencil"), (Tool::Brush, "\u{E790}", "Brush"), (Tool::Eraser, "\u{E75C}", "Eraser"), (Tool::Fill, "\u{E771}", "Fill"), (Tool::Picker, "\u{EF3C}", "Picker"), (Tool::Line, "\u{E738}", "Line"), (Tool::Rect, "\u{E003}", "Rectangle"), (Tool::Ellipse, "\u{EA3A}", "Ellipse"), (Tool::Text, "\u{E8D2}", "Text"), (Tool::Select, "\u{EF20}", "Select")] {
        let r = rect(x, 10.0, x + 48.0, 78.0);
        if st.tool == t {
            rt.FillRoundedRectangle(&rr(r, 6.0), &b(0x45474A)?);
            rt.FillRoundedRectangle(&rr(rect(r.left + 18.0, r.bottom - 3.0, r.right - 18.0, r.bottom), 1.5), &b(ACCENT)?);
        } else if st.hover == Some(Hit::Tool(t)) {
            rt.FillRoundedRectangle(&rr(r, 6.0), &b(0x3A3A3A)?);
        }
        text(g, &icons, rect(r.left, r.top + 4.0, r.right, r.top + 36.0), 0xFFFFFF)?;
        text(label, &small, rect(r.left - 4.0, r.top + 42.0, r.right + 4.0, r.bottom), 0xC8C8C8)?;
        hits.push((r, Hit::Tool(t)));
        x += 50.0;
    }
    rt.FillRectangle(&rect(x + 4.0, 16.0, x + 5.0, 72.0), &b(0x454545)?);
    x += 16.0;
    // sizes: four dots
    for (k, n) in [1u32, 3, 7, 13].into_iter().enumerate() {
        let r = rect(x + k as f32 * 30.0, 30.0, x + k as f32 * 30.0 + 26.0, 56.0);
        if st.size == n {
            rt.FillRoundedRectangle(&rr(r, 6.0), &b(0x45474A)?);
        }
        let rad = (n as f32 / 2.0 + 1.0).min(9.0);
        rt.FillEllipse(&D2D1_ELLIPSE { point: windows_numerics::Vector2 { X: (r.left + r.right) / 2.0, Y: 43.0 }, radiusX: rad, radiusY: rad }, &b(0xFFFFFF)?);
        hits.push((r, Hit::Size(n)));
    }
    x += 130.0;
    // current colour, then the palette in two rows
    rt.FillEllipse(&D2D1_ELLIPSE { point: windows_numerics::Vector2 { X: x + 18.0, Y: 44.0 }, radiusX: 16.0, radiusY: 16.0 }, &b(st.color)?);
    rt.DrawEllipse(&D2D1_ELLIPSE { point: windows_numerics::Vector2 { X: x + 18.0, Y: 44.0 }, radiusX: 17.0, radiusY: 17.0 }, &b(ACCENT)?, 2.0, None);
    x += 46.0;
    for (i, c) in PALETTE.iter().enumerate() {
        let (cx, cy) = (x + (i % 10) as f32 * 26.0 + 11.0, if i < 10 { 30.0 } else { 58.0 });
        rt.FillEllipse(&D2D1_ELLIPSE { point: windows_numerics::Vector2 { X: cx, Y: cy }, radiusX: 10.0, radiusY: 10.0 }, &b(*c)?);
        rt.DrawEllipse(&D2D1_ELLIPSE { point: windows_numerics::Vector2 { X: cx, Y: cy }, radiusX: 10.0, radiusY: 10.0 }, &b(0x555555)?, 1.0, None);
        hits.push((rect(cx - 11.0, cy - 11.0, cx + 11.0, cy + 11.0), Hit::Color(i)));
    }
    st.hits = hits;
    Ok(())
}

/// Paint the canvas (1 px = 1 dip) and the grey surround with GDI.
unsafe fn paint_canvas(st: &State, dc: HDC, s: f32, rc: RECT) {
    let (ox, oy) = canvas_origin();
    let top = (BAR * s) as i32;
    let br = CreateSolidBrush(COLORREF(0x202020));
    FillRect(dc, &RECT { left: 0, top, right: rc.right, bottom: rc.bottom }, br);
    let _ = DeleteObject(br.into());
    let c = &st.canvas;
    let bmi = BITMAPINFO { bmiHeader: BITMAPINFOHEADER { biSize: size_of::<BITMAPINFOHEADER>() as u32, biWidth: c.w, biHeight: -c.h, biPlanes: 1, biBitCount: 32, ..Default::default() }, ..Default::default() };
    let z = zoom();
    let _ = IntersectClipRect(dc, 0, top, rc.right, rc.bottom); // scrolled up, the canvas stays under the toolbar
    StretchDIBits(dc, (ox * s) as i32, (oy * s) as i32, (c.w as f32 * s * z) as i32, (c.h as f32 * s * z) as i32, 0, 0, c.w, c.h, Some(c.px.as_ptr() as *const c_void), &bmi, DIB_RGB_COLORS, SRCCOPY);
    if let Some((x0, y0, x1, y1)) = st.sel {
        let k = s * z;
        let r = RECT { left: (ox * s + x0 as f32 * k) as i32, top: (oy * s + y0 as f32 * k) as i32, right: (ox * s + x1 as f32 * k) as i32, bottom: (oy * s + y1 as f32 * k) as i32 };
        let _ = DrawFocusRect(dc, &r); // the dotted marquee
    }
}

unsafe extern "system" fn proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if ST.with(|s| s.try_borrow_mut().is_err()) {
        return DefWindowProcW(hwnd, msg, wp, lp);
    }
    let s = GetDpiForWindow(hwnd) as f32 / 96.0;
    let mut rc = RECT::default();
    let _ = GetClientRect(hwnd, &mut rc);
    let w = rc.right as f32 / s;
    let at = |lp: LPARAM| ((lp.0 & 0xFFFF) as i16 as f32 / s, ((lp.0 >> 16) & 0xFFFF) as i16 as f32 / s);
    let hit_at = |x: f32, y: f32| ST.with(|st| st.borrow().hits.iter().find(|(r, _)| x >= r.left && x < r.right && y >= r.top && y < r.bottom).map(|(_, h)| *h));
    match msg {
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let dc = BeginPaint(hwnd, &mut ps);
            ST.with(|st| {
                let mut st = st.borrow_mut();
                if st.rt.is_none() {
                    if let Ok(f) = D2D1CreateFactory::<ID2D1Factory>(D2D1_FACTORY_TYPE_SINGLE_THREADED, None) {
                        let props = D2D1_RENDER_TARGET_PROPERTIES { pixelFormat: D2D1_PIXEL_FORMAT { format: DXGI_FORMAT_B8G8R8A8_UNORM, alphaMode: D2D1_ALPHA_MODE_IGNORE }, r#type: crate::flyout::rt_type(), ..Default::default() };
                        st.rt = f.CreateDCRenderTarget(&props).ok();
                        if let Some(rt) = &st.rt { crate::flyout::crisp_text(rt); }
                        st.dw = DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED).ok();
                    }
                }
                if let Some(rt) = st.rt.clone() {
                    let bar = RECT { left: 0, top: 0, right: rc.right, bottom: (BAR * s) as i32 };
                    if rt.BindDC(dc, &bar).is_ok() {
                        rt.SetDpi(96.0 * s, 96.0 * s);
                        rt.BeginDraw();
                        let _ = draw(&mut st, w);
                        if rt.EndDraw(None, None).is_err() { st.rt = None; }
                    }
                }
                paint_canvas(&st, dc, s, rc);
            });
            let _ = EndPaint(hwnd, &ps);
            LRESULT(0)
        }
        WM_ERASEBKGND => LRESULT(1),
        WM_SIZE => { let _ = InvalidateRect(Some(hwnd), None, false); LRESULT(0) }
        WM_LBUTTONDOWN => {
            let (x, y) = at(lp);
            if y < BAR {
                if let Some(h) = hit_at(x, y) {
                    act(hwnd, h);
                }
                return LRESULT(0);
            }
            let p = to_canvas(x, y);
            if ST.with(|s| s.borrow().tool == Tool::Select) {
                ST.with(|s| {
                    let mut s = s.borrow_mut();
                    match s.sel.filter(|r| p.0 >= r.0 && p.0 < r.2 && p.1 >= r.1 && p.1 < r.3) {
                        // pressed inside the selection: lift it (white left behind), it follows the pointer
                        Some((x0, y0, x1, y1)) => {
                            let snap = s.canvas.clone();
                            s.undo.push(snap);
                            if s.undo.len() > 40 { s.undo.remove(0); }
                            s.redo.clear();
                            let cw = s.canvas.w;
                            let mut px = Vec::with_capacity(((x1 - x0) * (y1 - y0)) as usize);
                            for y in y0..y1 { for x in x0..x1 { let i = (y * cw + x) as usize; px.push(s.canvas.px[i]); s.canvas.px[i] = 0xFFFFFF; } }
                            s.lifted = Some((px, x1 - x0, y1 - y0, (x0 - p.0, y0 - p.1)));
                            s.before = Some(s.canvas.clone());
                            s.start = Some(p);
                            s.dirty = true;
                        }
                        None => { s.start = Some(p); s.sel = None; }
                    }
                });
                SetCapture(hwnd);
                let _ = InvalidateRect(Some(hwnd), None, false);
                return LRESULT(0);
            }
            if ST.with(|s| s.borrow().tool == Tool::Text) {
                // Text: ask for the words, then write them at the click in the current colour and size
                if let Some(words) = crate::dialog::ask_text(Some(hwnd), "Text", "Type the text to put on the picture.", "", "Add").filter(|w| !w.is_empty()) {
                    ST.with(|st| {
                        let mut st = st.borrow_mut();
                        let snap = st.canvas.clone();
                        st.undo.push(snap);
                        if st.undo.len() > 40 { st.undo.remove(0); }
                        st.redo.clear();
                        let (c, px) = (st.color, 12 + st.size as i32 * 4);
                        put_text(&mut st.canvas, p, &words, c, px);
                        st.dirty = true;
                    });
                    set_title(hwnd);
                    let _ = InvalidateRect(Some(hwnd), None, false);
                }
                return LRESULT(0);
            }
            ST.with(|st| {
                let mut st = st.borrow_mut();
                let snap = st.canvas.clone();
                st.undo.push(snap.clone());
                if st.undo.len() > 40 { st.undo.remove(0); }
                st.redo.clear();
                st.before = Some(snap);
                st.start = Some(p);
                stroke(&mut st, p, true);
                if st.tool != Tool::Picker { st.dirty = true; }
            });
            SetCapture(hwnd);
            set_title(hwnd);
            let _ = InvalidateRect(Some(hwnd), None, false);
            LRESULT(0)
        }
        WM_MOUSEMOVE => {
            let (x, y) = at(lp);
            if wp.0 & 1 != 0 && ST.with(|st| st.borrow().start.is_some()) {
                let p = to_canvas(x, y);
                ST.with(|st| stroke(&mut st.borrow_mut(), p, false));
                let _ = InvalidateRect(Some(hwnd), None, false);
            } else {
                let hv = if y < BAR { hit_at(x, y) } else { None };
                if ST.with(|st| std::mem::replace(&mut st.borrow_mut().hover, hv) != hv) {
                    let _ = InvalidateRect(Some(hwnd), Some(&RECT { left: 0, top: 0, right: rc.right, bottom: (BAR * s) as i32 }), false);
                }
                let cross = y >= BAR;
                let _ = SetCursor(LoadCursorW(None, if cross { IDC_CROSS } else { IDC_ARROW }).ok());
            }
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            ST.with(|st| { let mut st = st.borrow_mut(); st.start = None; st.before = None; st.last = None; st.lifted = None; });
            let _ = ReleaseCapture();
            LRESULT(0)
        }
        WM_SETCURSOR if (lp.0 & 0xFFFF) as u32 == HTCLIENT => LRESULT(1),
        WM_MOUSEWHEEL if GetKeyState(VK_CONTROL.0 as i32) >= 0 => {
            let d = -(((wp.0 >> 16) & 0xFFFF) as i16 as i32) * 80 / 120;
            let (w, h, z) = ST.with(|s| { let s = s.borrow(); (s.canvas.w, s.canvas.h, zoom()) });
            let mut rc = RECT::default();
            let _ = GetClientRect(hwnd, &mut rc);
            let sc = windows::Win32::UI::HiDpi::GetDpiForWindow(hwnd) as f32 / 96.0;
            let (vw, vh) = ((rc.right as f32 / sc) as i32, (rc.bottom as f32 / sc - BAR) as i32);
            if GetKeyState(VK_SHIFT.0 as i32) < 0 {
                SCROLL_X.store(scroll_clamp(SCROLL_X.load(std::sync::atomic::Ordering::Relaxed), d, (w as f32 * z) as i32, vw), std::sync::atomic::Ordering::Relaxed);
            } else {
                SCROLL_Y.store(scroll_clamp(SCROLL_Y.load(std::sync::atomic::Ordering::Relaxed), d, (h as f32 * z) as i32, vh), std::sync::atomic::Ordering::Relaxed);
            }
            let _ = InvalidateRect(Some(hwnd), None, false);
            LRESULT(0)
        }
        WM_MOUSEWHEEL if GetKeyState(VK_CONTROL.0 as i32) < 0 => {
            let d = ((wp.0 >> 16) & 0xFFFF) as i16;
            set_zoom(hwnd, zoom_step(ZOOM.load(std::sync::atomic::Ordering::Relaxed), if d > 0 { 1 } else { -1 }));
            LRESULT(0)
        }
        WM_KEYDOWN => {
            let ctrl = GetKeyState(VK_CONTROL.0 as i32) < 0;
            let shift = GetKeyState(VK_SHIFT.0 as i32) < 0;
            let h = match (ctrl, wp.0 as u8) {
                (true, b'Z') => Some(Hit::Undo),
                (true, b'Y') => Some(Hit::Redo),
                (true, b'S') => Some(Hit::Save),
                (true, b'O') => Some(Hit::Open),
                (true, b'N') => Some(Hit::New),
                (true, 0xBB | 0x6B) | (true, 0xBD | 0x6D) | (true, b'0') => {
                    let z = ZOOM.load(std::sync::atomic::Ordering::Relaxed);
                    set_zoom(hwnd, match wp.0 as u8 { b'0' => 100, 0xBB | 0x6B => zoom_step(z, 1), _ => zoom_step(z, -1) });
                    return LRESULT(0);
                }
                (false, b'P') => Some(Hit::Tool(Tool::Pencil)),
                (false, b'B') => Some(Hit::Tool(Tool::Brush)),
                (false, b'E') => Some(Hit::Tool(Tool::Eraser)),
                (false, b'K') => Some(Hit::Tool(Tool::Fill)),
                (false, b'L') => Some(Hit::Tool(Tool::Line)),
                (false, b'R') => Some(Hit::Tool(Tool::Rect)),
                (false, b'O') => Some(Hit::Tool(Tool::Ellipse)),
                (false, b'I') => Some(Hit::Tool(Tool::Picker)),
                (false, b'T') => Some(Hit::Tool(Tool::Text)),
                (false, b'S') => Some(Hit::Tool(Tool::Select)),
                (true, b'A') | (true, b'C') | (true, b'X') | (true, b'V') | (false, 0x2E) | (false, 0x1B) => {
                    selection_key(hwnd, wp.0 as u8, ctrl);
                    return LRESULT(0);
                }
                (false, 0xDB) => Some(Hit::Size(ST.with(|st| st.borrow().size).saturating_sub(2).max(1))),
                (false, 0xDD) => Some(Hit::Size((ST.with(|st| st.borrow().size) + 2).min(40))),
                _ => None,
            };
            let _ = shift;
            if let Some(h) = h {
                act(hwnd, h);
            }
            LRESULT(0)
        }
        WM_CLOSE => {
            let dirty = ST.with(|st| st.borrow().dirty);
            if dirty {
                match crate::dialog::ask(Some(hwnd), "Paint", "Do you want to save your work?", &["Save", "Don't save", "Cancel"], 0) {
                    Some(0) => { act(hwnd, Hit::Save); if ST.with(|st| st.borrow().dirty) { return LRESULT(0); } }
                    Some(1) => {}
                    _ => return LRESULT(0),
                }
            }
            let _ = DestroyWindow(hwnd);
            LRESULT(0)
        }
        WM_DESTROY => {
            ST.with(|st| *st.borrow_mut() = State::default());
            WIN.store(0, Relaxed);
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wp, lp),
    }
}

/// Open Paint (or bring it forward), with the picture asked for.
pub unsafe fn show(inst: HINSTANCE) {
    let mut h = HWND(WIN.load(Relaxed) as *mut c_void);
    if h.is_invalid() {
        let wc = WNDCLASSW { lpfnWndProc: Some(proc), hInstance: inst, lpszClassName: w!("shellbits_paint"), hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(), ..Default::default() };
        RegisterClassW(&wc);
        let Ok(w_) = CreateWindowExW(WINDOW_EX_STYLE(0), w!("shellbits_paint"), w!("Untitled - Paint"), WS_OVERLAPPEDWINDOW, CW_USEDEFAULT, CW_USEDEFAULT, 1240, 820, None, None, Some(inst), None) else { return };
        h = w_;
        WIN.store(h.0 as isize, Relaxed);
        let dark = 1u32;
        let _ = DwmSetWindowAttribute(h, DWMWA_USE_IMMERSIVE_DARK_MODE, &dark as *const _ as *const c_void, 4);
    }
    if let Some(f) = take_request() {
        open_path(&f);
        set_title(h);
    }
    crate::flyout::show_painted(h, if IsIconic(h).as_bool() { SW_RESTORE } else { SW_SHOW });
    crate::flyout::force_foreground(h);
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn canvas_tools() {
        let mut c = Canvas::new(20, 10);
        c.line((0, 0), (19, 0), 0, 0x000000);
        assert!((0..20).all(|x| c.get(x, 0) == Some(0)));
        // a closed box, filled inside only
        c.rect((2, 2), (8, 8), 0, 0x111111);
        c.fill(5, 5, 0xFF0000);
        assert_eq!(c.get(5, 5), Some(0xFF0000));
        assert_eq!(c.get(1, 5), Some(0xFFFFFF));
        assert_eq!(c.get(2, 5), Some(0x111111));
        assert_eq!(c.get(25, 5), None);
    }
}

#[cfg(test)]
mod zoom_tests {
    #[test]
    fn steps() {
        assert_eq!(super::zoom_step(100, 1), 200);
        assert_eq!(super::zoom_step(100, -1), 50);
        assert_eq!(super::zoom_step(800, 1), 800);
        assert_eq!(super::zoom_step(12, -1), 12);
    }
}

#[cfg(test)]
mod text_tests {
    #[test]
    fn blending() {
        assert_eq!(super::blend(0xFFFFFF, 0x000000, 255), 0);
        assert_eq!(super::blend(0xFFFFFF, 0xFF0000, 0), 0xFFFFFF);
        assert_eq!(super::blend(0x000000, 0xFFFFFF, 51), 0x333333);
    }
}

#[cfg(test)]
mod sel_tests {
    #[test]
    fn areas() {
        assert_eq!(super::sel_rect((10, 20), (5, 2), 100, 100), Some((5, 2, 11, 21)));
        assert_eq!(super::sel_rect((-5, -5), (200, 50), 100, 100), Some((0, 0, 100, 51)));
        assert_eq!(super::sel_rect((3, 3), (3, 3), 100, 100), None);
    }
}

#[cfg(test)]
mod scroll_tests {
    #[test]
    fn clamps() {
        assert_eq!(super::scroll_clamp(0, -80, 2000, 800), 0);
        assert_eq!(super::scroll_clamp(0, 80, 2000, 800), 80);
        assert_eq!(super::scroll_clamp(1200, 80, 2000, 800), 1248);
        assert_eq!(super::scroll_clamp(0, 80, 500, 800), 0);
    }
}
