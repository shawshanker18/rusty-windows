//! Clock: Stopwatch (start / pause / lap / reset) and Timer (set minutes, start / pause / reset, flashes
//! and beeps when it ends), in place of Windows' Clock app.
//! ponytail: no alarms - an alarm has to fire with the window closed (a scheduled task or a resident
//! timer); add when someone asks. No world clock.

use std::cell::RefCell;
use std::ffi::c_void;
use std::sync::atomic::{AtomicIsize, Ordering::Relaxed};
use std::time::{Duration, Instant};

use windows::core::w;
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Direct2D::Common::*;
use windows::Win32::Graphics::Direct2D::*;
use windows::Win32::Graphics::DirectWrite::*;
use windows::Win32::Graphics::Dwm::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::flyout::{rect, utf16};
use crate::quick::rgb;

pub static WIN: AtomicIsize = AtomicIsize::new(0);
const T_TICK: usize = 1;
const ACCENT: u32 = 0x4CC2FF;

#[derive(Clone, Copy, PartialEq)]
enum Hit { Tab(u8), Go, Lap, Reset, Plus(i64) }

/// Run time of something that can be paused: what ran before plus the current run.
#[derive(Default, Clone, Copy)]
struct Watch { before: Duration, since: Option<Instant> }

impl Watch {
    fn now(&self) -> Duration {
        self.before + self.since.map_or(Duration::ZERO, |s| s.elapsed())
    }
    fn toggle(&mut self) {
        match self.since.take() {
            Some(s) => self.before += s.elapsed(),
            None => self.since = Some(Instant::now()),
        }
    }
}

#[derive(Default)]
struct State {
    tab: u8, // 0 stopwatch, 1 timer
    sw: Watch,
    laps: Vec<Duration>,
    set: Duration, // the timer's length
    tm: Watch,
    rang: bool,
    hits: Vec<(D2D_RECT_F, Hit)>,
    hover: Option<Hit>,
    rt: Option<ID2D1DCRenderTarget>,
    dw: Option<IDWriteFactory>,
}

thread_local! {
    static ST: RefCell<State> = RefCell::new(State { set: Duration::from_secs(300), ..Default::default() });
}

/// "01:02:03.45" (hours always shown, like Windows' stopwatch).
pub fn fmt_stopwatch(d: Duration) -> String {
    let cs = d.as_millis() / 10;
    format!("{:02}:{:02}:{:02}.{:02}", cs / 360000, cs / 6000 % 60, cs / 100 % 60, cs % 100)
}

