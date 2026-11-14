//! Terminal: a console window in place of Windows Terminal (which runs ~100 MB before a prompt).
//! cmd.exe on a pseudo console (term.rs), drawn with Direct2D in the Campbell colours; you type
//! straight into the console (a real TTY: arrows, history, Tab completion, Ctrl+C, programs that ask).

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
const WM_TERM_OUTPUT: u32 = WM_APP + 1;
const PAD: f32 = 10.0;
const FONT_PX: f32 = 14.0;

#[derive(Default)]
struct State {
    console: Option<crate::term::Console>,
    scroll: usize, // lines scrolled up from the bottom
    cell: (f32, f32),
    rt: Option<ID2D1DCRenderTarget>,
    dw: Option<IDWriteFactory>,
    font: Option<IDWriteTextFormat>,
}

thread_local! {
    static ST: RefCell<State> = RefCell::new(State::default());
}

fn changed() {
    unsafe {
        let _ = PostMessageW(Some(HWND(WIN.load(Relaxed) as *mut c_void)), WM_TERM_OUTPUT, WPARAM(0), LPARAM(0));
    }
}

/// What a key sends to the console (VT input), or None for keys that are not typed.
pub fn key_text(vk: u16, ctrl: bool) -> Option<&'static str> {
    Some(match vk {
        0x26 => "\x1b[A",
        0x28 => "\x1b[B",
        0x27 => if ctrl { "\x1b[1;5C" } else { "\x1b[C" },
        0x25 => if ctrl { "\x1b[1;5D" } else { "\x1b[D" },
        0x24 => "\x1b[H",
        0x23 => "\x1b[F",
        0x2E => "\x1b[3~",
        0x2D => "\x1b[2~",
        _ => return None,
    })
}

/// A typed character as the console wants it: Enter = CR, Backspace = DEL, the rest as UTF-8.
pub fn char_text(c: u32) -> Option<String> {
    match c {
        13 => Some("\r".into()),
        8 => Some("\x7f".into()),
        c => char::from_u32(c).map(|c| c.to_string()),
    }
}

unsafe fn ensure_gfx(st: &mut State) -> windows::core::Result<()> {
    if st.rt.is_none() {
        let f: ID2D1Factory = D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None)?;
        let props = D2D1_RENDER_TARGET_PROPERTIES { pixelFormat: D2D1_PIXEL_FORMAT { format: DXGI_FORMAT_B8G8R8A8_UNORM, alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED }, r#type: crate::flyout::rt_type(), ..Default::default() };
        st.rt = Some(f.CreateDCRenderTarget(&props)?);
        if let Some(rt) = &st.rt { crate::flyout::crisp_text(rt); }
        let dw: IDWriteFactory = DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED)?;
        let font = dw.CreateTextFormat(w!("Cascadia Mono"), None, DWRITE_FONT_WEIGHT_NORMAL, DWRITE_FONT_STYLE_NORMAL, DWRITE_FONT_STRETCH_NORMAL, FONT_PX, w!("en-us"))?;
        font.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP)?;
        // the width of one character and the height of a line, from the font itself
        let l = dw.CreateTextLayout(&utf16("MMMMMMMMMM"), &font, 1000.0, 100.0)?;
        let mut m = DWRITE_TEXT_METRICS::default();
        l.GetMetrics(&mut m)?;
        st.cell = (m.width / 10.0, m.height.max(FONT_PX * 1.2));
        st.dw = Some(dw);
        st.font = Some(font);
    }
    Ok(())
}

/// Columns and rows that fit a client area (in 100% units).
pub fn grid_size(w: f32, h: f32, cell: (f32, f32)) -> (usize, usize) {
    (((w - PAD * 2.0) / cell.0.max(1.0)) as usize, ((h - PAD * 2.0) / cell.1.max(1.0)) as usize)
}

