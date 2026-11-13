//! Photos: a picture viewer in place of Windows' Photos app (which takes ~150-250 MB to show one
//! picture). Opens a file, steps through the other pictures of its folder, zooms around the pointer,
//! pans by dragging, rotates the view, honours the camera's orientation tag. One picture is decoded
//! at a time, at most twice the screen's size.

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
use windows::Win32::Graphics::Imaging::*;
use windows::Win32::System::Com::*;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::flyout::{rect, rrect};
use crate::quick::rgb;

pub static WIN: AtomicIsize = AtomicIsize::new(0);
const BAR: f32 = 52.0; // the bottom toolbar
const EXTS: [&str; 12] = ["jpg", "jpeg", "jfif", "png", "gif", "bmp", "webp", "tif", "tiff", "ico", "heic", "avif"];

// ======================= pure parts =======================

/// Is this file name a picture the viewer opens?
pub fn is_picture(name: &str) -> bool {
    name.rsplit_once('.').is_some_and(|(_, e)| EXTS.contains(&e.to_ascii_lowercase().as_str()))
}

/// The pictures of a folder in name order, and where `current` sits among them.
pub fn siblings(names: &[String], current: &str) -> (Vec<String>, usize) {
    let mut list: Vec<String> = names.iter().filter(|n| is_picture(n)).cloned().collect();
    list.sort_by_key(|n| n.to_lowercase());
    let i = list.iter().position(|n| n.eq_ignore_ascii_case(current)).unwrap_or(0);
    (list, i)
}

/// Scale that fits a w x h picture (as turned by `rot` quarter turns) in the view, never above 100%.
pub fn fit_scale(w: f32, h: f32, rot: u8, vw: f32, vh: f32) -> f32 {
    let (w, h) = if rot % 2 == 1 { (h, w) } else { (w, h) };
    (vw / w).min(vh / h).min(1.0)
}

/// New pan after zooming from `old` to `new` scale around point `at` (relative to the view centre).
pub fn zoom_about(pan: (f32, f32), at: (f32, f32), old: f32, new: f32) -> (f32, f32) {
    let f = new / old;
    (at.0 - (at.0 - pan.0) * f, at.1 - (at.1 - pan.1) * f)
}

/// Quarter turns clockwise for a camera orientation tag (1, 3, 6, 8; mirrored ones are shown unmirrored).
pub fn exif_turns(tag: u16) -> u8 {
    match tag { 3 | 4 => 2, 5 | 6 => 1, 7 | 8 => 3, _ => 0 }
}

/// "12.4 MB" style size.
pub fn size_text(bytes: u64) -> String {
    match bytes {
        b if b >= 1 << 20 => format!("{:.1} MB", b as f64 / (1 << 20) as f64),
        b if b >= 1 << 10 => format!("{} KB", b >> 10),
        b => format!("{b} bytes"),
    }
}

// ======================= state =======================

#[derive(Clone, Copy, PartialEq)]
enum Act { Prev, Next, ZoomIn, ZoomOut, Fit, Rotate, Folder }

struct Pic {
    bmp: ID2D1Bitmap,
    w: f32,         // decoded size
    h: f32,
    full: (u32, u32), // size in the file
    bytes: u64,
}

#[derive(Default)]
struct State {
    folder: String,
    list: Vec<String>,
    i: usize,
    pic: Option<Pic>,
    error: bool,
    zoom: Option<f32>, // None = fit
    pan: (f32, f32),
    rot: u8,
    drag: Option<(i32, i32, (f32, f32))>,
    hover: Option<Act>,
    hits: Vec<(D2D_RECT_F, Act)>,
    full_screen: Option<WINDOWPLACEMENT>,
    rt: Option<ID2D1DCRenderTarget>,
    dw: Option<IDWriteFactory>,
}

thread_local! {
    static ST: RefCell<State> = RefCell::new(State::default());
}

// ======================= loading =======================