/// "00:04:59" - rounded up, so a timer shows 00:00:01 until it really ends.
pub fn fmt_timer(d: Duration) -> String {
    let s = d.as_millis().div_ceil(1000);
    format!("{:02}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60)
}

/// The timer's length after a +/- step: 1 second to 99 hours.
pub fn step_set(set: Duration, mins: i64) -> Duration {
    let s = (set.as_secs() as i64 + mins * 60).clamp(60, 99 * 3600);
    Duration::from_secs(s as u64)
}

fn left(st: &State) -> Duration {
    st.set.saturating_sub(st.tm.now())
}

unsafe fn draw(st: &mut State, w: f32, h: f32) -> windows::core::Result<()> {
    let rt = st.rt.clone().unwrap();
    let dw = st.dw.clone().unwrap();
    rt.Clear(Some(&rgb(0x202020)));
    let font = |px: f32, weight: DWRITE_FONT_WEIGHT| -> windows::core::Result<IDWriteTextFormat> {
        let f = dw.CreateTextFormat(w!("Segoe UI Variable Display"), None, weight, DWRITE_FONT_STYLE_NORMAL, DWRITE_FONT_STRETCH_NORMAL, px, w!("en-us"))?;
        f.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_CENTER)?;
        f.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER)?;
        Ok(f)
    };
    let br = |c: u32| rt.CreateSolidColorBrush(&rgb(c), None);
    let text = |s: &str, f: &IDWriteTextFormat, r: D2D_RECT_F, c: u32| -> windows::core::Result<()> {
        rt.DrawText(&utf16(s), f, &r, &br(c)?, D2D1_DRAW_TEXT_OPTIONS_NONE, DWRITE_MEASURING_MODE_NATURAL);
        Ok(())
    };
    let mut hits = Vec::new();
    // tabs
    let tabf = font(14.0, DWRITE_FONT_WEIGHT_SEMI_BOLD)?;
    for (k, name) in ["Stopwatch", "Timer"].iter().enumerate() {
        let r = rect(w / 2.0 - 120.0 + k as f32 * 120.0, 12.0, w / 2.0 + k as f32 * 120.0, 44.0);
        if st.hover == Some(Hit::Tab(k as u8)) {
            rt.FillRoundedRectangle(&D2D1_ROUNDED_RECT { rect: r, radiusX: 4.0, radiusY: 4.0 }, &br(0x2D2D2D)?);
        }
        text(name, &tabf, r, if st.tab == k as u8 { 0xFFFFFF } else { 0x9F9F9F })?;
        if st.tab == k as u8 {
            rt.FillRoundedRectangle(&D2D1_ROUNDED_RECT { rect: rect((r.left + r.right) / 2.0 - 8.0, r.bottom - 3.0, (r.left + r.right) / 2.0 + 8.0, r.bottom), radiusX: 1.5, radiusY: 1.5 }, &br(ACCENT)?);
        }
        hits.push((r, Hit::Tab(k as u8)));
    }
    let big = font((w / 9.0).clamp(36.0, 96.0), DWRITE_FONT_WEIGHT_SEMI_BOLD)?;
    let mid = h * 0.36;
    let (shown, running) = if st.tab == 0 { (fmt_stopwatch(st.sw.now()), st.sw.since.is_some()) } else { (fmt_timer(left(st)), st.tm.since.is_some()) };
    text(&shown, &big, rect(0.0, mid - 60.0, w, mid + 60.0), if st.tab == 1 && st.rang { ACCENT } else { 0xFFFFFF })?;
    if st.tab == 1 && st.rang {
        text("Time's up", &tabf, rect(0.0, mid + 54.0, w, mid + 80.0), 0x9F9F9F)?;
    }
    // round buttons: [Reset] [Start/Pause] [Lap | +1 min]
    let glyph = dw.CreateTextFormat(w!("Segoe Fluent Icons"), None, DWRITE_FONT_WEIGHT_NORMAL, DWRITE_FONT_STYLE_NORMAL, DWRITE_FONT_STRETCH_NORMAL, 18.0, w!("en-us"))?;
    glyph.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_CENTER)?;
    glyph.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER)?;
    let by = mid + 110.0;
    let third = if st.tab == 0 { (Hit::Lap, "\u{E7C1}") } else { (Hit::Plus(1), "\u{E710}") };
    let buttons = [(Hit::Reset, "\u{E777}"), (Hit::Go, if running { "\u{E769}" } else { "\u{E768}" }), third];
    for (k, (hit, g)) in buttons.iter().enumerate() {
        let cx = w / 2.0 + (k as f32 - 1.0) * 72.0;
        let r = rect(cx - 24.0, by - 24.0, cx + 24.0, by + 24.0);
        let fill = if *hit == Hit::Go { if st.hover == Some(*hit) { 0x47B1E8 } else { ACCENT } } else if st.hover == Some(*hit) { 0x3A3A3A } else { 0x2D2D2D };
        rt.FillEllipse(&D2D1_ELLIPSE { point: windows_numerics::Vector2 { X: cx, Y: by }, radiusX: 24.0, radiusY: 24.0 }, &br(fill)?);
        text(g, &glyph, r, if *hit == Hit::Go { 0x000000 } else { 0xFFFFFF })?;
        hits.push((r, *hit));
    }
    if st.tab == 1 && st.tm.since.is_none() {
        // set the length: minus a minute on the left of the time, plus on the right
        let r = rect(w / 2.0 - 260.0, mid - 20.0, w / 2.0 - 220.0, mid + 20.0);
        text("\u{E738}", &glyph, r, if st.hover == Some(Hit::Plus(-1)) { 0xFFFFFF } else { 0x9F9F9F })?;
        hits.push((r, Hit::Plus(-1)));
    }
    // laps, newest first
    if st.tab == 0 {
        let lapf = dw.CreateTextFormat(w!("Segoe UI Variable Text"), None, DWRITE_FONT_WEIGHT_NORMAL, DWRITE_FONT_STYLE_NORMAL, DWRITE_FONT_STRETCH_NORMAL, 14.0, w!("en-us"))?;
        let mut y = by + 48.0;
        for (i, lap) in st.laps.iter().enumerate().rev() {
            if y + 28.0 > h { break; }
            let prev = if i == 0 { Duration::ZERO } else { st.laps[i - 1] };
            let line = format!("{:>3}     {}     {}", i + 1, fmt_stopwatch(*lap - prev), fmt_stopwatch(*lap));
            let l = dw.CreateTextLayout(&utf16(&line), &lapf, w, 28.0)?;
            l.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_CENTER)?;
            rt.DrawTextLayout(windows_numerics::Vector2 { X: 0.0, Y: y }, &l, &br(0xD0D0D0)?, D2D1_DRAW_TEXT_OPTIONS_NONE);
            y += 28.0;
        }
    }
    st.hits = hits;
    Ok(())
}

