//! Photos: a picture viewer in place of Windows' Photos app (which takes ~150-250 MB to show one
//! picture). Opens a file, steps through the other pictures of its folder, zooms around the pointer,
//! pans by dragging, rotates the view, honours the camera's orientation tag. One picture is decoded
//! at a time, at most twice the screen's size.

use std::cell::RefCell;
use std::ffi::c_void;
use std::sync::atomic::{AtomicIsize, Ordering::Relaxed};

use windows::core::{w, HSTRING, PCWSTR};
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

/// "2025:11:08 21:51:53" (the camera's date) -> "8 Nov 2025, 21:51".
pub fn exif_date(t: &str) -> Option<String> {
    let (d, tm) = t.trim().trim_end_matches('\0').split_once(' ')?;
    let p: Vec<u32> = d.split(':').filter_map(|x| x.parse().ok()).collect();
    if p.len() != 3 || !(1..=12).contains(&p[1]) { return None; }
    const M: [&str; 12] = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];
    Some(format!("{} {} {}, {}", p[2], M[p[1] as usize - 1], p[0], tm.get(..5)?))
}

/// The picture area: the window less the toolbar, the film strip and the info pane when shown.
fn view(st: &State, w: f32, h: f32) -> (f32, f32) {
    (w - if st.info { INFO } else { 0.0 }, h - BAR - if st.strip { STRIP } else { 0.0 })
}

/// Saved window rectangle "x y w h maximised".
pub fn parse_place(t: &str) -> Option<(i32, i32, i32, i32, bool)> {
    let v: Vec<i32> = t.split_whitespace().filter_map(|x| x.parse().ok()).collect();
    (v.len() == 5 && v[2] >= 300 && v[3] >= 200).then(|| (v[0], v[1], v[2], v[3], v[4] == 1))
}

fn place_file() -> std::path::PathBuf {
    std::path::PathBuf::from(std::env::var("LOCALAPPDATA").unwrap_or_default()).join("shellbits").join("photos.txt")
}

// ======================= state =======================

#[derive(Clone, Copy, PartialEq)]
enum Act { Prev, Next, ZoomIn, ZoomOut, Fit, Rotate, Folder, More, Thumb(usize) }

const STRIP: f32 = 84.0; // the film strip above the toolbar
const INFO: f32 = 300.0;  // the file info pane at the right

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
    crop: Option<(f32, f32, f32, f32)>, // crop mode (C): the area dragged out, in window coordinates
    cropping: bool,
    bright: i32, // -100..=100: [ and ] darken / brighten; Ctrl+S saves it
    drag: Option<(i32, i32, (f32, f32))>,
    hover: Option<Act>,
    hits: Vec<(D2D_RECT_F, Act)>,
    full_screen: Option<WINDOWPLACEMENT>,
    strip: bool,
    info: bool,
    slideshow: bool,
    thumbs: std::collections::HashMap<usize, Option<ID2D1Bitmap>>,
    meta: Vec<(String, String)>,
    rt: Option<ID2D1DCRenderTarget>,
    dw: Option<IDWriteFactory>,
}

thread_local! {
    static ST: RefCell<State> = RefCell::new(State::default());
}

// ======================= loading =======================

/// Decode a picture, turned upright, no bigger than `max` on either side, as premultiplied BGRA.
/// Ctrl+S after rotating: write the picture turned, in its own format, after asking (it replaces the file).
unsafe fn save_rotation(hwnd: HWND) {
    let (path, rot, bright) = ST.with(|s| { let s = s.borrow(); (s.list.get(s.i).map(|n| std::path::Path::new(&s.folder).join(n).to_string_lossy().into_owned()), s.rot, s.bright) });
    let Some(path) = path.filter(|_| rot != 0 || bright != 0) else { return };
    let name = std::path::Path::new(&path).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    if crate::dialog::ask(Some(hwnd), "Save changes?", &format!("{name} will be saved with your edits, replacing the file."), &["Save", "Cancel"], 0) != Some(0) {
        return;
    }
    if edit_file(&path, rot, bright, None).is_ok() {
        ST.with(|s| { let mut s = s.borrow_mut(); load(&mut s); });
        let _ = InvalidateRect(Some(hwnd), None, false);
    }
}

/// Rewrite `path` turned `rot` quarter turns clockwise, in the same container format (via a temp file).
#[cfg(test)]
unsafe fn rotate_file(path: &str, rot: u8) -> windows::core::Result<()> {
    edit_file(path, rot, 0, None)
}