/// Decode a picture, turned upright, no bigger than `max` on either side, as premultiplied BGRA.
unsafe fn decode(path: &str, max: u32) -> Option<(u32, u32, (u32, u32), Vec<u8>)> {
    let wic: IWICImagingFactory = CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER).ok()?;
    let dec = wic.CreateDecoderFromFilename(&HSTRING::from(path), None, GENERIC_READ, WICDecodeMetadataCacheOnDemand).ok()?;
    let frame = dec.GetFrame(0).ok()?;
    let (mut w, mut h) = (0u32, 0u32);
    frame.GetSize(&mut w, &mut h).ok()?;
    // the camera's orientation tag (JPEG / TIFF); a missing tag means upright
    let turns = frame.GetMetadataQueryReader().ok()
        .and_then(|q| ["/app1/ifd/{ushort=274}", "/ifd/{ushort=274}"].iter().find_map(|k| {
            use windows::Win32::System::Com::StructuredStorage::{PropVariantClear, PROPVARIANT};
            use windows::Win32::System::Variant::VT_UI2;
            let mut v = PROPVARIANT::default();
            q.GetMetadataByName(&HSTRING::from(*k), &mut v).ok()?;
            let inner = &v.Anonymous.Anonymous;
            let r = (inner.vt == VT_UI2).then(|| inner.Anonymous.uiVal);
            let _ = PropVariantClear(&mut v);
            r
        }))
        .map_or(0, exif_turns);
    let (tw, th) = crate::clip::fit(w, h, max, max);
    let sc = wic.CreateBitmapScaler().ok()?;
    sc.Initialize(&frame, tw.max(1), th.max(1), WICBitmapInterpolationModeFant).ok()?;
    let src: IWICBitmapSource = if turns > 0 {
        let fr = wic.CreateBitmapFlipRotator().ok()?;
        let how = match turns { 1 => WICBitmapTransformRotate90, 2 => WICBitmapTransformRotate180, _ => WICBitmapTransformRotate270 };
        fr.Initialize(&sc, how).ok()?;
        windows::core::Interface::cast(&fr).ok()?
    } else {
        windows::core::Interface::cast(&sc).ok()?
    };
    let (ow, oh) = if turns % 2 == 1 { (th, tw) } else { (tw, th) };
    let conv = wic.CreateFormatConverter().ok()?;
    conv.Initialize(&src, &GUID_WICPixelFormat32bppPBGRA, WICBitmapDitherTypeNone, None, 0.0, WICBitmapPaletteTypeCustom).ok()?;
    let mut px = vec![0u8; (ow * oh * 4) as usize];
    conv.CopyPixels(std::ptr::null(), ow * 4, &mut px).ok()?;
    Some((ow, oh, if turns % 2 == 1 { (h, w) } else { (w, h) }, px))
}

unsafe fn load(st: &mut State) {
    st.pic = None;
    st.error = false;
    st.zoom = None;
    st.pan = (0.0, 0.0);
    st.rot = 0;
    let Some(name) = st.list.get(st.i) else { return };
    let path = std::path::Path::new(&st.folder).join(name);
    let p = path.to_string_lossy().to_string();
    let max = (GetSystemMetrics(SM_CXSCREEN).max(GetSystemMetrics(SM_CYSCREEN)) * 2).clamp(1024, 8192) as u32;
    let Some(rt) = st.rt.clone() else { return };
    match decode(&p, max) {
        Some((w, h, full, px)) => {
            let props = D2D1_BITMAP_PROPERTIES { pixelFormat: D2D1_PIXEL_FORMAT { format: DXGI_FORMAT_B8G8R8A8_UNORM, alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED }, dpiX: 96.0, dpiY: 96.0 };
            match rt.CreateBitmap(D2D_SIZE_U { width: w, height: h }, Some(px.as_ptr() as *const c_void), w * 4, &props) {
                Ok(bmp) => st.pic = Some(Pic { bmp, w: w as f32, h: h as f32, full, bytes: std::fs::metadata(&path).map_or(0, |m| m.len()) }),
                Err(_) => st.error = true,
            }
        }
        None => st.error = true,
    }
}

