//! Media Player: plays a sound or video file with Windows' own Media Foundation player (MFPlay), in a
//! window laid out like Windows 11 Media Player (picture above, a bar with the seek line, time, and
//! play / back 10 s / forward 30 s / volume below). `shellbits --media <file>`.
//! Keys: Space / K play-pause, Left / Right 5 s, J / L 10 s, Up / Down volume, M mute, F11 full screen.
//! ponytail: one file at a time - no library, playlists or subtitles yet.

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
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::StructuredStorage::PROPVARIANT;
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::Input::KeyboardAndMouse::{ReleaseCapture, SetCapture};
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::flyout::{rect, utf16};
use crate::quick::rgb;

pub static WIN: AtomicIsize = AtomicIsize::new(0);
static VIDEO: AtomicIsize = AtomicIsize::new(0);
const T_TICK: usize = 1;
const BAR: f32 = 96.0;
const ACCENT: u32 = 0x4CC2FF;

#[derive(Clone, Copy, PartialEq)]
enum Hit { Seek, Play, Back, Fwd, Vol, Mute, Full }

#[derive(Default)]
struct State {
    player: Option<IMFPMediaPlayer>,
    file: String,
    hits: Vec<(D2D_RECT_F, Hit)>,
    hover: Option<Hit>,
    dragging: bool,
    rt: Option<ID2D1DCRenderTarget>,
    dw: Option<IDWriteFactory>,
    full: Option<WINDOWPLACEMENT>,
}

thread_local! {
    static ST: RefCell<State> = RefCell::new(State::default());
}

