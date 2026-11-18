//! Sticky Notes (Phase 7): `shellbits --notes`. Every note is a small window: a coloured strip on top
//! (drag it to move; + makes a new note, the bin deletes this one after asking, × hides it) and the text
//! under it. Each note is a file in %LOCALAPPDATA%\shellbits\notes (first line "x y w h", then the text),
//! written whenever the text or the place changes, so nothing is lost. Closing the last note ends the app.

use std::cell::RefCell;
use std::path::PathBuf;

use windows::core::{w, HSTRING};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Dwm::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::WindowsAndMessaging::*;

const BAR: i32 = 32; // the strip at the top (DIPs)
const C_BAR: u32 = 0x2BB5FF; // Sticky Notes' yellow, as COLORREF (BGR)
const C_BODY: u32 = 0x202020;

thread_local!(static NOTES: RefCell<Vec<(isize, isize, PathBuf)>> = const { RefCell::new(Vec::new()) }); // (window, edit, file)

fn dir() -> PathBuf {
    PathBuf::from(std::env::var("LOCALAPPDATA").unwrap_or_default()).join("shellbits").join("notes")
}

/// A note file: "x y w h" then the text. Bad or missing place -> None (cascade).
pub fn parse_note(s: &str) -> (Option<(i32, i32, i32, i32)>, String) {
    let (head, text) = s.split_once('\n').unwrap_or((s, ""));
    let n: Vec<i32> = head.split_whitespace().filter_map(|v| v.parse().ok()).collect();
    if n.len() == 4 { (Some((n[0], n[1], n[2], n[3])), text.to_string()) } else { (None, s.to_string()) }
}

unsafe fn save(hwnd: HWND) {
    let Some((edit, file)) = NOTES.with(|n| n.borrow().iter().find(|x| x.0 == hwnd.0 as isize).map(|x| (HWND(x.1 as *mut _), x.2.clone()))) else { return };
    let mut r = RECT::default();
    let _ = GetWindowRect(hwnd, &mut r);
    let len = GetWindowTextLengthW(edit) as usize;
    let mut buf = vec![0u16; len + 1];
    let got = GetWindowTextW(edit, &mut buf) as usize;
    let text = String::from_utf16_lossy(&buf[..got]);
    let _ = std::fs::create_dir_all(dir());
    let _ = std::fs::write(file, format!("{} {} {} {}\n{}", r.left, r.top, r.right - r.left, r.bottom - r.top, text));
}

unsafe fn new_note(file: Option<PathBuf>) {
    let inst = windows::Win32::System::LibraryLoader::GetModuleHandleW(None).unwrap_or_default();
    let n = NOTES.with(|v| v.borrow().len()) as i32;
    let file = file.unwrap_or_else(|| dir().join(format!("{}.txt", std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis()).unwrap_or(0))));
    let (place, text) = parse_note(&std::fs::read_to_string(&file).unwrap_or_default());
    let (x, y, w_, h) = place.unwrap_or((200 + n * 30, 160 + n * 30, 320, 320));
    let Ok(hwnd) = CreateWindowExW(WINDOW_EX_STYLE(0), w!("shellbits_note"), w!("Sticky Notes"), WS_POPUP | WS_THICKFRAME | WS_CLIPCHILDREN, x, y, w_, h, None, None, Some(inst.into()), None) else { return };
    let round = DWMWCP_ROUND;
    let _ = DwmSetWindowAttribute(hwnd, DWMWA_WINDOW_CORNER_PREFERENCE, &round as *const _ as *const _, 4);
    let edit = CreateWindowExW(WINDOW_EX_STYLE(0), w!("EDIT"), &HSTRING::from(text.replace('\n', "\r\n").replace("\r\r\n", "\r\n")), WS_CHILD | WS_VISIBLE | WINDOW_STYLE((ES_MULTILINE | ES_AUTOVSCROLL | ES_WANTRETURN) as u32), 0, 0, 10, 10, Some(hwnd), None, Some(inst.into()), None).unwrap_or_default();
    let s = GetDpiForWindow(hwnd).max(96) as f32 / 96.0;
    let font = CreateFontW(-(15.0 * s) as i32, 0, 0, 0, 400, 0, 0, 0, DEFAULT_CHARSET, OUT_DEFAULT_PRECIS, CLIP_DEFAULT_PRECIS, CLEARTYPE_QUALITY, 0, w!("Segoe UI Variable Text"));
    SendMessageW(edit, WM_SETFONT, Some(WPARAM(font.0 as usize)), Some(LPARAM(1)));
    NOTES.with(|v| v.borrow_mut().push((hwnd.0 as isize, edit.0 as isize, file)));
    layout(hwnd);
    let _ = ShowWindow(hwnd, SW_SHOW);
    let _ = windows::Win32::UI::Input::KeyboardAndMouse::SetFocus(Some(edit));
}

