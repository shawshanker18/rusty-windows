//! Magnifier (`--magnifier`, or magnify.exe from Start / Run), docked view: a window across the top of
//! the screen showing the area around the pointer enlarged. The window keeps itself out of screen
//! captures (WDA_EXCLUDEFROMCAPTURE), so copying the screen under it never shows the magnifier itself.
//! Wheel over the window: zoom 100%..1600% in 100% steps, like Windows' Magnifier.
//! ponytail: docked view only (no lens or full-screen view), no smoothing of the enlarged picture.

use std::sync::atomic::{AtomicU32, Ordering::Relaxed};

use windows::core::w;
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Dwm::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::UI::WindowsAndMessaging::*;

static ZOOM: AtomicU32 = AtomicU32::new(200); // percent

/// The screen area to show for a view `vw` x `vh` at `zoom` percent around the pointer, kept on a `sw` x `sh` screen.
pub fn source(cursor: (i32, i32), vw: i32, vh: i32, zoom: u32, sw: i32, sh: i32) -> (i32, i32, i32, i32) {
    let (w, h) = ((vw * 100 / zoom as i32).max(1), (vh * 100 / zoom as i32).max(1));
    let x = (cursor.0 - w / 2).clamp(0, (sw - w).max(0));
    let y = (cursor.1 - h / 2).clamp(0, (sh - h).max(0));
    (x, y, w, h)
}

unsafe fn draw(hwnd: HWND) {
    let mut rc = RECT::default();
    let _ = GetClientRect(hwnd, &mut rc);
    let mut p = POINT::default();
    let _ = GetCursorPos(&mut p);
    let (vx, vy) = (GetSystemMetrics(SM_XVIRTUALSCREEN), GetSystemMetrics(SM_YVIRTUALSCREEN));
    let (sw, sh) = (GetSystemMetrics(SM_CXVIRTUALSCREEN), GetSystemMetrics(SM_CYVIRTUALSCREEN));
    let (x, y, w, h) = source((p.x - vx, p.y - vy), rc.right, rc.bottom, ZOOM.load(Relaxed), sw, sh);
    let screen = GetDC(None);
    let dc = GetDC(Some(hwnd));
    SetStretchBltMode(dc, COLORONCOLOR);
    let _ = StretchBlt(dc, 0, 0, rc.right, rc.bottom, Some(screen), x + vx, y + vy, w, h, SRCCOPY);
    ReleaseDC(Some(hwnd), dc);
    ReleaseDC(None, screen);
}

unsafe fn set_title(hwnd: HWND) {
    let t: Vec<u16> = format!("Magnifier \u{2014} {}%  (wheel to zoom)\0", ZOOM.load(Relaxed)).encode_utf16().collect();
    let _ = SetWindowTextW(hwnd, windows::core::PCWSTR(t.as_ptr()));
}

unsafe extern "system" fn proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
        WM_TIMER => { draw(hwnd); LRESULT(0) }
        WM_PAINT => { let mut ps = PAINTSTRUCT::default(); BeginPaint(hwnd, &mut ps); let _ = EndPaint(hwnd, &ps); draw(hwnd); LRESULT(0) }
        WM_ERASEBKGND => LRESULT(1),
        WM_MOUSEWHEEL => {
            let d = ((wp.0 >> 16) & 0xFFFF) as i16;
            let z = ZOOM.load(Relaxed) as i32 + if d > 0 { 100 } else { -100 };
            ZOOM.store(z.clamp(100, 1600) as u32, Relaxed);
            set_title(hwnd);
            LRESULT(0)
        }
        WM_DESTROY => { PostQuitMessage(0); LRESULT(0) }
        _ => DefWindowProcW(hwnd, msg, wp, lp),
    }
}

pub fn run() {
    unsafe {
        let inst = windows::Win32::System::LibraryLoader::GetModuleHandleW(None).unwrap_or_default();
        let wc = WNDCLASSW { lpfnWndProc: Some(proc), hInstance: inst.into(), lpszClassName: w!("shellbits_magnifier"), hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(), ..Default::default() };
        RegisterClassW(&wc);
        let sw = GetSystemMetrics(SM_CXSCREEN);
        let h = GetSystemMetrics(SM_CYSCREEN) / 4;
        let Ok(hwnd) = CreateWindowExW(WS_EX_TOPMOST | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW, w!("shellbits_magnifier"), w!("Magnifier"), WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU | WS_THICKFRAME | WS_VISIBLE, 0, 0, sw, h, None, None, Some(inst.into()), None) else { return };
        let dark = 1u32;
        let _ = DwmSetWindowAttribute(hwnd, DWMWA_USE_IMMERSIVE_DARK_MODE, &dark as *const _ as *const _, 4);
        let _ = SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE);
        set_title(hwnd);
        SetTimer(Some(hwnd), 1, 16, None);
        let mut m = MSG::default();
        while GetMessageW(&mut m, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&m);
            DispatchMessageW(&m);
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn source_follows_and_stays_on_screen() {
        assert_eq!(super::source((960, 540), 1920, 270, 200, 1920, 1080), (480, 473, 960, 135));
        assert_eq!(super::source((5, 5), 1920, 270, 200, 1920, 1080), (0, 0, 960, 135));
        assert_eq!(super::source((1919, 1079), 1920, 270, 400, 1920, 1080), (1440, 1013, 480, 67));
    }
}