/// "m:ss", or "h:mm:ss" past an hour.
pub fn clock(secs: f64) -> String {
    let s = secs.max(0.0) as u64;
    if s >= 3600 { format!("{}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60) } else { format!("{}:{:02}", s / 60, s % 60) }
}

/// Media files this player opens (the File Explorer routes them here).
pub fn is_media(path: &str) -> bool {
    let e = std::path::Path::new(path).extension().map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_default();
    ["mp3", "wav", "wma", "m4a", "aac", "flac", "mp4", "m4v", "mov", "wmv", "avi", "mkv", "webm", "3gp"].contains(&e.as_str())
}

fn request_file() -> std::path::PathBuf {
    std::env::temp_dir().join("shellbits-media-open.txt")
}
/// Ask for a file to be played (from any process).
pub fn request(path: &str) {
    let _ = std::fs::write(request_file(), path);
}
fn take_request() -> Option<String> {
    let f = request_file();
    let t = std::fs::read_to_string(&f).ok()?;
    let _ = std::fs::remove_file(&f);
    Some(t.trim().to_string()).filter(|t| !t.is_empty())
}

/// Position or duration in seconds from MFPlay's PROPVARIANT (VT_I8, 100 ns units).
unsafe fn secs(v: &PROPVARIANT) -> f64 {
    v.Anonymous.Anonymous.Anonymous.hVal as f64 / 1e7
}

unsafe fn pos_dur(p: &IMFPMediaPlayer) -> (f64, f64) {
    let pos = p.GetPosition(&MFP_POSITIONTYPE_100NS).map(|v| secs(&v)).unwrap_or(0.0);
    let dur = p.GetDuration(&MFP_POSITIONTYPE_100NS).map(|v| secs(&v)).unwrap_or(0.0);
    (pos, dur)
}

unsafe fn seek_to(p: &IMFPMediaPlayer, t: f64) {
    let mut v = PROPVARIANT::default();
    (*v.Anonymous.Anonymous).vt = windows::Win32::System::Variant::VT_I8;
    (*v.Anonymous.Anonymous).Anonymous.hVal = (t.max(0.0) * 1e7) as i64;
    let _ = p.SetPosition(&MFP_POSITIONTYPE_100NS, &v);
}

/// A file with a picture (a video), from its size.
unsafe fn has_video(p: &IMFPMediaPlayer) -> bool {
    let mut s = SIZE::default();
    p.GetNativeVideoSize(Some(&mut s), None).is_ok() && s.cx > 0
}

/// The player, if any. Messages can arrive (the video window repainting) while the main window's paint
/// holds the state: then there is no player to hand out for that moment, rather than a panic.
fn player() -> Option<IMFPMediaPlayer> {
    ST.with(|s| s.try_borrow().ok().and_then(|s| s.player.clone()))
}

unsafe fn playing(p: &IMFPMediaPlayer) -> bool {
    p.GetState().is_ok_and(|s| s == MFP_MEDIAPLAYER_STATE_PLAYING)
}

unsafe fn open_file(hwnd: HWND, path: &str) {
    if let Some(old) = ST.with(|s| s.borrow_mut().player.take()) {
        let _ = old.Shutdown();
    }
    static STARTED: std::sync::Once = std::sync::Once::new();
    STARTED.call_once(|| { let _ = MFStartup(MF_VERSION, MFSTARTUP_FULL); });
    let video = HWND(VIDEO.load(Relaxed) as *mut c_void);
    let mut p: Option<IMFPMediaPlayer> = None;
    let made = MFPCreateMediaPlayer(&HSTRING::from(path), true, MFP_CREATION_OPTIONS(0), None::<&IMFPMediaPlayerCallback>, Some(video), Some(&mut p));
    if let Err(e) = &made {
        let _ = std::fs::write(std::env::temp_dir().join("shellbits-media-error.txt"), format!("{path}: {e}"));
    }
    if made.is_ok() {
        ST.with(|s| { let mut s = s.borrow_mut(); s.player = p; s.file = path.to_string(); });
    }
    let name = std::path::Path::new(path).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let _ = SetWindowTextW(hwnd, &HSTRING::from(format!("{name} - Media Player")));
    SetTimer(Some(hwnd), T_TICK, 250, None);
    let _ = InvalidateRect(Some(hwnd), None, false);
}

unsafe fn act(hwnd: HWND, h: Hit, x: f32, w: f32) {
    let Some(p) = player() else { return };
    let (pos, dur) = pos_dur(&p);
    match h {
        Hit::Play => { let _ = if playing(&p) { p.Pause() } else { p.Play() }; }
        Hit::Back => seek_to(&p, pos - 10.0),
        Hit::Fwd => seek_to(&p, (pos + 30.0).min(dur)),
        Hit::Seek => {
            let f = ((x - 24.0) / (w - 48.0)).clamp(0.0, 1.0) as f64;
            seek_to(&p, f * dur);
        }
        Hit::Vol => {
            let f = ((x - (w - 150.0)) / 100.0).clamp(0.0, 1.0);
            let _ = p.SetVolume(f);
            let _ = p.SetMute(false);
        }
        Hit::Mute => { let m = p.GetMute().map(|b| b.as_bool()).unwrap_or(false); let _ = p.SetMute(!m); }
        Hit::Full => full_screen(hwnd),
    }
    let _ = InvalidateRect(Some(hwnd), None, false);
}

/// F11: the window fills its monitor with no frame; again to go back.
unsafe fn full_screen(hwnd: HWND) {
    let back = ST.with(|s| s.borrow_mut().full.take());
    match back {
        Some(wp) => {
            SetWindowLongPtrW(hwnd, GWL_STYLE, (WS_OVERLAPPEDWINDOW | WS_VISIBLE).0 as isize);
            let _ = SetWindowPlacement(hwnd, &wp);
            let _ = SetWindowPos(hwnd, None, 0, 0, 0, 0, SWP_FRAMECHANGED | SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER);
        }
        None => {
            let mut wp = WINDOWPLACEMENT { length: size_of::<WINDOWPLACEMENT>() as u32, ..Default::default() };
            let _ = GetWindowPlacement(hwnd, &mut wp);
            ST.with(|s| s.borrow_mut().full = Some(wp));
            let mon = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
            let mut mi = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
            let _ = GetMonitorInfoW(mon, &mut mi);
            SetWindowLongPtrW(hwnd, GWL_STYLE, (WS_POPUP | WS_VISIBLE).0 as isize);
            let r = mi.rcMonitor;
            let _ = SetWindowPos(hwnd, Some(HWND_TOP), r.left, r.top, r.right - r.left, r.bottom - r.top, SWP_FRAMECHANGED);
        }
    }
}

unsafe fn draw(st: &mut State, w: f32, h: f32) -> windows::core::Result<()> {
    let rt = st.rt.clone().unwrap();
    let dw = st.dw.clone().unwrap();
    let b = |c: u32| rt.CreateSolidColorBrush(&rgb(c), None);
    let small = dw.CreateTextFormat(w!("Segoe UI Variable Text"), None, DWRITE_FONT_WEIGHT_NORMAL, DWRITE_FONT_STYLE_NORMAL, DWRITE_FONT_STRETCH_NORMAL, 12.0, w!("en-us"))?;
    let _ = small.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER);
    let title = dw.CreateTextFormat(w!("Segoe UI Variable Text"), None, DWRITE_FONT_WEIGHT_SEMI_BOLD, DWRITE_FONT_STYLE_NORMAL, DWRITE_FONT_STRETCH_NORMAL, 14.0, w!("en-us"))?;
    let _ = title.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER);
    let _ = title.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP);
    let icons = dw.CreateTextFormat(w!("Segoe Fluent Icons"), None, DWRITE_FONT_WEIGHT_NORMAL, DWRITE_FONT_STYLE_NORMAL, DWRITE_FONT_STRETCH_NORMAL, 16.0, w!("en-us"))?;
    let _ = icons.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_CENTER);
    let _ = icons.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER);
    let text = |s: &str, f: &IDWriteTextFormat, r: D2D_RECT_F, c: u32| -> windows::core::Result<()> {
        rt.DrawText(&utf16(s), f, &r, &b(c)?, D2D1_DRAW_TEXT_OPTIONS_CLIP, DWRITE_MEASURING_MODE_NATURAL);
        Ok(())
    };
    let top = h - BAR;
    rt.Clear(Some(&rgb(0x202020)));
    let mut hits = Vec::new();
    let (pos, dur, play, vol, mute, video) = match &st.player {
        Some(p) => {
            let (a, d) = pos_dur(p);
            (a, d, playing(p), p.GetVolume().unwrap_or(1.0), p.GetMute().map(|m| m.as_bool()).unwrap_or(false), has_video(p))
        }
        None => (0.0, 0.0, false, 1.0, false, false),
    };
    let _ = video;
    // seek line with the elapsed part in the accent colour and a thumb
    let (sx0, sx1, sy) = (24.0, w - 24.0, top + 18.0);
    rt.FillRoundedRectangle(&D2D1_ROUNDED_RECT { rect: rect(sx0, sy - 2.0, sx1, sy + 2.0), radiusX: 2.0, radiusY: 2.0 }, &b(0x5A5A5A)?);
    let f = if dur > 0.0 { (pos / dur).clamp(0.0, 1.0) as f32 } else { 0.0 };
    let tx = sx0 + (sx1 - sx0) * f;
    rt.FillRoundedRectangle(&D2D1_ROUNDED_RECT { rect: rect(sx0, sy - 2.0, tx, sy + 2.0), radiusX: 2.0, radiusY: 2.0 }, &b(ACCENT)?);
    rt.FillEllipse(&D2D1_ELLIPSE { point: windows_numerics::Vector2 { X: tx, Y: sy }, radiusX: 7.0, radiusY: 7.0 }, &b(0x454545)?);
    rt.FillEllipse(&D2D1_ELLIPSE { point: windows_numerics::Vector2 { X: tx, Y: sy }, radiusX: 4.0, radiusY: 4.0 }, &b(ACCENT)?);
    hits.push((rect(sx0 - 6.0, sy - 10.0, sx1 + 6.0, sy + 10.0), Hit::Seek));
    text(&clock(pos), &small, rect(24.0, sy + 6.0, 200.0, sy + 26.0), 0xC8C8C8)?;
    let d = clock(dur);
    text(&d, &small, rect(w - 24.0 - 60.0, sy + 6.0, w - 24.0, sy + 26.0), 0xC8C8C8)?;
    // the file's name at the left, the controls in the middle, volume / full screen at the right
    let name = std::path::Path::new(&st.file).file_stem().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "No file".into());
    text(&name, &title, rect(24.0, top + 44.0, w / 2.0 - 110.0, top + 84.0), 0xFFFFFF)?;
    let cy = top + 64.0;
    let cx = w / 2.0;
    for (hh, g, x0, big) in [(Hit::Back, "\u{ED3C}", cx - 52.0, false), (Hit::Play, if play { "\u{E769}" } else { "\u{E768}" }, cx, true), (Hit::Fwd, "\u{ED3D}", cx + 52.0, false)] {
        let rr = if big { 20.0 } else { 16.0 };
        let r = rect(x0 - rr, cy - rr, x0 + rr, cy + rr);
        if big {
            rt.FillEllipse(&D2D1_ELLIPSE { point: windows_numerics::Vector2 { X: x0, Y: cy }, radiusX: rr, radiusY: rr }, &b(if st.hover == Some(hh) { 0x5FCDFF } else { ACCENT })?);
            text(g, &icons, r, 0x000000)?;
        } else {
            if st.hover == Some(hh) {
                rt.FillEllipse(&D2D1_ELLIPSE { point: windows_numerics::Vector2 { X: x0, Y: cy }, radiusX: rr, radiusY: rr }, &b(0x3A3A3A)?);
            }
            text(g, &icons, r, 0xFFFFFF)?;
        }
        hits.push((r, hh));
    }
    let mr = rect(w - 190.0, cy - 16.0, w - 158.0, cy + 16.0);
    text(if mute || vol == 0.0 { "\u{E74F}" } else { "\u{E767}" }, &icons, mr, 0xFFFFFF)?;
    hits.push((mr, Hit::Mute));
    let (vx0, vx1) = (w - 150.0, w - 50.0);
    rt.FillRoundedRectangle(&D2D1_ROUNDED_RECT { rect: rect(vx0, cy - 2.0, vx1, cy + 2.0), radiusX: 2.0, radiusY: 2.0 }, &b(0x5A5A5A)?);
    let vx = vx0 + (vx1 - vx0) * if mute { 0.0 } else { vol };
    rt.FillRoundedRectangle(&D2D1_ROUNDED_RECT { rect: rect(vx0, cy - 2.0, vx, cy + 2.0), radiusX: 2.0, radiusY: 2.0 }, &b(ACCENT)?);
    rt.FillEllipse(&D2D1_ELLIPSE { point: windows_numerics::Vector2 { X: vx, Y: cy }, radiusX: 6.0, radiusY: 6.0 }, &b(ACCENT)?);
    hits.push((rect(vx0 - 6.0, cy - 10.0, vx1 + 6.0, cy + 10.0), Hit::Vol));
    let fr = rect(w - 40.0, cy - 16.0, w - 8.0, cy + 16.0);
    text("\u{E740}", &icons, fr, 0xFFFFFF)?;
    hits.push((fr, Hit::Full));
    st.hits = hits;
    Ok(())
}