/// Point the viewer at a file: its folder's pictures, starting at it.
unsafe fn set_file(st: &mut State, path: &str) {
    let p = std::path::Path::new(path);
    st.folder = p.parent().map(|d| d.to_string_lossy().to_string()).unwrap_or_default();
    let cur = p.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
    let names: Vec<String> = std::fs::read_dir(&st.folder).into_iter().flatten().flatten().map(|e| e.file_name().to_string_lossy().to_string()).collect();
    let (list, i) = siblings(&names, &cur);
    // a file without a picture extension still opens on its own
    (st.list, st.i) = if list.is_empty() { (vec![cur], 0) } else { (list, i) };
    load(st);
}

unsafe fn make_rt(st: &mut State) -> windows::core::Result<()> {
    if st.rt.is_none() {
        let f: ID2D1Factory = D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None)?;
        let props = D2D1_RENDER_TARGET_PROPERTIES { pixelFormat: D2D1_PIXEL_FORMAT { format: DXGI_FORMAT_B8G8R8A8_UNORM, alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED }, ..Default::default() };
        st.rt = Some(f.CreateDCRenderTarget(&props)?);
        st.dw = Some(DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED)?);
    }
    Ok(())
}

// ======================= drawing =======================

fn scale(st: &State, vw: f32, vh: f32) -> f32 {
    st.pic.as_ref().map_or(1.0, |p| st.zoom.unwrap_or_else(|| fit_scale(p.w, p.h, st.rot, vw, vh)))
}

