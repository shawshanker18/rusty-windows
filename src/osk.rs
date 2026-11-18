//! On-Screen Keyboard (`--osk`, or osk.exe from Start / Run): a window that never takes the focus,
//! so clicking a key types into the app you were in. Shift, Ctrl, Alt and the Windows key stay
//! pressed for the next key, like Windows' own On-Screen Keyboard.
//! ponytail: one US layout, no word prediction, no numeric pad, no hover-to-type.

use std::cell::RefCell;

use windows::core::w;
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Dwm::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::WindowsAndMessaging::*;

/// (label, virtual key, width in key units). Rows of 15 units.
const ROWS: [&[(&str, u16, f32)]; 5] = [
    &[("Esc", 0x1B, 1.0), ("`", 0xC0, 1.0), ("1", 0x31, 1.0), ("2", 0x32, 1.0), ("3", 0x33, 1.0), ("4", 0x34, 1.0), ("5", 0x35, 1.0), ("6", 0x36, 1.0), ("7", 0x37, 1.0), ("8", 0x38, 1.0), ("9", 0x39, 1.0), ("0", 0x30, 1.0), ("-", 0xBD, 1.0), ("=", 0xBB, 1.0), ("\u{232B}", 0x08, 1.0)],
    &[("Tab", 0x09, 1.5), ("q", 0x51, 1.0), ("w", 0x57, 1.0), ("e", 0x45, 1.0), ("r", 0x52, 1.0), ("t", 0x54, 1.0), ("y", 0x59, 1.0), ("u", 0x55, 1.0), ("i", 0x49, 1.0), ("o", 0x4F, 1.0), ("p", 0x50, 1.0), ("[", 0xDB, 1.0), ("]", 0xDD, 1.0), ("\\", 0xDC, 1.5)],
    &[("Caps", 0x14, 1.75), ("a", 0x41, 1.0), ("s", 0x53, 1.0), ("d", 0x44, 1.0), ("f", 0x46, 1.0), ("g", 0x47, 1.0), ("h", 0x48, 1.0), ("j", 0x4A, 1.0), ("k", 0x4B, 1.0), ("l", 0x4C, 1.0), (";", 0xBA, 1.0), ("'", 0xDE, 1.0), ("Enter", 0x0D, 2.25)],
    &[("Shift", 0x10, 2.25), ("z", 0x5A, 1.0), ("x", 0x58, 1.0), ("c", 0x43, 1.0), ("v", 0x56, 1.0), ("b", 0x42, 1.0), ("n", 0x4E, 1.0), ("m", 0x4D, 1.0), (",", 0xBC, 1.0), (".", 0xBE, 1.0), ("/", 0xBF, 1.0), ("\u{2191}", 0x26, 1.0), ("Shift", 0x10, 1.75)],
    &[("Ctrl", 0x11, 1.5), ("\u{229E}", 0x5B, 1.25), ("Alt", 0x12, 1.25), ("Space", 0x20, 6.0), ("Alt", 0x12, 1.0), ("Del", 0x2E, 1.0), ("\u{2190}", 0x25, 1.0), ("\u{2193}", 0x28, 1.0), ("\u{2192}", 0x27, 1.0)],
];
const MODS: [u16; 4] = [0x10, 0x11, 0x12, 0x5B];
const GAP: f32 = 4.0;

#[derive(Default)]
struct St {
    held: Vec<u16>, // latched modifiers
    hover: Option<(usize, usize)>,
    down: Option<(usize, usize)>,
}
thread_local! { static ST: RefCell<St> = RefCell::new(St::default()); }

/// Key rectangles for a client area w x h (pixels): (row, index, rect).
pub fn layout(w: f32, h: f32) -> Vec<(usize, usize, (f32, f32, f32, f32))> {
    let unit = (w - GAP) / 15.0;
    let kh = (h - GAP) / ROWS.len() as f32;
    let mut out = Vec::new();
    for (r, row) in ROWS.iter().enumerate() {
        let mut x = GAP;
        for (i, k) in row.iter().enumerate() {
            let kw = k.2 * unit;
            out.push((r, i, (x, GAP + r as f32 * kh, x + kw - GAP, GAP + (r + 1) as f32 * kh - GAP)));
            x += kw;
        }
    }
    out
}