unsafe extern "system" fn video_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let dc = BeginPaint(hwnd, &mut ps);
            // MFPlay paints the picture; a sound file shows the dark background with a note glyph
            match player() {
                Some(p) if has_video(&p) => { let _ = p.UpdateVideo(); }
                _ => {
                    let mut rc = RECT::default();
                    let _ = GetClientRect(hwnd, &mut rc);
                    let br = CreateSolidBrush(COLORREF(0x202020));
                    FillRect(dc, &rc, br);
                    let _ = DeleteObject(br.into());
                }
            }
            let _ = EndPaint(hwnd, &ps);
            LRESULT(0)
        }
        WM_LBUTTONDBLCLK => {
            full_screen(GetParent(hwnd).unwrap_or_default());
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            // a click on the picture plays / pauses, as in Media Player
            let main = GetParent(hwnd).unwrap_or_default();
            act(main, Hit::Play, 0.0, 0.0);
            LRESULT(0)
        }
        WM_ERASEBKGND => LRESULT(1),
        _ => DefWindowProcW(hwnd, msg, wp, lp),
    }
}

unsafe fn layout(hwnd: HWND) {
    let mut rc = RECT::default();
    let _ = GetClientRect(hwnd, &mut rc);
    let s = GetDpiForWindow(hwnd) as f32 / 96.0;
    let bar = (BAR * s) as i32;
    let v = HWND(VIDEO.load(Relaxed) as *mut c_void);
    let _ = SetWindowPos(v, None, 0, 0, rc.right, (rc.bottom - bar).max(0), SWP_NOZORDER);
    if let Some(p) = player() {
        let _ = p.UpdateVideo();
    }
}