/// A dragged area in the window, as (x, y, w, h) pixels of the full-size picture. `s` is the drawn scale,
/// (cx, cy) the picture's centre on screen, (dw, dh) the decoded size and `full` the file's size.
pub fn crop_px(r: (f32, f32, f32, f32), s: f32, cx: f32, cy: f32, dw: f32, dh: f32, full: (u32, u32)) -> Option<(i32, i32, i32, i32)> {
    let k = full.0 as f32 / dw;
    let to = |x: f32, y: f32| ((((x - cx) / s + dw / 2.0) * k).clamp(0.0, full.0 as f32), (((y - cy) / s + dh / 2.0) * k).clamp(0.0, full.1 as f32));
    let (a, b) = (to(r.0.min(r.2), r.1.min(r.3)), to(r.0.max(r.2), r.1.max(r.3)));
    let (w, h) = ((b.0 - a.0) as i32, (b.1 - a.1) as i32);
    (w >= 2 && h >= 2).then_some((a.0 as i32, a.1 as i32, w, h))
}

/// Enter in crop mode: ask, then save the file cut to the dragged area (with any rotation / brightness).
unsafe fn apply_crop(hwnd: HWND, vw: f32, vh: f32) {
    let job = ST.with(|s| {
        let s = s.borrow();
        let p = s.pic.as_ref()?;
        let path = std::path::Path::new(&s.folder).join(s.list.get(s.i)?).to_string_lossy().into_owned();
        let sc = scale(&s, vw, vh);
        let r = crop_px(s.crop?, sc, vw / 2.0 + s.pan.0, vh / 2.0 + s.pan.1, p.w, p.h, p.full)?;
        Some((path, r, s.rot, s.bright))
    });
    let Some((path, r, rot, bright)) = job else { return };
    if crate::dialog::ask(Some(hwnd), "Crop picture?", &format!("Keep a {} \u{d7} {} area, replacing the file.", r.2, r.3), &["Crop", "Cancel"], 0) != Some(0) {
        return;
    }
    if edit_file(&path, rot, bright, Some(r)).is_ok() {
        ST.with(|s| { let mut s = s.borrow_mut(); load(&mut s); });
    }
    let _ = InvalidateRect(Some(hwnd), None, false);
}

/// Brighten (+) or darken (-) premultiplied BGRA pixels by `b` percent, towards white or black.
pub fn brighten(px: &mut [u8], b: i32) {
    let b = b.clamp(-100, 100);
    for c in px.chunks_exact_mut(4) {
        let a = c[3] as i32;
        for v in &mut c[..3] {
            let x = *v as i32;
            *v = if b >= 0 { x + (a - x) * b / 100 } else { x * (100 + b) / 100 } as u8;
        }
    }
}

/// Rewrite `path` turned `rot` quarter turns clockwise and brightened `bright` percent, in its own format.
// ponytail: crop is in the file's stored pixels; a JPEG with a camera-turn tag would crop the wrong area (rare; rotate first)
unsafe fn edit_file(path: &str, rot: u8, bright: i32, crop: Option<(i32, i32, i32, i32)>) -> windows::core::Result<()> {
    let tmp = format!("{path}.rotating");
    // everything that holds the file is released before it is replaced
    {
    let wic: IWICImagingFactory = CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)?;
    let dec = wic.CreateDecoderFromFilename(&HSTRING::from(path), None, GENERIC_READ, WICDecodeMetadataCacheOnLoad)?;
    let format = dec.GetContainerFormat()?;
    let frame = dec.GetFrame(0)?;
    let frame: IWICBitmapSource = match crop {
        Some((x, y, w, h)) => {
            let clip = wic.CreateBitmapClipper()?;
            clip.Initialize(&frame, &WICRect { X: x, Y: y, Width: w, Height: h })?;
            clip.into()
        }
        None => frame.into(),
    };
    let src: IWICBitmapSource = if bright != 0 {
        let conv = wic.CreateFormatConverter()?;
        conv.Initialize(&frame, &GUID_WICPixelFormat32bppPBGRA, WICBitmapDitherTypeNone, None, 0.0, WICBitmapPaletteTypeCustom)?;
        let (mut w, mut h) = (0u32, 0u32);
        conv.GetSize(&mut w, &mut h)?;
        let mut px = vec![0u8; (w * h * 4) as usize];
        conv.CopyPixels(std::ptr::null(), w * 4, &mut px)?;
        brighten(&mut px, bright);
        wic.CreateBitmapFromMemory(w, h, &GUID_WICPixelFormat32bppPBGRA, w * 4, &px)?.into()
    } else {
        frame.into()
    };
    let rotator = wic.CreateBitmapFlipRotator()?;
    let how = [WICBitmapTransformRotate0, WICBitmapTransformRotate90, WICBitmapTransformRotate180, WICBitmapTransformRotate270][rot as usize % 4];
    rotator.Initialize(&src, how)?;
    {
        let stream = wic.CreateStream()?;
        stream.InitializeFromFilename(&HSTRING::from(&tmp), GENERIC_WRITE.0)?;
        let enc = wic.CreateEncoder(&format, std::ptr::null())?;
        enc.Initialize(&stream, WICBitmapEncoderNoCache)?;
        let mut fr = None;
        enc.CreateNewFrame(&mut fr, std::ptr::null_mut())?;
        let fr = fr.ok_or_else(|| windows::core::Error::from(E_FAIL))?;
        fr.Initialize(None)?;
        fr.WriteSource(&rotator, std::ptr::null())?;
        fr.Commit()?;
        enc.Commit()?;
    }
    }
    std::fs::rename(&tmp, path).map_err(|_| windows::core::Error::from(E_FAIL))?;
    Ok(())
}