unsafe fn draw(st: &mut State, w: f32, h: f32) -> windows::core::Result<()> {
    let rt = st.rt.clone().unwrap();
    let dw = st.dw.clone().unwrap();
    rt.Clear(Some(&rgb(0x1C1C1C)));
    let b = |v: u32| rt.CreateSolidColorBrush(&rgb(v), None);
    let font = |size: f32, align| -> windows::core::Result<IDWriteTextFormat> {
        let t = dw.CreateTextFormat(w!("Segoe UI Variable Text"), None, DWRITE_FONT_WEIGHT_NORMAL, DWRITE_FONT_STYLE_NORMAL, DWRITE_FONT_STRETCH_NORMAL, size, w!("en-us"))?;
        t.SetTextAlignment(align)?;
        t.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER)?;
        t.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP)?;
        Ok(t)
    };
    let glyphs = dw.CreateTextFormat(w!("Segoe Fluent Icons"), None, DWRITE_FONT_WEIGHT_NORMAL, DWRITE_FONT_STYLE_NORMAL, DWRITE_FONT_STRETCH_NORMAL, 16.0, w!("en-us"))?;
    glyphs.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_CENTER)?;
    glyphs.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER)?;
    let txt = |s: &str, f: &IDWriteTextFormat, r: D2D_RECT_F, br: &ID2D1SolidColorBrush| {
        let u: Vec<u16> = s.encode_utf16().collect();
        rt.DrawText(&u, f, &r, br, D2D1_DRAW_TEXT_OPTIONS_CLIP, DWRITE_MEASURING_MODE_NATURAL);
    };
    let (white, soft) = (b(0xFFFFFF)?, b(0xBDBDBD)?);
    let small = font(13.0, DWRITE_TEXT_ALIGNMENT_LEADING)?;
    let mut hits = Vec::new();
    let vh = h - BAR;

    // the picture
    let s = scale(st, w, vh);
    if let Some(p) = &st.pic {
        let (c, sn) = [(1.0, 0.0), (0.0, 1.0), (-1.0, 0.0), (0.0, -1.0)][st.rot as usize % 4];
        let (cx, cy) = (w / 2.0 + st.pan.0, vh / 2.0 + st.pan.1);
        rt.SetTransform(&windows_numerics::Matrix3x2 { M11: s * c, M12: s * sn, M21: -s * sn, M22: s * c, M31: cx, M32: cy });
        let mode = if s < 1.0 { D2D1_BITMAP_INTERPOLATION_MODE_LINEAR } else { D2D1_BITMAP_INTERPOLATION_MODE_NEAREST_NEIGHBOR };
        rt.DrawBitmap(&p.bmp, Some(&rect(-p.w / 2.0, -p.h / 2.0, p.w / 2.0, p.h / 2.0)), 1.0, if s > 2.0 { mode } else { D2D1_BITMAP_INTERPOLATION_MODE_LINEAR }, None);
        rt.SetTransform(&windows_numerics::Matrix3x2::identity());
    } else if st.error {
        let msg = "This file can't be shown. It may be damaged, or in a format Windows has no decoder for.";
        txt(msg, &font(15.0, DWRITE_TEXT_ALIGNMENT_CENTER)?, rect(0.0, 0.0, w, vh), &soft);
    }

    // previous / next: round buttons at the sides, shown when there is somewhere to go
    let mut side = |act: Act, x: f32, g: &str, show: bool| -> windows::core::Result<()> {
        if !show { return Ok(()); }
        let r = rect(x, vh / 2.0 - 20.0, x + 40.0, vh / 2.0 + 20.0);
        rt.FillRoundedRectangle(&rrect(r, 20.0), &b(if st.hover == Some(act) { 0x4A4A4A } else { 0x2E2E2E })?);
        txt(g, &glyphs, r, &white);
        hits.push((r, act));
        Ok(())
    };
    side(Act::Prev, 16.0, "\u{E76B}", st.i > 0)?;
    side(Act::Next, w - 56.0, "\u{E76C}", st.i + 1 < st.list.len())?;

    // bottom toolbar
    rt.FillRectangle(&rect(0.0, vh, w, h), &b(0x202020)?);
    rt.FillRectangle(&rect(0.0, vh, w, vh + 1.0), &b(0x2E2E2E)?);
    let name = st.list.get(st.i).cloned().unwrap_or_default();
    let info = match &st.pic {
        Some(p) => format!("{name}    {} x {}    {}", p.full.0, p.full.1, size_text(p.bytes)),
        None => name,
    };
    txt(&info, &small, rect(16.0, vh, w / 2.0, h), &soft);
    let mut bx = w - 16.0;
    let mut button = |act: Act, g: &str, label: Option<String>| -> windows::core::Result<()> {
        let bw = if label.is_some() { 64.0 } else { 36.0 };
        let r = rect(bx - bw, vh + 8.0, bx, h - 8.0);
        if st.hover == Some(act) {
            rt.FillRoundedRectangle(&rrect(r, 4.0), &b(0x2D2D2D)?);
        }
        match label {
            Some(t) => txt(&t, &font(13.0, DWRITE_TEXT_ALIGNMENT_CENTER)?, r, &white),
            None => txt(g, &glyphs, r, &white),
        }
        hits.push((r, act));
        bx -= bw + 4.0;
        Ok(())
    };
    button(Act::Folder, "\u{E838}", None)?;
    button(Act::Rotate, "\u{E7AD}", None)?;
    button(Act::Fit, "\u{E9A6}", None)?;
    button(Act::ZoomIn, "\u{E8A3}", None)?;
    button(Act::Fit, "", Some(format!("{:.0}%", s * 100.0)))?;
    button(Act::ZoomOut, "\u{E71F}", None)?;
    if st.list.len() > 1 {
        let t = format!("{} of {}", st.i + 1, st.list.len());
        txt(&t, &font(13.0, DWRITE_TEXT_ALIGNMENT_TRAILING)?, rect(bx - 120.0, vh, bx - 8.0, h), &soft);
    }
    st.hits = hits;
    Ok(())
}