unsafe extern "system" fn proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if ST.with(|s| s.try_borrow_mut().is_err()) {
        return DefWindowProcW(hwnd, msg, wp, lp);
    }
    let s = GetDpiForWindow(hwnd) as f32 / 96.0;
    let mut rc = RECT::default();
    let _ = GetClientRect(hwnd, &mut rc);
    let (w, h) = (rc.right as f32 / s, rc.bottom as f32 / s);
    let at = |lp: LPARAM| ((lp.0 & 0xFFFF) as i16 as f32 / s, ((lp.0 >> 16) & 0xFFFF) as i16 as f32 / s);
    let hit_at = |x: f32, y: f32| ST.with(|st| st.borrow().hits.iter().find(|(r, _)| x >= r.left && x < r.right && y >= r.top && y < r.bottom).map(|(_, h)| *h));
    match msg {
        WM_CREATE => {
            let inst = windows::Win32::System::LibraryLoader::GetModuleHandleW(None).map(|m| HINSTANCE(m.0)).ok();
            let wc = WNDCLASSW { style: CS_DBLCLKS, lpfnWndProc: Some(video_proc), hInstance: inst.unwrap_or_default(), lpszClassName: w!("shellbits_media_video"), hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(), ..Default::default() };
            RegisterClassW(&wc);
            let v = CreateWindowExW(WINDOW_EX_STYLE(0), w!("shellbits_media_video"), w!(""), WS_CHILD | WS_VISIBLE | WS_CLIPSIBLINGS, 0, 0, 10, 10, Some(hwnd), None, inst, None).unwrap_or_default();
            VIDEO.store(v.0 as isize, Relaxed);
            LRESULT(0)
        }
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
                    let bar = RECT { left: 0, top: rc.bottom - (BAR * s) as i32, right: rc.right, bottom: rc.bottom };
                    if rt.BindDC(dc, &bar).is_ok() {
                        rt.SetDpi(96.0 * s, 96.0 * s);
                        rt.BeginDraw();
                        // drawn in window coordinates: shift up so the bar's top is at h - BAR
                        rt.SetTransform(&windows_numerics::Matrix3x2::translation(0.0, -(h - BAR)));
                        let _ = draw(&mut st, w, h);
                        rt.SetTransform(&windows_numerics::Matrix3x2::identity());
                        if rt.EndDraw(None, None).is_err() { st.rt = None; }
                    }
                }
            });
            let _ = EndPaint(hwnd, &ps);
            LRESULT(0)
        }
        WM_ERASEBKGND => LRESULT(1),
        WM_SIZE => {
            layout(hwnd);
            let _ = InvalidateRect(Some(hwnd), None, false);
            LRESULT(0)
        }
        WM_TIMER if wp.0 == T_TICK => {
            let _ = InvalidateRect(Some(hwnd), None, false);
            LRESULT(0)
        }
        WM_MOUSEMOVE => {
            let (x, y) = at(lp);
            if ST.with(|st| st.borrow().dragging) {
                act(hwnd, Hit::Seek, x, w);
            }
            let hv = hit_at(x, y);
            if ST.with(|st| std::mem::replace(&mut st.borrow_mut().hover, hv) != hv) {
                let _ = InvalidateRect(Some(hwnd), None, false);
            }
            LRESULT(0)
        }
        WM_LBUTTONDOWN => {
            let (x, y) = at(lp);
            if let Some(hh) = hit_at(x, y) {
                if hh == Hit::Seek {
                    ST.with(|st| st.borrow_mut().dragging = true);
                    SetCapture(hwnd);
                }
                act(hwnd, hh, x, w);
            }
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            ST.with(|st| st.borrow_mut().dragging = false);
            let _ = ReleaseCapture();
            LRESULT(0)
        }
        WM_KEYDOWN => {
            if let Some(p) = player() {
                let (pos, dur) = pos_dur(&p);
                match wp.0 as u32 {
                    0x20 | 0x4B => act(hwnd, Hit::Play, 0.0, w),
                    0x25 => seek_to(&p, pos - 5.0),
                    0x27 => seek_to(&p, (pos + 5.0).min(dur)),
                    0x4A => seek_to(&p, pos - 10.0),
                    0x4C => seek_to(&p, (pos + 10.0).min(dur)),
                    0x26 => { let v = p.GetVolume().unwrap_or(1.0); let _ = p.SetVolume((v + 0.05).min(1.0)); }
                    0x28 => { let v = p.GetVolume().unwrap_or(1.0); let _ = p.SetVolume((v - 0.05).max(0.0)); }
                    0x4D => act(hwnd, Hit::Mute, 0.0, w),
                    0x7A => full_screen(hwnd),
                    0x1B if ST.with(|st| st.borrow().full.is_some()) => full_screen(hwnd),
                    _ => {}
                }
                let _ = InvalidateRect(Some(hwnd), None, false);
            }
            LRESULT(0)
        }
        WM_DESTROY => {
            let p = ST.with(|st| { let mut st = st.borrow_mut(); st.rt = None; st.dw = None; st.hits.clear(); st.full = None; st.player.take() });
            if let Some(p) = p {
                let _ = p.Shutdown();
            }
            WIN.store(0, Relaxed);
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wp, lp),
    }
}