/// What a click on key `vk` sends: the held modifiers down, the key, then everything up.
/// A modifier itself toggles (returns no keys).
pub fn press(held: &mut Vec<u16>, vk: u16) -> Vec<(u16, bool)> {
    if MODS.contains(&vk) {
        if let Some(i) = held.iter().position(|m| *m == vk) { held.remove(i); } else { held.push(vk); }
        return Vec::new();
    }
    let mut v: Vec<(u16, bool)> = held.iter().map(|m| (*m, false)).collect();
    v.push((vk, false));
    v.push((vk, true));
    v.extend(held.iter().rev().map(|m| (*m, true)));
    held.clear();
    v
}

fn hit(hwnd: HWND, x: f32, y: f32) -> Option<(usize, usize)> {
    let mut rc = RECT::default();
    let _ = unsafe { GetClientRect(hwnd, &mut rc) };
    layout(rc.right as f32, rc.bottom as f32).into_iter().find(|(_, _, r)| x >= r.0 && x < r.2 && y >= r.1 && y < r.3).map(|(r, i, _)| (r, i))
}

unsafe fn paint(hwnd: HWND) {
    let mut ps = PAINTSTRUCT::default();
    let hdc = BeginPaint(hwnd, &mut ps);
    let mut rc = RECT::default();
    let _ = GetClientRect(hwnd, &mut rc);
    // drawn off screen, then copied in one go (no flicker)
    let dc = CreateCompatibleDC(Some(hdc));
    let bmp = CreateCompatibleBitmap(hdc, rc.right, rc.bottom);
    let old = SelectObject(dc, bmp.into());
    let bg = CreateSolidBrush(COLORREF(0x202020));
    FillRect(dc, &rc, bg);
    let _ = DeleteObject(bg.into());
    let s = GetDpiForWindow(hwnd) as f32 / 96.0;
    let font = CreateFontW((-15.0 * s) as i32, 0, 0, 0, 400, 0, 0, 0, DEFAULT_CHARSET, OUT_DEFAULT_PRECIS, CLIP_DEFAULT_PRECIS, CLEARTYPE_QUALITY, 0, w!("Segoe UI"));
    let of = SelectObject(dc, font.into());
    SetBkMode(dc, TRANSPARENT);
    let (held, hover, down) = ST.with(|s| { let s = s.borrow(); (s.held.clone(), s.hover, s.down) });
    let caps = windows::Win32::UI::Input::KeyboardAndMouse::GetKeyState(0x14) & 1 != 0;
    let shift = held.contains(&0x10);
    for (r, i, k) in layout(rc.right as f32, rc.bottom as f32) {
        let (label, vk, _) = ROWS[r][i];
        let on = held.contains(&vk) || (vk == 0x14 && caps);
        let fill = if on { 0xFFC24C } else if down == Some((r, i)) { 0x2A2A2A } else if hover == Some((r, i)) { 0x3C3C3C } else { 0x323232 }; // COLORREF is BGR
        let br = CreateSolidBrush(COLORREF(fill));
        let pen = CreatePen(PS_SOLID, 1, COLORREF(0x3A3A3A));
        let (ob, op) = (SelectObject(dc, br.into()), SelectObject(dc, pen.into()));
        let _ = RoundRect(dc, k.0 as i32, k.1 as i32, k.2 as i32, k.3 as i32, (8.0 * s) as i32, (8.0 * s) as i32);
        SelectObject(dc, ob);
        SelectObject(dc, op);
        let _ = DeleteObject(br.into());
        let _ = DeleteObject(pen.into());
        SetTextColor(dc, COLORREF(if on { 0x000000 } else { 0xFFFFFF }));
        let shown = if label.len() == 1 && label.as_bytes()[0].is_ascii_lowercase() && (shift ^ caps) { label.to_uppercase() } else { label.to_string() };
        let mut t: Vec<u16> = shown.encode_utf16().collect();
        let mut kr = RECT { left: k.0 as i32, top: k.1 as i32, right: k.2 as i32, bottom: k.3 as i32 };
        DrawTextW(dc, &mut t, &mut kr, DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX);
    }
    SelectObject(dc, of);
    let _ = DeleteObject(font.into());
    let _ = BitBlt(hdc, 0, 0, rc.right, rc.bottom, Some(dc), 0, 0, SRCCOPY);
    SelectObject(dc, old);
    let _ = DeleteObject(bmp.into());
    let _ = DeleteDC(dc);
    let _ = EndPaint(hwnd, &ps);
}