fn act(st: &mut State, hit: Hit) {
    match (st.tab, hit) {
        (_, Hit::Tab(t)) => st.tab = t,
        (0, Hit::Go) => st.sw.toggle(),
        (0, Hit::Lap) => {
            if st.sw.since.is_some() {
                let t = st.sw.now();
                st.laps.push(t);
            }
        }
        (0, Hit::Reset) => {
            st.sw = Watch::default();
            st.laps.clear();
        }
        (1, Hit::Go) => {
            if st.rang {
                st.tm = Watch::default();
                st.rang = false;
            }
            st.tm.toggle();
        }
        (1, Hit::Reset) => {
            st.tm = Watch::default();
            st.rang = false;
        }
        (1, Hit::Plus(m)) => {
            if st.tm.since.is_none() {
                st.set = step_set(st.set, m);
                st.tm = Watch::default();
                st.rang = false;
            }
        }
        _ => {}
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
    let refresh = || {
        let running = ST.with(|st| { let st = st.borrow(); st.sw.since.is_some() || st.tm.since.is_some() });
        if running { SetTimer(Some(hwnd), T_TICK, 30, None); } else { let _ = KillTimer(Some(hwnd), T_TICK); }
        let _ = InvalidateRect(Some(hwnd), None, false);
    };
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
                        if let Some(rt) = &st.rt { rt.SetTextAntialiasMode(D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE); }
                        st.dw = DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED).ok();
                    }
                }
                if let Some(rt) = st.rt.clone() {
                    if rt.BindDC(dc, &rc).is_ok() {
                        rt.SetDpi(96.0 * s, 96.0 * s);
                        rt.BeginDraw();
                        let _ = draw(&mut st, w, h);
                        if rt.EndDraw(None, None).is_err() { st.rt = None; }
                    }
                }
            });
            let _ = EndPaint(hwnd, &ps);
            LRESULT(0)
        }
        WM_ERASEBKGND => LRESULT(1),
        WM_SIZE => { let _ = InvalidateRect(Some(hwnd), None, false); LRESULT(0) }
        WM_TIMER if wp.0 == T_TICK => {
            let ring = ST.with(|st| {
                let mut st = st.borrow_mut();
                if st.tm.since.is_some() && left(&st).is_zero() {
                    st.tm.toggle();
                    st.rang = true;
                    st.tab = 1;
                    return true;
                }
                false
            });
            if ring {
                // tell you: a beep, and the window flashes until you come to it
                let _ = windows::Win32::System::Diagnostics::Debug::MessageBeep(MB_ICONINFORMATION);
                let fi = FLASHWINFO { cbSize: size_of::<FLASHWINFO>() as u32, hwnd, dwFlags: FLASHW_ALL | FLASHW_TIMERNOFG, uCount: 0, dwTimeout: 0 };
                let _ = FlashWindowEx(&fi);
            }
            refresh();
            LRESULT(0)
        }
        WM_MOUSEMOVE => {
            let (x, y) = at(lp);
            let hv = hit_at(x, y);
            if ST.with(|st| { let mut st = st.borrow_mut(); std::mem::replace(&mut st.hover, hv) != hv }) {
                let _ = InvalidateRect(Some(hwnd), None, false);
            }
            LRESULT(0)
        }
        WM_LBUTTONDOWN => {
            let (x, y) = at(lp);
            if let Some(hv) = hit_at(x, y) {
                ST.with(|st| act(&mut st.borrow_mut(), hv));
                refresh();
            }
            LRESULT(0)
        }
        WM_KEYDOWN => {
            let hit = match wp.0 as u8 {
                b' ' => Some(Hit::Go),
                b'L' => Some(Hit::Lap),
                b'R' | 0x2E => Some(Hit::Reset),
                0x26 => Some(Hit::Plus(1)),
                0x28 => Some(Hit::Plus(-1)),
                0x09 => Some(Hit::Tab(ST.with(|st| 1 - st.borrow().tab))),
                _ => None,
            };
            if let Some(hv) = hit {
                ST.with(|st| act(&mut st.borrow_mut(), hv));
                refresh();
            }
            LRESULT(0)
        }
        WM_DESTROY => {
            ST.with(|st| { let mut st = st.borrow_mut(); st.rt = None; st.dw = None; st.hits.clear(); });
            WIN.store(0, Relaxed);
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wp, lp),
    }
}