/// Open the player (or bring it forward) and play the file asked for.
pub unsafe fn show(inst: HINSTANCE) {
    let mut h = HWND(WIN.load(Relaxed) as *mut c_void);
    if h.is_invalid() {
        let wc = WNDCLASSW { lpfnWndProc: Some(proc), hInstance: inst, lpszClassName: w!("shellbits_media"), hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(), ..Default::default() };
        RegisterClassW(&wc);
        let Ok(w_) = CreateWindowExW(WINDOW_EX_STYLE(0), w!("shellbits_media"), w!("Media Player"), WS_OVERLAPPEDWINDOW | WS_CLIPCHILDREN, CW_USEDEFAULT, CW_USEDEFAULT, 1100, 720, None, None, Some(inst), None) else { return };
        h = w_;
        WIN.store(h.0 as isize, Relaxed);
        let dark = 1u32;
        let _ = DwmSetWindowAttribute(h, DWMWA_USE_IMMERSIVE_DARK_MODE, &dark as *const _ as *const c_void, 4);
        layout(h);
    }
    if let Some(f) = take_request() {
        open_file(h, &f);
    }
    crate::flyout::show_painted(h, if IsIconic(h).as_bool() { SW_RESTORE } else { SW_SHOW });
    crate::flyout::force_foreground(h);
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn time_and_types() {
        assert_eq!(clock(5.4), "0:05");
        assert_eq!(clock(125.0), "2:05");
        assert_eq!(clock(3725.0), "1:02:05");
        assert!(is_media(r"C:\a\b.MP4"));
        assert!(!is_media("notes.txt"));
    }
}