unsafe extern "system" fn proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let pt = || ((lp.0 & 0xFFFF) as i16 as f32, ((lp.0 >> 16) & 0xFFFF) as i16 as f32);
    match msg {
        WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize), // the app you are typing into keeps the focus
        WM_PAINT => { paint(hwnd); LRESULT(0) }
        WM_ERASEBKGND => LRESULT(1),
        WM_SIZE => { let _ = InvalidateRect(Some(hwnd), None, false); LRESULT(0) }
        WM_MOUSEMOVE => {
            let (x, y) = pt();
            let h = hit(hwnd, x, y);
            if ST.with(|s| std::mem::replace(&mut s.borrow_mut().hover, h) != h) { let _ = InvalidateRect(Some(hwnd), None, false); }
            let mut tme = windows::Win32::UI::Input::KeyboardAndMouse::TRACKMOUSEEVENT { cbSize: 16 + size_of::<usize>() as u32, dwFlags: windows::Win32::UI::Input::KeyboardAndMouse::TME_LEAVE, hwndTrack: hwnd, dwHoverTime: 0 };
            let _ = windows::Win32::UI::Input::KeyboardAndMouse::TrackMouseEvent(&mut tme);
            LRESULT(0)
        }
        0x02A3 /* WM_MOUSELEAVE */ => { ST.with(|s| s.borrow_mut().hover = None); let _ = InvalidateRect(Some(hwnd), None, false); LRESULT(0) }
        WM_LBUTTONDOWN => {
            let (x, y) = pt();
            ST.with(|s| s.borrow_mut().down = hit(hwnd, x, y));
            let _ = InvalidateRect(Some(hwnd), None, false);
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            let (x, y) = pt();
            let h = hit(hwnd, x, y);
            let was = ST.with(|s| s.borrow_mut().down.take());
            if let Some((r, i)) = h.filter(|h| Some(*h) == was) {
                let keys = ST.with(|s| press(&mut s.borrow_mut().held, ROWS[r][i].1));
                crate::launcher::inject(&keys);
            }
            let _ = InvalidateRect(Some(hwnd), None, false);
            LRESULT(0)
        }
        WM_DESTROY => { PostQuitMessage(0); LRESULT(0) }
        _ => DefWindowProcW(hwnd, msg, wp, lp),
    }
}

pub fn run() {
    unsafe {
        let inst = windows::Win32::System::LibraryLoader::GetModuleHandleW(None).unwrap_or_default();
        let wc = WNDCLASSW { lpfnWndProc: Some(proc), hInstance: inst.into(), lpszClassName: w!("shellbits_osk"), hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(), ..Default::default() };
        RegisterClassW(&wc);
        let (sw, sh) = (GetSystemMetrics(SM_CXSCREEN), GetSystemMetrics(SM_CYSCREEN));
        let (w, h) = ((sw as f32 * 0.6) as i32, (sw as f32 * 0.6 / 3.6) as i32);
        let Ok(hwnd) = CreateWindowExW(WS_EX_TOPMOST | WS_EX_NOACTIVATE, w!("shellbits_osk"), w!("On-Screen Keyboard"), WS_OVERLAPPEDWINDOW | WS_VISIBLE, (sw - w) / 2, sh - h - 80, w, h, None, None, Some(inst.into()), None) else { return };
        let dark = 1u32;
        let _ = DwmSetWindowAttribute(hwnd, DWMWA_USE_IMMERSIVE_DARK_MODE, &dark as *const _ as *const _, 4);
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
    fn modifiers_latch_for_one_key() {
        let mut held = Vec::new();
        assert!(super::press(&mut held, 0x10).is_empty());
        assert_eq!(super::press(&mut held, 0x41), vec![(0x10, false), (0x41, false), (0x41, true), (0x10, true)]);
        assert!(held.is_empty());
        assert_eq!(super::press(&mut held, 0x41).len(), 2);
    }
    #[test]
    fn rows_fill_the_width() {
        for row in super::ROWS { assert!((row.iter().map(|k| k.2).sum::<f32>() - 15.0).abs() < 0.01, "{row:?}"); }
        assert_eq!(super::layout(1500.0, 400.0).len(), super::ROWS.iter().map(|r| r.len()).sum::<usize>());
    }
}