// ======================= input =======================

unsafe fn step(hwnd: HWND, st: &mut State, d: isize) {
    let n = st.list.len() as isize;
    let i = (st.i as isize + d).clamp(0, (n - 1).max(0)) as usize;
    if i != st.i {
        st.i = i;
        load(st);
        title(hwnd, st);
    }
}

unsafe fn title(hwnd: HWND, st: &State) {
    let t = format!("{} - Photos", st.list.get(st.i).map_or("", |s| s.as_str()));
    let _ = SetWindowTextW(hwnd, &HSTRING::from(t));
}

unsafe fn zoom_by(st: &mut State, f: f32, at: (f32, f32), vw: f32, vh: f32) {
    let old = scale(st, vw, vh);
    let new = (old * f).clamp(0.02, 32.0);
    st.pan = zoom_about(st.pan, (at.0 - vw / 2.0, at.1 - vh / 2.0), old, new);
    st.zoom = Some(new);
}

unsafe fn act(hwnd: HWND, st: &mut State, a: Act, vw: f32, vh: f32) {
    let mid = (vw / 2.0, vh / 2.0);
    match a {
        Act::Prev => step(hwnd, st, -1),
        Act::Next => step(hwnd, st, 1),
        Act::ZoomIn => zoom_by(st, 1.25, mid, vw, vh),
        Act::ZoomOut => zoom_by(st, 0.8, mid, vw, vh),
        Act::Fit => { st.zoom = None; st.pan = (0.0, 0.0); }
        Act::Rotate => st.rot = (st.rot + 1) % 4,
        Act::Folder => {
            // the folder in our own File Explorer, the picture selected by name is not done
            crate::files::request(&st.folder);
            if let Ok(h) = FindWindowW(w!("shellbits_apps"), None) {
                let _ = PostMessageW(Some(h), WM_HOTKEY, WPARAM(crate::FILES_ID as usize), LPARAM(0));
            }
        }
    }
}

fn client(hwnd: HWND) -> (f32, f32) {
    let mut rc = RECT::default();
    unsafe { let _ = GetClientRect(hwnd, &mut rc); }
    (rc.right as f32, rc.bottom as f32)
}

unsafe fn toggle_full(hwnd: HWND, st: &mut State) {
    let style = GetWindowLongW(hwnd, GWL_STYLE) as u32;
    match st.full_screen.take() {
        Some(wp) => {
            SetWindowLongW(hwnd, GWL_STYLE, (style | WS_OVERLAPPEDWINDOW.0) as i32);
            let _ = SetWindowPlacement(hwnd, &wp);
            let _ = SetWindowPos(hwnd, None, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_FRAMECHANGED);
        }
        None => {
            let mut wp = WINDOWPLACEMENT { length: std::mem::size_of::<WINDOWPLACEMENT>() as u32, ..Default::default() };
            let _ = GetWindowPlacement(hwnd, &mut wp);
            let mut mi = MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..Default::default() };
            let _ = GetMonitorInfoW(MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST), &mut mi);
            SetWindowLongW(hwnd, GWL_STYLE, (style & !WS_OVERLAPPEDWINDOW.0) as i32);
            let m = mi.rcMonitor;
            let _ = SetWindowPos(hwnd, Some(HWND_TOP), m.left, m.top, m.right - m.left, m.bottom - m.top, SWP_FRAMECHANGED);
            st.full_screen = Some(wp);
        }
    }
}