unsafe fn draw(st: &mut State, w: f32, h: f32) -> windows::core::Result<()> {
    let rt = st.rt.clone().unwrap();
    let dw = st.dw.clone().unwrap();
    let font = st.font.clone().unwrap();
    rt.Clear(Some(&rgb(0x0C0C0C)));
    let (cw, lh) = st.cell;
    let (lines, cursor) = match &st.console {
        Some(c) => { let sc = c.screen.lock().unwrap(); (sc.runs(), sc.cursor()) }
        None => (vec![vec![("The console could not be started.".to_string(), 9u8)]], (0, 0)),
    };
    let rows = ((h - PAD * 2.0) / lh) as usize;
    let last = lines.len().max(cursor.0 + 1);
    let end = last.saturating_sub(st.scroll);
    let start = end.saturating_sub(rows);
    let def = rt.CreateSolidColorBrush(&rgb(0xCCCCCC), None)?;
    for (k, runs) in lines.iter().enumerate().take(end).skip(start) {
        let y = PAD + (k - start) as f32 * lh;
        let text: String = runs.iter().map(|r| r.0.as_str()).collect();
        let Ok(l) = dw.CreateTextLayout(&utf16(&text), &font, 8000.0, lh) else { continue };
        let mut at = 0u32;
        for (t, c) in runs {
            let n = t.encode_utf16().count() as u32;
            if *c > 0 {
                if let Ok(b) = rt.CreateSolidColorBrush(&rgb(crate::term::PALETTE[*c as usize - 1]), None) {
                    let _ = l.SetDrawingEffect(&b, DWRITE_TEXT_RANGE { startPosition: at, length: n });
                }
            }
            at += n;
        }
        rt.DrawTextLayout(windows_numerics::Vector2 { X: PAD, Y: y }, &l, &def, D2D1_DRAW_TEXT_OPTIONS_NONE);
    }
    // the cursor: a block where the next character goes (hidden while scrolled up)
    if st.scroll == 0 && cursor.0 >= start && cursor.0 < end {
        let (x, y) = (PAD + cursor.1 as f32 * cw, PAD + (cursor.0 - start) as f32 * lh);
        let b = rt.CreateSolidColorBrush(&D2D1_COLOR_F { r: 0.8, g: 0.8, b: 0.8, a: 0.75 }, None)?;
        rt.FillRectangle(&rect(x, y + lh - 3.0, x + cw, y + lh - 1.0), &b);
    }
    let _ = w;
    Ok(())
}

unsafe fn paste(hwnd: HWND) {
    use windows::Win32::System::DataExchange::*;
    use windows::Win32::System::Memory::*;
    if OpenClipboard(Some(hwnd)).is_err() { return; }
    if let Ok(h) = GetClipboardData(13) {
        let p = GlobalLock(HGLOBAL(h.0)) as *const u16;
        if !p.is_null() {
            let n = (0..).take_while(|&i| *p.add(i) != 0).count();
            let t = String::from_utf16_lossy(std::slice::from_raw_parts(p, n)).replace("\r\n", "\r").replace('\n', "\r");
            let _ = GlobalUnlock(HGLOBAL(h.0));
            ST.with(|s| { if let Some(c) = &s.borrow().console { c.write(&t); } });
        }
    }
    let _ = CloseClipboard();
}

unsafe extern "system" fn proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if ST.with(|s| s.try_borrow_mut().is_err()) {
        return DefWindowProcW(hwnd, msg, wp, lp);
    }
    let s = GetDpiForWindow(hwnd) as f32 / 96.0;
    let mut rc = RECT::default();
    let _ = GetClientRect(hwnd, &mut rc);
    let (w, h) = (rc.right as f32 / s, rc.bottom as f32 / s);
    let send = |t: &str| ST.with(|st| { let mut st = st.borrow_mut(); st.scroll = 0; if let Some(c) = &st.console { c.write(t); } });
    match msg {
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let dc = BeginPaint(hwnd, &mut ps);
            ST.with(|st| {
                let mut st = st.borrow_mut();
                if ensure_gfx(&mut st).is_ok() {
                    let rt = st.rt.clone().unwrap();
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
        WM_SIZE => {
            // the console follows the window's size
            ST.with(|st| {
                let mut st = st.borrow_mut();
                let _ = ensure_gfx(&mut st);
                let (cols, rows) = grid_size(w, h, st.cell);
                if let Some(c) = &st.console { c.resize(cols.max(20), rows.max(5)); }
            });
            let _ = InvalidateRect(Some(hwnd), None, false);
            LRESULT(0)
        }
        WM_TERM_OUTPUT => {
            let alive = ST.with(|st| st.borrow().console.as_ref().is_some_and(|c| c.alive()));
            if !alive {
                // the shell ended (exit): close the window, as Windows Terminal does
                let _ = PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0));
            }
            let _ = InvalidateRect(Some(hwnd), None, false);
            LRESULT(0)
        }
        WM_CHAR => {
            if let Some(t) = char_text(wp.0 as u32) {
                send(&t);
            }
            LRESULT(0)
        }
        WM_KEYDOWN => {
            let ctrl = GetKeyState(VK_CONTROL.0 as i32) < 0;
            let shift = GetKeyState(VK_SHIFT.0 as i32) < 0;
            let vk = wp.0 as u16;
            if ctrl && vk == b'V' as u16 || shift && vk == 0x2D {
                paste(hwnd); // Ctrl+V / Shift+Insert
                return LRESULT(0);
            }
            match vk {
                0x21 | 0x22 => {
                    // Page Up / Down: look back through what scrolled past
                    let page = ST.with(|st| { let st = st.borrow(); ((h - PAD * 2.0) / st.cell.1.max(1.0)) as usize });
                    ST.with(|st| { let mut st = st.borrow_mut(); st.scroll = if vk == 0x21 { st.scroll + page } else { st.scroll.saturating_sub(page) }; });
                    let _ = InvalidateRect(Some(hwnd), None, false);
                }
                _ => {
                    if let Some(t) = key_text(vk, ctrl) {
                        send(t);
                    } else {
                        return DefWindowProcW(hwnd, msg, wp, lp);
                    }
                }
            }
            LRESULT(0)
        }
        WM_MOUSEWHEEL => {
            let d = ((wp.0 >> 16) & 0xFFFF) as i16 as i32 / 40; // three lines a notch
            ST.with(|st| {
                let mut st = st.borrow_mut();
                let total = st.console.as_ref().map_or(0, |c| c.screen.lock().unwrap().runs().len());
                st.scroll = (st.scroll as i32 + d).clamp(0, total as i32) as usize;
            });
            let _ = InvalidateRect(Some(hwnd), None, false);
            LRESULT(0)
        }
        WM_RBUTTONUP => {
            paste(hwnd); // right-click pastes, like the console
            LRESULT(0)
        }
        WM_DESTROY => {
            ST.with(|st| *st.borrow_mut() = State::default()); // the shell and its console go with the window
            WIN.store(0, Relaxed);
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wp, lp),
    }
}