pub(crate) unsafe fn decode(path: &str, max: u32) -> Option<(u32, u32, (u32, u32), Vec<u8>)> {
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

/// Date taken, camera and file facts for the info pane.
unsafe fn read_meta(path: &str, full: (u32, u32), bytes: u64) -> Vec<(String, String)> {
    let mut out = vec![("Name".to_string(), std::path::Path::new(path).file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default())];
    let text = |q: &IWICMetadataQueryReader, k: &str| -> Option<String> {
        use windows::Win32::System::Com::StructuredStorage::{PropVariantClear, PROPVARIANT};
        use windows::Win32::System::Variant::VT_LPSTR;
        let mut v = PROPVARIANT::default();
        q.GetMetadataByName(&HSTRING::from(k), &mut v).ok()?;
        let inner = &v.Anonymous.Anonymous;
        let r = (inner.vt == VT_LPSTR).then(|| inner.Anonymous.pszVal.to_string().ok()).flatten();
        let _ = PropVariantClear(&mut v);
        r.map(|s| s.trim().trim_end_matches('\0').to_string()).filter(|s| !s.is_empty())
    };
    if let Some(q) = CoCreateInstance::<_, IWICImagingFactory>(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER).ok()
        .and_then(|wic| wic.CreateDecoderFromFilename(&HSTRING::from(path), None, GENERIC_READ, WICDecodeMetadataCacheOnDemand).ok())
        .and_then(|d| d.GetFrame(0).ok()).and_then(|f| f.GetMetadataQueryReader().ok()) {
        if let Some(d) = text(&q, "/app1/ifd/exif/{ushort=36867}").and_then(|d| exif_date(&d)) {
            out.push(("Date taken".into(), d));
        }
        let cam = [text(&q, "/app1/ifd/{ushort=271}"), text(&q, "/app1/ifd/{ushort=272}")].into_iter().flatten().collect::<Vec<_>>().join(" ");
        if !cam.is_empty() {
            out.push(("Camera".into(), cam));
        }
    }
    out.push(("Dimensions".into(), format!("{} x {}", full.0, full.1)));
    out.push(("Size".into(), size_text(bytes)));
    if let Ok(m) = std::fs::metadata(path).and_then(|m| m.modified()) {
        let secs = m.duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
        let ft = FILETIME { dwLowDateTime: ((secs + 11_644_473_600) * 10_000_000) as u32, dwHighDateTime: (((secs + 11_644_473_600) * 10_000_000) >> 32) as u32 };
        let (mut local, mut sys) = (FILETIME::default(), SYSTEMTIME::default());
        if windows::Win32::Storage::FileSystem::FileTimeToLocalFileTime(&ft, &mut local).is_ok() && windows::Win32::System::Time::FileTimeToSystemTime(&local, &mut sys).is_ok() {
            const M: [&str; 12] = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];
            out.push(("Modified".into(), format!("{} {} {}, {}:{:02}", sys.wDay, M[(sys.wMonth.clamp(1, 12) - 1) as usize], sys.wYear, sys.wHour, sys.wMinute)));
        }
    }
    out.push(("Folder".into(), std::path::Path::new(path).parent().map(|d| d.to_string_lossy().to_string()).unwrap_or_default()));
    out
}