unsafe extern "system" fn proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    // never re-enter while the state is borrowed (a message sent from inside a handler)
    if ST.with(|s| s.try_borrow_mut().is_err()) {
        return DefWindowProcW(hwnd, msg, wp, lp);
    }
    let (vw, h) = client(hwnd);
    let vh = h - BAR;
    let pt = || ((lp.0 & 0xFFFF) as i16 as f32, ((lp.0 >> 16) & 0xFFFF) as i16 as f32);
    let hit = |x: f32, y: f32| ST.with(|s| s.borrow().hits.iter().find(|(r, _)| x >= r.left && x < r.right && y >= r.top && y < r.bottom).map(|h| h.1));
    let repaint = || { let _ = InvalidateRect(Some(hwnd), None, false); };
    match msg {
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let dc = BeginPaint(hwnd, &mut ps);
            let rc = RECT { left: 0, top: 0, right: vw as i32, bottom: h as i32 };
            ST.with(|s| {
                let mut st = s.borrow_mut();
                if make_rt(&mut st).is_ok() {
                    let rt = st.rt.clone().unwrap();
                    if rt.BindDC(dc, &rc).is_ok() {
                        rt.BeginDraw();
                        let _ = draw(&mut st, vw, h);
                        if rt.EndDraw(None, None).is_err() {
                            st.rt = None; // device lost: the next paint makes a new target and reloads
                            st.pic = None;
                        }
                    }
                }
            });
            let _ = EndPaint(hwnd, &ps);
            LRESULT(0)
        }
        WM_ERASEBKGND => LRESULT(1),
        WM_SIZE => { repaint(); LRESULT(0) }
        WM_MOUSEWHEEL => {
            let d = ((wp.0 >> 16) & 0xFFFF) as i16 as f32 / 120.0;
            let mut p = POINT { x: (lp.0 & 0xFFFF) as i16 as i32, y: ((lp.0 >> 16) & 0xFFFF) as i16 as i32 };
            let _ = ScreenToClient(hwnd, &mut p);
            ST.with(|s| zoom_by(&mut s.borrow_mut(), 1.2f32.powf(d), (p.x as f32, p.y as f32), vw, vh));
            repaint();
            LRESULT(0)
        }
        WM_LBUTTONDOWN => {
            let (x, y) = pt();
            if hit(x, y).is_none() && y < vh {
                ST.with(|s| { let mut st = s.borrow_mut(); st.drag = Some((x as i32, y as i32, st.pan)); });
                SetCapture(hwnd);
            }
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            let _ = ReleaseCapture();
            let (x, y) = pt();
            let was = ST.with(|s| s.borrow_mut().drag.take());
            if was.is_none() {
                if let Some(a) = hit(x, y) {
                    ST.with(|s| act(hwnd, &mut s.borrow_mut(), a, vw, vh));
                    repaint();
                }
            }
            LRESULT(0)
        }
        WM_LBUTTONDBLCLK => {
            // double-click: 100% at that point, or back to fit
            let (x, y) = pt();
            if y < vh {
                ST.with(|s| {
                    let mut st = s.borrow_mut();
                    if st.zoom.is_some() { st.zoom = None; st.pan = (0.0, 0.0); } else { let old = scale(&st, vw, vh); zoom_by(&mut st, 1.0 / old, (x, y), vw, vh); }
                });
                repaint();
            }
            LRESULT(0)
        }
        WM_MOUSEMOVE => {
            let (x, y) = pt();
            let changed = ST.with(|s| {
                let mut st = s.borrow_mut();
                if let Some((dx, dy, p)) = st.drag {
                    st.pan = (p.0 + x - dx as f32, p.1 + y - dy as f32);
                    if st.zoom.is_none() { st.pan = (0.0, 0.0); } // a fitted picture does not move
                    return true;
                }
                let hv = st.hits.iter().find(|(r, _)| x >= r.left && x < r.right && y >= r.top && y < r.bottom).map(|h| h.1);
                let c = hv != st.hover;
                st.hover = hv;
                c
            });
            if changed { repaint(); }
            LRESULT(0)
        }
        WM_KEYDOWN => {
            let k = VIRTUAL_KEY(wp.0 as u16);
            ST.with(|s| {
                let mut st = s.borrow_mut();
                match k {
                    VK_LEFT | VK_PRIOR => step(hwnd, &mut st, -1),
                    VK_RIGHT | VK_NEXT | VK_SPACE => step(hwnd, &mut st, 1),
                    VK_HOME => { let i = st.i as isize; step(hwnd, &mut st, -i) }
                    VK_END => { let n = st.list.len() as isize; step(hwnd, &mut st, n) }
                    VK_OEM_PLUS | VK_ADD => act(hwnd, &mut st, Act::ZoomIn, vw, vh),
                    VK_OEM_MINUS | VK_SUBTRACT => act(hwnd, &mut st, Act::ZoomOut, vw, vh),
                    VK_0 | VK_NUMPAD0 => act(hwnd, &mut st, Act::Fit, vw, vh),
                    VK_R => act(hwnd, &mut st, Act::Rotate, vw, vh),
                    VK_F11 => toggle_full(hwnd, &mut st),
                    VK_ESCAPE if st.full_screen.is_some() => toggle_full(hwnd, &mut st),
                    _ => {}
                }
            });
            repaint();
            LRESULT(0)
        }
        WM_CLOSE => {
            let _ = DestroyWindow(hwnd);
            LRESULT(0)
        }
        WM_DESTROY => {
            // freed on close: the decoded picture and the render target go with the state
            ST.with(|s| *s.borrow_mut() = State::default());
            WIN.store(0, Relaxed);
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wp, lp),
    }
}