/// Open a new Terminal (or bring the open one forward), in your user folder.
pub unsafe fn show(inst: HINSTANCE) {
    let mut h = HWND(WIN.load(Relaxed) as *mut c_void);
    if h.is_invalid() {
        let wc = WNDCLASSW { lpfnWndProc: Some(proc), hInstance: inst, lpszClassName: w!("shellbits_terminal"), hCursor: LoadCursorW(None, IDC_IBEAM).unwrap_or_default(), ..Default::default() };
        RegisterClassW(&wc);
        let Ok(w_) = CreateWindowExW(WINDOW_EX_STYLE(0), w!("shellbits_terminal"), w!("Terminal"), WS_OVERLAPPEDWINDOW, CW_USEDEFAULT, CW_USEDEFAULT, 980, 560, None, None, Some(inst), None) else { return };
        h = w_;
        WIN.store(h.0 as isize, Relaxed);
        let dark = 1u32;
        let _ = DwmSetWindowAttribute(h, DWMWA_USE_IMMERSIVE_DARK_MODE, &dark as *const _ as *const c_void, 4);
        let mica = 2u32;
        let _ = DwmSetWindowAttribute(h, DWMWA_SYSTEMBACKDROP_TYPE, &mica as *const _ as *const c_void, 4);
        let home = std::env::var("USERPROFILE").unwrap_or_else(|_| "C:\\".into());
        ST.with(|st| {
            let mut st = st.borrow_mut();
            let _ = ensure_gfx(&mut st);
            let s = GetDpiForWindow(h) as f32 / 96.0;
            let mut rc = RECT::default();
            let _ = GetClientRect(h, &mut rc);
            let (cols, rows) = grid_size(rc.right as f32 / s, rc.bottom as f32 / s, st.cell);
            st.console = crate::term::start(&home, cols.max(20), rows.max(5), changed).ok();
        });
        let _ = SetWindowTextW(h, &HSTRING::from(if crate::term::uses_powershell() { "Terminal - Windows PowerShell" } else { "Terminal - Command Prompt" }));
    }
    crate::flyout::show_painted(h, if IsIconic(h).as_bool() { SW_RESTORE } else { SW_SHOW }); // never an empty frame
    crate::flyout::force_foreground(h);
}

#[cfg(test)]
mod tests {
    #[test]
    fn keys_and_size() {
        assert_eq!(super::key_text(0x26, false), Some("\x1b[A"));
        assert_eq!(super::key_text(0x41, false), None);
        assert_eq!(super::char_text(13).as_deref(), Some("\r"));
        assert_eq!(super::char_text(8).as_deref(), Some("\x7f"));
        assert_eq!(super::grid_size(820.0, 400.0, (8.0, 20.0)), (100, 19));
    }
}