unsafe fn layout(hwnd: HWND) {
    let Some(edit) = NOTES.with(|n| n.borrow().iter().find(|x| x.0 == hwnd.0 as isize).map(|x| HWND(x.1 as *mut _))) else { return };
    let s = GetDpiForWindow(hwnd).max(96) as f32 / 96.0;
    let mut rc = RECT::default();
    let _ = GetClientRect(hwnd, &mut rc);
    let bar = (BAR as f32 * s) as i32;
    let pad = (12.0 * s) as i32;
    let _ = SetWindowPos(edit, None, pad, bar + pad / 2, rc.right - 2 * pad + (6.0 * s) as i32, rc.bottom - bar - pad, SWP_NOZORDER);
}

/// Which strip button is under x (DIPs from the right edge): 0 +, 1 bin, 2 ×.
fn bar_button(x: f32, w: f32) -> Option<u8> {
    match w - x {
        d if d < 36.0 => Some(2),
        d if d < 72.0 => Some(1),
        _ if x < 36.0 => Some(0),
        _ => None,
    }
}

unsafe extern "system" fn proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let s = GetDpiForWindow(hwnd).max(96) as f32 / 96.0;
    let mut rc = RECT::default();
    let _ = GetClientRect(hwnd, &mut rc);
    match msg {
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let dc = BeginPaint(hwnd, &mut ps);
            let bar = (BAR as f32 * s) as i32;
            FillRect(dc, &RECT { bottom: bar, ..rc }, CreateSolidBrush(COLORREF(C_BAR)));
            FillRect(dc, &RECT { top: bar, ..rc }, CreateSolidBrush(COLORREF(C_BODY)));
            SetBkMode(dc, TRANSPARENT);
            SetTextColor(dc, COLORREF(0x202020));
            let icons = CreateFontW(-(14.0 * s) as i32, 0, 0, 0, 400, 0, 0, 0, DEFAULT_CHARSET, OUT_DEFAULT_PRECIS, CLIP_DEFAULT_PRECIS, CLEARTYPE_QUALITY, 0, w!("Segoe Fluent Icons"));
            let old = SelectObject(dc, icons.into());
            let glyph = |g: char, x: i32| { let t: Vec<u16> = g.to_string().encode_utf16().collect(); let _ = TextOutW(dc, x, (bar as f32 / 2.0 - 7.0 * s) as i32, &t); };
            glyph('\u{E710}', (12.0 * s) as i32);                    // +
            glyph('\u{E74D}', rc.right - (60.0 * s) as i32);        // bin
            glyph('\u{E711}', rc.right - (25.0 * s) as i32);        // ×
            SelectObject(dc, old);
            let _ = DeleteObject(icons.into());
            let _ = EndPaint(hwnd, &ps);
            LRESULT(0)
        }
        WM_NCHITTEST => {
            // the strip drags the note; the edges resize it (the thick frame)
            let hit = DefWindowProcW(hwnd, msg, wp, lp);
            let mut pt = POINT { x: (lp.0 & 0xFFFF) as i16 as i32, y: ((lp.0 >> 16) & 0xFFFF) as i16 as i32 };
            let _ = ScreenToClient(hwnd, &mut pt);
            if hit.0 == HTCLIENT as isize && pt.y < (BAR as f32 * s) as i32 && bar_button(pt.x as f32 / s, rc.right as f32 / s).is_none() {
                return LRESULT(HTCAPTION as isize);
            }
            hit
        }
        WM_LBUTTONUP => {
            let (x, y) = ((lp.0 & 0xFFFF) as i16 as f32 / s, ((lp.0 >> 16) & 0xFFFF) as i16 as f32 / s);
            if y < BAR as f32 {
                match bar_button(x, rc.right as f32 / s) {
                    Some(0) => new_note(None),
                    Some(1) => {
                        if crate::dialog::ask(Some(hwnd), "Delete note", "This note will be deleted.", &["Delete", "Cancel"], 1) == Some(0) {
                            if let Some(f) = NOTES.with(|n| n.borrow().iter().find(|x| x.0 == hwnd.0 as isize).map(|x| x.2.clone())) {
                                let _ = std::fs::remove_file(f);
                            }
                            NOTES.with(|n| n.borrow_mut().retain(|x| x.0 != hwnd.0 as isize));
                            let _ = DestroyWindow(hwnd);
                        }
                    }
                    Some(_) => { let _ = PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0)); }
                    None => {}
                }
            }
            LRESULT(0)
        }
        WM_COMMAND if (wp.0 >> 16) as u32 == EN_CHANGE => { save(hwnd); LRESULT(0) }
        WM_CTLCOLOREDIT => {
            let dc = HDC(wp.0 as *mut _);
            SetTextColor(dc, COLORREF(0xFFFFFF));
            SetBkColor(dc, COLORREF(C_BODY));
            static B: std::sync::atomic::AtomicIsize = std::sync::atomic::AtomicIsize::new(0);
            if B.load(std::sync::atomic::Ordering::Relaxed) == 0 { B.store(CreateSolidBrush(COLORREF(C_BODY)).0 as isize, std::sync::atomic::Ordering::Relaxed); }
            LRESULT(B.load(std::sync::atomic::Ordering::Relaxed))
        }
        WM_SIZE => { layout(hwnd); let _ = InvalidateRect(Some(hwnd), None, false); LRESULT(0) }
        WM_EXITSIZEMOVE => { save(hwnd); LRESULT(0) }
        WM_CLOSE => {
            save(hwnd);
            NOTES.with(|n| n.borrow_mut().retain(|x| x.0 != hwnd.0 as isize));
            let _ = DestroyWindow(hwnd);
            LRESULT(0)
        }
        WM_DESTROY => {
            if NOTES.with(|n| n.borrow().is_empty()) { PostQuitMessage(0); }
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wp, lp),
    }
}