// ======================= opening =======================

fn request_file() -> std::path::PathBuf {
    std::env::temp_dir().join("shellbits-photos-open.txt")
}
/// Leave a file name for the apps process to open.
pub fn request(path: &str) {
    let _ = std::fs::write(request_file(), path);
}
pub fn take_request() -> Option<String> {
    let s = std::fs::read_to_string(request_file()).ok()?;
    let _ = std::fs::remove_file(request_file());
    let s = s.trim().trim_matches('"').to_string();
    (!s.is_empty()).then_some(s)
}

/// Open the viewer (or bring it forward) on `path`.
pub unsafe fn show(inst: HINSTANCE, path: Option<String>) {
    let mut h = HWND(WIN.load(Relaxed) as *mut c_void);
    if h.is_invalid() {
        let wc = WNDCLASSW { style: CS_DBLCLKS, lpfnWndProc: Some(proc), hInstance: inst, lpszClassName: w!("shellbits_photos"), hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(), ..Default::default() };
        RegisterClassW(&wc);
        let Ok(w_) = CreateWindowExW(WINDOW_EX_STYLE(0), w!("shellbits_photos"), w!("Photos"), WS_OVERLAPPEDWINDOW, CW_USEDEFAULT, CW_USEDEFAULT, 1280, 820, None, None, Some(inst), None) else { return };
        h = w_;
        let dark = 1u32;
        let _ = DwmSetWindowAttribute(h, DWMWA_USE_IMMERSIVE_DARK_MODE, &dark as *const _ as *const c_void, 4);
        let mica = 2u32; // the title bar takes Windows' Mica like the real app's
        let _ = DwmSetWindowAttribute(h, DWMWA_SYSTEMBACKDROP_TYPE, &mica as *const _ as *const c_void, 4);
        WIN.store(h.0 as isize, Relaxed);
        ST.with(|s| { let _ = make_rt(&mut s.borrow_mut()); });
    }
    if let Some(p) = path {
        ST.with(|s| { let mut st = s.borrow_mut(); set_file(&mut st, &p); title(h, &st); });
    }
    let _ = ShowWindow(h, if IsIconic(h).as_bool() { SW_RESTORE } else { SW_SHOW });
    crate::flyout::force_foreground(h);
    let _ = InvalidateRect(Some(h), None, false);
}