/// Open the Clock (or bring it forward). Its stopwatch and timer keep running while the apps process does.
pub unsafe fn show(inst: HINSTANCE) {
    let mut h = HWND(WIN.load(Relaxed) as *mut c_void);
    if h.is_invalid() {
        let wc = WNDCLASSW { lpfnWndProc: Some(proc), hInstance: inst, lpszClassName: w!("shellbits_clock"), hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(), ..Default::default() };
        RegisterClassW(&wc);
        let Ok(w_) = CreateWindowExW(WINDOW_EX_STYLE(0), w!("shellbits_clock"), w!("Clock"), WS_OVERLAPPEDWINDOW, CW_USEDEFAULT, CW_USEDEFAULT, 760, 560, None, None, Some(inst), None) else { return };
        h = w_;
        WIN.store(h.0 as isize, Relaxed);
        let dark = 1u32;
        let _ = DwmSetWindowAttribute(h, DWMWA_USE_IMMERSIVE_DARK_MODE, &dark as *const _ as *const c_void, 4);
    }
    crate::flyout::show_painted(h, if IsIconic(h).as_bool() { SW_RESTORE } else { SW_SHOW }); // never an empty frame
    crate::flyout::force_foreground(h);
}

#[cfg(test)]
mod tests {
    use std::time::Duration;
    #[test]
    fn formats_and_steps() {
        assert_eq!(super::fmt_stopwatch(Duration::from_millis(3_723_456)), "01:02:03.45");
        assert_eq!(super::fmt_timer(Duration::from_millis(299_001)), "00:05:00");
        assert_eq!(super::fmt_timer(Duration::from_millis(400)), "00:00:01");
        assert_eq!(super::fmt_timer(Duration::ZERO), "00:00:00");
        assert_eq!(super::step_set(Duration::from_secs(60), -1), Duration::from_secs(60));
        assert_eq!(super::step_set(Duration::from_secs(300), 1), Duration::from_secs(360));
    }
}