/// `--notes`: every saved note comes back; none saved -> one new note.
pub unsafe fn run() -> windows::core::Result<()> {
    let inst = windows::Win32::System::LibraryLoader::GetModuleHandleW(None)?;
    let wc = WNDCLASSW { lpfnWndProc: Some(proc), hInstance: inst.into(), lpszClassName: w!("shellbits_note"), hCursor: LoadCursorW(None, IDC_ARROW)?, ..Default::default() };
    RegisterClassW(&wc);
    let mut files: Vec<PathBuf> = std::fs::read_dir(dir()).into_iter().flatten().flatten().map(|e| e.path()).filter(|p| p.extension().is_some_and(|x| x == "txt")).collect();
    files.sort();
    if files.is_empty() { new_note(None) } else { files.into_iter().for_each(|f| new_note(Some(f))) }
    let mut msg = MSG::default();
    while GetMessageW(&mut msg, None, 0, 0).as_bool() {
        let _ = TranslateMessage(&msg);
        DispatchMessageW(&msg);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn note_file_keeps_place_and_text() {
        assert_eq!(super::parse_note("10 20 300 200\nhello\nworld"), (Some((10, 20, 300, 200)), "hello\nworld".to_string()));
        assert_eq!(super::parse_note("just text").0, None);
        assert_eq!(super::bar_button(10.0, 320.0), Some(0));
        assert_eq!(super::bar_button(300.0, 320.0), Some(2));
        assert_eq!(super::bar_button(260.0, 320.0), Some(1));
        assert_eq!(super::bar_button(150.0, 320.0), None);
    }
}