/// `--snapshot-photos out.bmp <file> [keys]`: render the viewer off-screen (keys: + - r > <).
pub unsafe fn snapshot(out: &str, file: &str, keys: &str) -> windows::core::Result<()> {
    let (w, h) = (1280i32, 780i32);
    let bi = BITMAPINFO { bmiHeader: BITMAPINFOHEADER { biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32, biWidth: w, biHeight: -h, biPlanes: 1, biBitCount: 32, ..Default::default() }, ..Default::default() };
    let mut bits = std::ptr::null_mut();
    let dib = CreateDIBSection(None, &bi, DIB_RGB_COLORS, &mut bits, None, 0)?;
    let dc = CreateCompatibleDC(None);
    let old = SelectObject(dc, dib.into());
    ST.with(|s| -> windows::core::Result<()> {
        let mut st = s.borrow_mut();
        make_rt(&mut st)?;
        let rt = st.rt.clone().unwrap();
        rt.BindDC(dc, &RECT { left: 0, top: 0, right: w, bottom: h })?;
        set_file(&mut st, file);
        let (vw, vh) = (w as f32, h as f32 - BAR);
        for k in keys.chars() {
            let a = match k { '+' => Act::ZoomIn, '-' => Act::ZoomOut, 'r' => Act::Rotate, '>' => Act::Next, _ => Act::Prev };
            act(HWND::default(), &mut st, a, vw, vh);
        }
        rt.BeginDraw();
        draw(&mut st, w as f32, h as f32)?;
        rt.EndDraw(None, None)
    })?;
    let _ = GdiFlush();
    write_bmp(out, w, h, std::slice::from_raw_parts(bits as *const u8, (w * h * 4) as usize));
    SelectObject(dc, old);
    let _ = DeleteDC(dc);
    let _ = DeleteObject(dib.into());
    Ok(())
}

/// Write top-down BGRA pixels as an opaque 32-bit BMP (the off-screen renders).
pub fn write_bmp(out: &str, w: i32, h: i32, px: &[u8]) {
    let mut o = Vec::with_capacity(54 + px.len());
    o.extend_from_slice(b"BM");
    o.extend_from_slice(&((54 + px.len()) as u32).to_le_bytes());
    o.extend_from_slice(&[0; 4]);
    o.extend_from_slice(&54u32.to_le_bytes());
    o.extend_from_slice(&40u32.to_le_bytes());
    o.extend_from_slice(&w.to_le_bytes());
    o.extend_from_slice(&(-h).to_le_bytes());
    o.extend_from_slice(&1u16.to_le_bytes());
    o.extend_from_slice(&32u16.to_le_bytes());
    o.extend_from_slice(&[0; 24]);
    px.chunks(4).for_each(|p| o.extend_from_slice(&[p[0], p[1], p[2], 255]));
    let _ = std::fs::write(out, o);
}

#[cfg(test)]
mod tests {
    #[test]
    fn folder_order_and_fit() {
        let names: Vec<String> = ["b.JPG", "notes.txt", "a.png", "C.webp"].iter().map(|s| s.to_string()).collect();
        let (list, i) = super::siblings(&names, "b.jpg");
        assert_eq!(list, vec!["a.png", "b.JPG", "C.webp"]);
        assert_eq!(i, 1);
        assert_eq!(super::fit_scale(4000.0, 2000.0, 0, 1000.0, 1000.0), 0.25);
        assert_eq!(super::fit_scale(4000.0, 2000.0, 1, 1000.0, 1000.0), 0.25);
        assert_eq!(super::fit_scale(100.0, 50.0, 0, 1000.0, 1000.0), 1.0); // small pictures are not blown up
        // the point under the pointer stays put when zooming
        assert_eq!(super::zoom_about((0.0, 0.0), (100.0, 0.0), 1.0, 2.0), (-100.0, 0.0));
        assert_eq!(super::exif_turns(6), 1);
        assert_eq!(super::exif_turns(1), 0);
        assert_eq!(super::size_text(3 << 20), "3.0 MB");
        assert!(!super::is_picture("x.txt") && super::is_picture("x.HEIC"));
    }
}