unsafe fn load(st: &mut State) {
    st.meta.clear();
    st.pic = None;
    st.error = false;
    st.zoom = None;
    st.pan = (0.0, 0.0);
    st.rot = 0;
    st.bright = 0;
    st.cropping = false;
    st.crop = None;
    let Some(name) = st.list.get(st.i) else { return };
    let path = std::path::Path::new(&st.folder).join(name);
    let p = path.to_string_lossy().to_string();
    let max = (GetSystemMetrics(SM_CXSCREEN).max(GetSystemMetrics(SM_CYSCREEN)) * 2).clamp(1024, 8192) as u32;
    let Some(rt) = st.rt.clone() else { return };
    match decode(&p, max) {
        Some((w, h, full, px)) => {
            let props = D2D1_BITMAP_PROPERTIES { pixelFormat: D2D1_PIXEL_FORMAT { format: DXGI_FORMAT_B8G8R8A8_UNORM, alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED }, dpiX: 96.0, dpiY: 96.0 };
            match rt.CreateBitmap(D2D_SIZE_U { width: w, height: h }, Some(px.as_ptr() as *const c_void), w * 4, &props) {
                Ok(bmp) => {
                    let bytes = std::fs::metadata(&path).map_or(0, |m| m.len());
                    st.meta = read_meta(&p, full, bytes);
                    st.pic = Some(Pic { bmp, w: w as f32, h: h as f32, full, bytes });
                }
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
    st.thumbs.clear();
    load(st);
}

unsafe fn make_rt(st: &mut State) -> windows::core::Result<()> {
    if st.rt.is_none() {
        let f: ID2D1Factory = D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None)?;
        let props = D2D1_RENDER_TARGET_PROPERTIES { pixelFormat: D2D1_PIXEL_FORMAT { format: DXGI_FORMAT_B8G8R8A8_UNORM, alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED }, ..Default::default() };
        st.rt = Some(f.CreateDCRenderTarget(&props)?);
        if let Some(rt) = &st.rt { crate::flyout::crisp_text(rt); }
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
    let (pw, vh) = view(st, w, h);
    let bar = h - BAR;

    // the picture
    let s = scale(st, pw, vh);
    rt.PushAxisAlignedClip(&rect(0.0, 0.0, pw, vh), D2D1_ANTIALIAS_MODE_ALIASED);
    if let Some(p) = &st.pic {
        let (c, sn) = [(1.0, 0.0), (0.0, 1.0), (-1.0, 0.0), (0.0, -1.0)][st.rot as usize % 4];
        let (cx, cy) = (pw / 2.0 + st.pan.0, vh / 2.0 + st.pan.1);
        rt.SetTransform(&windows_numerics::Matrix3x2 { M11: s * c, M12: s * sn, M21: -s * sn, M22: s * c, M31: cx, M32: cy });
        let mode = if s > 2.0 { D2D1_BITMAP_INTERPOLATION_MODE_NEAREST_NEIGHBOR } else { D2D1_BITMAP_INTERPOLATION_MODE_LINEAR };
        rt.DrawBitmap(&p.bmp, Some(&rect(-p.w / 2.0, -p.h / 2.0, p.w / 2.0, p.h / 2.0)), 1.0, mode, None);
        if st.bright != 0 {
            // preview of the brightness edit: a veil of white or black over the picture
            let veil = rt.CreateSolidColorBrush(&D2D1_COLOR_F { r: if st.bright > 0 { 1.0 } else { 0.0 }, g: if st.bright > 0 { 1.0 } else { 0.0 }, b: if st.bright > 0 { 1.0 } else { 0.0 }, a: st.bright.abs() as f32 / 100.0 }, None)?;
            rt.FillRectangle(&rect(-p.w / 2.0, -p.h / 2.0, p.w / 2.0, p.h / 2.0), &veil);
        }
        rt.SetTransform(&windows_numerics::Matrix3x2::identity());
        if st.cropping {
            let shade = rt.CreateSolidColorBrush(&D2D1_COLOR_F { r: 0.0, g: 0.0, b: 0.0, a: 0.55 }, None)?;
            match st.crop {
                Some((x0, y0, x1, y1)) => {
                    let (l, t2, r, b2) = (x0.min(x1), y0.min(y1), x0.max(x1), y0.max(y1));
                    for z in [rect(0.0, 0.0, pw, t2), rect(0.0, b2, pw, vh), rect(0.0, t2, l, b2), rect(r, t2, pw, b2)] {
                        rt.FillRectangle(&z, &shade);
                    }
                    rt.DrawRectangle(&rect(l, t2, r, b2), &white, 2.0, None);
                }
                None => rt.FillRectangle(&rect(0.0, 0.0, pw, vh), &shade),
            }
            txt("Drag to choose the area to keep. Enter crops, Esc cancels.", &font(14.0, DWRITE_TEXT_ALIGNMENT_CENTER)?, rect(0.0, 8.0, pw, 36.0), &white);
        }
    } else if st.error {
        let msg = "This file can't be shown. It may be damaged, or in a format Windows has no decoder for.";
        txt(msg, &font(15.0, DWRITE_TEXT_ALIGNMENT_CENTER)?, rect(0.0, 0.0, pw, vh), &soft);
    }
    rt.PopAxisAlignedClip();

    // previous / next: round buttons at the sides, shown when there is somewhere to go
    if !st.slideshow {
        let mut side = |act: Act, x: f32, g: &str, show: bool| -> windows::core::Result<()> {
            if !show { return Ok(()); }
            let r = rect(x, vh / 2.0 - 20.0, x + 40.0, vh / 2.0 + 20.0);
            rt.FillRoundedRectangle(&rrect(r, 20.0), &b(if st.hover == Some(act) { 0x4A4A4A } else { 0x2E2E2E })?);
            txt(g, &glyphs, r, &white);
            hits.push((r, act));
            Ok(())
        };
        side(Act::Prev, 16.0, "\u{E76B}", st.i > 0)?;
        side(Act::Next, pw - 56.0, "\u{E76C}", st.i + 1 < st.list.len())?;
    }

    // film strip: the neighbours, the current one outlined
    if st.strip {
        rt.FillRectangle(&rect(0.0, vh, pw, bar), &b(0x191919)?);
        let cell = 76.0;
        let n = ((pw - 16.0) / cell).max(1.0) as usize;
        let first = st.i.saturating_sub(n / 2).min(st.list.len().saturating_sub(n));
        for (k, idx) in (first..st.list.len()).take(n).enumerate() {
            let r = rect(8.0 + k as f32 * cell + (pw - 16.0 - n.min(st.list.len()) as f32 * cell) / 2.0, vh + 10.0, 0.0, bar - 10.0);
            let r = rect(r.left, r.top, r.left + cell - 8.0, r.bottom);
            if !st.thumbs.contains_key(&idx) {
                let path = std::path::Path::new(&st.folder).join(&st.list[idx]).to_string_lossy().to_string();
                let bmp = decode(&path, 128).and_then(|(tw, th, _, px)| {
                    let props = D2D1_BITMAP_PROPERTIES { pixelFormat: D2D1_PIXEL_FORMAT { format: DXGI_FORMAT_B8G8R8A8_UNORM, alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED }, dpiX: 96.0, dpiY: 96.0 };
                    rt.CreateBitmap(D2D_SIZE_U { width: tw, height: th }, Some(px.as_ptr() as *const c_void), tw * 4, &props).ok()
                });
                st.thumbs.insert(idx, bmp);
            }
            rt.FillRectangle(&r, &b(0x262626)?);
            if let Some(Some(t)) = st.thumbs.get(&idx) {
                let sz = t.GetSize();
                let k2 = ((r.right - r.left) / sz.width).min((r.bottom - r.top) / sz.height);
                let (tw, th) = (sz.width * k2, sz.height * k2);
                let (tx, ty) = (r.left + (r.right - r.left - tw) / 2.0, r.top + (r.bottom - r.top - th) / 2.0);
                rt.DrawBitmap(t, Some(&rect(tx, ty, tx + tw, ty + th)), 1.0, D2D1_BITMAP_INTERPOLATION_MODE_LINEAR, None);
            }
            if idx == st.i {
                rt.DrawRoundedRectangle(&rrect(rect(r.left - 2.0, r.top - 2.0, r.right + 2.0, r.bottom + 2.0), 3.0), &b(0x4CC2FF)?, 2.0, None);
            }
            hits.push((r, Act::Thumb(idx)));
        }
    }

    // file info pane
    if st.info {
        let x = w - INFO;
        rt.FillRectangle(&rect(x, 0.0, w, bar), &b(0x202020)?);
        rt.FillRectangle(&rect(x, 0.0, x + 1.0, bar), &b(0x2E2E2E)?);
        txt("File information", &font(16.0, DWRITE_TEXT_ALIGNMENT_LEADING)?, rect(x + 20.0, 12.0, w - 12.0, 44.0), &white);
        let wrap = font(13.0, DWRITE_TEXT_ALIGNMENT_LEADING)?;
        wrap.SetWordWrapping(DWRITE_WORD_WRAPPING_WRAP)?;
        let mut y = 56.0;
        for (k, v) in &st.meta {
            txt(k, &font(12.0, DWRITE_TEXT_ALIGNMENT_LEADING)?, rect(x + 20.0, y, w - 12.0, y + 18.0), &soft);
            let lines = 1.0 + (v.len() as f32 * 7.0 / (INFO - 40.0)).floor();
            txt(v, &wrap, rect(x + 20.0, y + 18.0, w - 16.0, y + 18.0 + lines * 19.0), &white);
            y += 30.0 + lines * 19.0;
        }
    }

    // bottom toolbar
    rt.FillRectangle(&rect(0.0, bar, w, h), &b(0x202020)?);
    rt.FillRectangle(&rect(0.0, bar, w, bar + 1.0), &b(0x2E2E2E)?);
    let name = st.list.get(st.i).cloned().unwrap_or_default();
    let info = match &st.pic {
        Some(p) => format!("{name}    {} x {}    {}", p.full.0, p.full.1, size_text(p.bytes)),
        None => name,
    };
    txt(&info, &small, rect(16.0, bar, w / 2.0, h), &soft);
    let mut bx = w - 16.0;
    let mut button = |act: Act, g: &str, label: Option<String>| -> windows::core::Result<()> {
        let bw = if label.is_some() { 64.0 } else { 36.0 };
        let r = rect(bx - bw, bar + 8.0, bx, h - 8.0);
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
    button(Act::More, "\u{E712}", None)?;
    button(Act::Folder, "\u{E838}", None)?;
    button(Act::Rotate, "\u{E7AD}", None)?;
    button(Act::Fit, "\u{E9A6}", None)?;
    button(Act::ZoomIn, "\u{E8A3}", None)?;
    button(Act::Fit, "", Some(format!("{:.0}%", s * 100.0)))?;
    button(Act::ZoomOut, "\u{E71F}", None)?;
    if st.list.len() > 1 {
        let t = format!("{} of {}", st.i + 1, st.list.len());
        txt(&t, &font(13.0, DWRITE_TEXT_ALIGNMENT_TRAILING)?, rect(bx - 120.0, bar, bx - 8.0, h), &soft);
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
        Act::Thumb(i) => { let d = i as isize - st.i as isize; step(hwnd, st, d) }
        Act::More => {} // the menu runs from the window procedure, with nothing borrowed
        Act::Folder => {
            // the folder in our own File Explorer, the picture selected by name is not done
            crate::files::request(&st.folder);
            if let Ok(h) = FindWindowW(w!("shellbits_apps"), None) {
                let _ = PostMessageW(Some(h), WM_HOTKEY, WPARAM(crate::FILES_ID as usize), LPARAM(0));
            }
        }
    }
}

const CMD_SLIDES: usize = 1;
const CMD_STRIP: usize = 2;
const CMD_INFO: usize = 3;
const CMD_COPY: usize = 4;
const CMD_WALL: usize = 5;
const CMD_PAINT: usize = 6;
const CMD_DELETE: usize = 7;

unsafe fn current_path() -> Option<String> {
    ST.with(|s| { let st = s.borrow(); st.list.get(st.i).map(|n| std::path::Path::new(&st.folder).join(n).to_string_lossy().to_string()) })
}

unsafe fn more_menu(hwnd: HWND, x: i32, y: i32) {
    let m = CreatePopupMenu().unwrap_or_default();
    for (id, t) in [(CMD_SLIDES, "Slideshow\tF5"), (CMD_STRIP, "Film strip\tS"), (CMD_INFO, "File information\tI"), (0, ""), (CMD_COPY, "Copy\tCtrl+C"), (CMD_WALL, "Set as desktop background"), (CMD_PAINT, "Edit in Paint"), (0, ""), (CMD_DELETE, "Delete\tDel")] {
        if id == 0 { let _ = AppendMenuW(m, MF_SEPARATOR, 0, None); } else { let _ = AppendMenuW(m, MF_STRING, id, &HSTRING::from(t)); }
    }
    let mut pt = POINT { x, y };
    let _ = ClientToScreen(hwnd, &mut pt);
    let pick = crate::menu::track(m, hwnd, pt.x, pt.y, None) as i32 as usize;
    let _ = DestroyMenu(m);
    command(hwnd, pick);
}

/// Copy the picture: as a picture (CF_DIB) and as a file (CF_HDROP), so it pastes into chats and folders alike.
unsafe fn copy_picture(hwnd: HWND, path: &str) {
    use windows::Win32::System::DataExchange::*;
    use windows::Win32::System::Memory::*;
    let Some((w, h, _, px)) = decode(path, 8192) else { return };
    if OpenClipboard(Some(hwnd)).is_err() { return; }
    let _ = EmptyClipboard();
    if let Ok(g) = GlobalAlloc(GMEM_MOVEABLE, 40 + px.len()) {
        let p = GlobalLock(g) as *mut u8;
        if !p.is_null() {
            let hdr = BITMAPINFOHEADER { biSize: 40, biWidth: w as i32, biHeight: h as i32, biPlanes: 1, biBitCount: 32, biSizeImage: px.len() as u32, ..Default::default() };
            std::ptr::copy_nonoverlapping(&hdr as *const _ as *const u8, p, 40);
            let row = (w * 4) as usize;
            for y in 0..h as usize { // bottom-up rows
                std::ptr::copy_nonoverlapping(px.as_ptr().add((h as usize - 1 - y) * row), p.add(40 + y * row), row);
            }
            let _ = GlobalUnlock(g);
            let _ = SetClipboardData(8, Some(HANDLE(g.0))); // CF_DIB
        }
    }
    let wide: Vec<u16> = path.encode_utf16().chain([0, 0]).collect();
    if let Ok(g) = GlobalAlloc(GMEM_MOVEABLE, 20 + wide.len() * 2) {
        let p = GlobalLock(g) as *mut u8;
        if !p.is_null() {
            let head: [u32; 5] = [20, 0, 0, 0, 1]; // DROPFILES: pFiles, pt, fNC, fWide
            std::ptr::copy_nonoverlapping(head.as_ptr() as *const u8, p, 20);
            std::ptr::copy_nonoverlapping(wide.as_ptr() as *const u8, p.add(20), wide.len() * 2);
            let _ = GlobalUnlock(g);
            let _ = SetClipboardData(15, Some(HANDLE(g.0))); // CF_HDROP
        }
    }
    let _ = CloseClipboard();
}

unsafe fn command(hwnd: HWND, id: usize) {
    let Some(path) = current_path() else { return };
    match id {
        CMD_SLIDES => {
            let on = ST.with(|s| { let mut st = s.borrow_mut(); st.slideshow = !st.slideshow; if st.slideshow && st.full_screen.is_none() { toggle_full(hwnd, &mut st); } if !st.slideshow && st.full_screen.is_some() { toggle_full(hwnd, &mut st); } st.slideshow });
            if on { SetTimer(Some(hwnd), 2, 3000, None); } else { let _ = KillTimer(Some(hwnd), 2); }
        }
        CMD_STRIP => ST.with(|s| { let mut st = s.borrow_mut(); st.strip = !st.strip; }),
        CMD_INFO => ST.with(|s| { let mut st = s.borrow_mut(); st.info = !st.info; }),
        CMD_COPY => copy_picture(hwnd, &path),
        CMD_WALL => {
            // Windows' wallpaper setting (the Rust UI's video wallpaper, when playing, stays in front of it)
            let w: Vec<u16> = path.encode_utf16().chain([0]).collect();
            let _ = SystemParametersInfoW(SPI_SETDESKWALLPAPER, 0, Some(w.as_ptr() as *mut c_void), SPIF_UPDATEINIFILE | SPIF_SENDWININICHANGE);
        }
        CMD_PAINT => {
            windows::Win32::UI::Shell::ShellExecuteW(Some(hwnd), w!("open"), w!("mspaint.exe"), &HSTRING::from(format!("\"{path}\"")), PCWSTR::null(), SW_SHOWNORMAL);
        }
        CMD_DELETE => {
            let name = std::path::Path::new(&path).file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
            if crate::dialog::ask(Some(hwnd), "Delete", &format!("Move \"{name}\" to the Recycle Bin?"), &["Delete", "Cancel"], 1) != Some(0) {
                return;
            }
            use windows::Win32::UI::Shell::*;
            let from: Vec<u16> = path.encode_utf16().chain([0, 0]).collect();
            let mut op = SHFILEOPSTRUCTW { hwnd, wFunc: FO_DELETE, pFrom: PCWSTR(from.as_ptr()), fFlags: (FOF_ALLOWUNDO | FOF_NOCONFIRMATION | FOF_SILENT).0 as u16, ..Default::default() };
            if SHFileOperationW(&mut op) == 0 && !op.fAnyOperationsAborted.as_bool() {
                ST.with(|s| {
                    let mut st = s.borrow_mut();
                    let i = st.i;
                    st.list.remove(i);
                    st.thumbs.clear();
                    st.i = i.min(st.list.len().saturating_sub(1));
                    load(&mut st);
                    title(hwnd, &st);
                });
            }
        }
        _ => {}
    }
    let _ = InvalidateRect(Some(hwnd), None, false);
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
    let (cw, h) = client(hwnd);
    let (vw, vh) = ST.with(|s| view(&s.borrow(), cw, h));
    let pt = || ((lp.0 & 0xFFFF) as i16 as f32, ((lp.0 >> 16) & 0xFFFF) as i16 as f32);
    let hit = |x: f32, y: f32| ST.with(|s| s.borrow().hits.iter().find(|(r, _)| x >= r.left && x < r.right && y >= r.top && y < r.bottom).map(|h| h.1));
    let repaint = || { let _ = InvalidateRect(Some(hwnd), None, false); };
    match msg {
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let dc = BeginPaint(hwnd, &mut ps);
            let rc = RECT { left: 0, top: 0, right: cw as i32, bottom: h as i32 };
            ST.with(|s| {
                let mut st = s.borrow_mut();
                if make_rt(&mut st).is_ok() {
                    let rt = st.rt.clone().unwrap();
                    if rt.BindDC(dc, &rc).is_ok() {
                        rt.BeginDraw();
                        let _ = draw(&mut st, cw, h);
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
            if ST.with(|s| s.borrow().cropping) && y < vh {
                ST.with(|s| s.borrow_mut().crop = Some((x, y, x, y)));
                SetCapture(hwnd);
            } else if hit(x, y).is_none() && y < vh {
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
                if hit(x, y) == Some(Act::More) {
                    more_menu(hwnd, x as i32, y as i32);
                } else if let Some(a) = hit(x, y) {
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
                if st.cropping && GetCapture() == hwnd {
                    if let Some(c) = &mut st.crop { (c.2, c.3) = (x.clamp(0.0, vw), y.clamp(0.0, vh)); }
                    return true;
                }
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
        WM_TIMER if wp.0 == 2 => {
            // slideshow: the next picture every 3 s, round to the first after the last
            ST.with(|s| { let mut st = s.borrow_mut(); let n = st.list.len(); if n > 1 { let d = if st.i + 1 >= n { -(st.i as isize) } else { 1 }; step(hwnd, &mut st, d); } });
            repaint();
            LRESULT(0)
        }
        WM_RBUTTONUP => {
            let (x, y) = pt();
            more_menu(hwnd, x as i32, y as i32);
            LRESULT(0)
        }
        WM_KEYDOWN => {
            let k = VIRTUAL_KEY(wp.0 as u16);
            let ctrl = GetKeyState(VK_CONTROL.0 as i32) < 0;
            let cmd = match k {
                VK_F5 => CMD_SLIDES,
                VK_S if !ctrl => CMD_STRIP,
                VK_I => CMD_INFO,
                VK_C if ctrl => CMD_COPY,
                VK_S if ctrl => {
                    save_rotation(hwnd);
                    return LRESULT(0);
                }
                VK_OEM_4 | VK_OEM_6 => {
                    ST.with(|s| { let mut s = s.borrow_mut(); s.bright = (s.bright + if k == VK_OEM_6 { 10 } else { -10 }).clamp(-100, 100); });
                    let _ = InvalidateRect(Some(hwnd), None, false);
                    return LRESULT(0);
                }
                VK_C if !ctrl => {
                    ST.with(|s| { let mut s = s.borrow_mut(); if s.pic.is_some() && s.rot == 0 { s.cropping = !s.cropping; s.crop = None; } });
                    let _ = InvalidateRect(Some(hwnd), None, false);
                    return LRESULT(0);
                }
                VK_RETURN if ST.with(|s| s.borrow().cropping) => {
                    apply_crop(hwnd, vw, vh);
                    return LRESULT(0);
                }
                VK_ESCAPE if ST.with(|s| s.borrow().cropping) => {
                    ST.with(|s| { let mut s = s.borrow_mut(); s.cropping = false; s.crop = None; });
                    let _ = InvalidateRect(Some(hwnd), None, false);
                    return LRESULT(0);
                }
                VK_DELETE => CMD_DELETE,
                VK_ESCAPE if ST.with(|s| s.borrow().slideshow) => CMD_SLIDES,
                _ => 0,
            };
            if cmd != 0 {
                command(hwnd, cmd);
                return LRESULT(0);
            }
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
            // the window's place for next time
            let mut wpl = WINDOWPLACEMENT { length: std::mem::size_of::<WINDOWPLACEMENT>() as u32, ..Default::default() };
            if ST.with(|s| s.borrow().full_screen.is_none()) && GetWindowPlacement(hwnd, &mut wpl).is_ok() {
                let r = wpl.rcNormalPosition;
                let _ = std::fs::create_dir_all(place_file().parent().unwrap());
                let _ = std::fs::write(place_file(), format!("{} {} {} {} {}", r.left, r.top, r.right - r.left, r.bottom - r.top, (wpl.showCmd == SW_SHOWMAXIMIZED.0 as u32) as i32));
            }
            let _ = KillTimer(Some(hwnd), 2);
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
        if let Some((x, y, cw, ch, max)) = parse_place(&std::fs::read_to_string(place_file()).unwrap_or_default()) {
            let wpl = WINDOWPLACEMENT { length: std::mem::size_of::<WINDOWPLACEMENT>() as u32, showCmd: if max { SW_SHOWMAXIMIZED.0 as u32 } else { SW_HIDE.0 as u32 }, rcNormalPosition: RECT { left: x, top: y, right: x + cw, bottom: y + ch }, ..Default::default() };
            let _ = SetWindowPlacement(h, &wpl);
        }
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
    crate::flyout::show_painted(h, if IsIconic(h).as_bool() { SW_RESTORE } else { SW_SHOW }); // never an empty frame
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
            match k {
                's' => st.strip = true,
                'i' => st.info = true,
                k => { let a = match k { '+' => Act::ZoomIn, '-' => Act::ZoomOut, 'r' => Act::Rotate, '>' => Act::Next, _ => Act::Prev }; act(HWND::default(), &mut st, a, vw, vh); }
            }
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
    fn rotation_is_saved() {
        unsafe { let _ = windows::Win32::System::Com::CoInitializeEx(None, windows::Win32::System::Com::COINIT_MULTITHREADED); }
        let p = std::env::temp_dir().join("sb-rot-test.bmp").display().to_string();
        super::write_bmp(&p, 3, 1, &[0u8; 12]);
        unsafe { super::rotate_file(&p, 1).unwrap(); }
        let (w, h, _, _) = unsafe { super::decode(&p, 100).unwrap() };
        assert_eq!((w, h), (1, 3));
        let _ = std::fs::remove_file(&p);
    }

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
        assert_eq!(super::exif_date("2025:11:08 21:51:53"), Some("8 Nov 2025, 21:51".into()));
        assert_eq!(super::exif_date("garbage"), None);
        assert_eq!(super::parse_place("10 20 800 600 1"), Some((10, 20, 800, 600, true)));
        assert_eq!(super::parse_place("1 2 3"), None);
    }
}

#[cfg(test)]
mod bright_tests {
    #[test]
    fn brighten_moves_towards_white_or_black() {
        let mut px = vec![100, 100, 100, 255];
        super::brighten(&mut px, 50);
        assert_eq!(px, vec![177, 177, 177, 255]);
        super::brighten(&mut px, -100);
        assert_eq!(px, vec![0, 0, 0, 255]);
    }
}

#[cfg(test)]
mod crop_tests {
    #[test]
    fn screen_area_to_file_pixels() {
        // a 1000x500 picture decoded at 500x250, drawn at scale 1 centred on (400, 300)
        let r = super::crop_px((150.0, 175.0, 400.0, 300.0), 1.0, 400.0, 300.0, 500.0, 250.0, (1000, 500));
        assert_eq!(r, Some((0, 0, 500, 250)));
        assert_eq!(super::crop_px((10.0, 10.0, 10.5, 10.5), 1.0, 0.0, 0.0, 10.0, 10.0, (10, 10)), None);
    }
}
