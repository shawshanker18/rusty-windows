//! A Windows 11 style pop-up menu for the menus whose items are ours (Start, taskbar, File Explorer's
//! New / Sort / View, Home, Claude, Settings): rounded 8 px panel on the dark acrylic material, 1 px
//! edge, items 32 px tall with a 16 px glyph at the left and the label after it, a rounded highlight
//! under the mouse or keyboard, separators, check marks. Win32 popup menus look like Windows 7's.
//! Windows' own shell menus (IContextMenu) keep the Win32 menu: their items come from other programs.
//!
//! `pick` is modal like TrackPopupMenu: it returns the chosen id, or None for Esc / a click outside /
//! the menu losing the focus.

use std::cell::RefCell;
use std::ffi::c_void;

use windows::core::w;
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Direct2D::Common::*;
use windows::Win32::Graphics::Direct2D::*;
use windows::Win32::Graphics::DirectWrite::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::UI::Controls::*;
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::flyout::{rect, utf16};
use crate::quick::rgb;

/// One line of a menu. `id` 0 is a separator.
#[derive(Clone, Debug, PartialEq)]
pub struct Item {
    pub id: u32,
    pub glyph: u32, // Segoe Fluent Icons code point, 0 for none
    pub label: String,
    pub hint: String, // dim text at the right (a shortcut or an explanation): the part after a tab
    pub checked: bool,
    pub enabled: bool,
}

impl Item {
    pub fn new(id: u32, glyph: u32, label: &str) -> Self {
        let (l, h) = label.split_once('\t').unwrap_or((label, ""));
        Item { id, glyph, label: l.into(), hint: h.into(), checked: false, enabled: true }
    }
    pub fn sep() -> Self {
        Item { id: 0, glyph: 0, label: String::new(), hint: String::new(), checked: false, enabled: false }
    }
    pub fn checked(mut self, on: bool) -> Self {
        self.checked = on;
        self
    }
}

const ROW: f32 = 32.0;
const SEP: f32 = 9.0;
const PAD: f32 = 4.0;

/// Each item's top and bottom inside the menu (separators are thinner), and the menu's height.
pub fn layout(items: &[Item]) -> (Vec<(f32, f32)>, f32) {
    let mut y = PAD;
    let mut v = Vec::new();
    for it in items {
        let h = if it.id == 0 { SEP } else { ROW };
        v.push((y, y + h));
        y += h;
    }
    (v, y + PAD)
}

/// The next item the arrow keys land on (skipping separators and greyed items), wrapping round.
pub fn step(items: &[Item], now: Option<usize>, down: bool) -> Option<usize> {
    let ok: Vec<usize> = items.iter().enumerate().filter(|(_, it)| it.id != 0 && it.enabled).map(|(i, _)| i).collect();
    if ok.is_empty() {
        return None;
    }
    Some(match now.and_then(|n| ok.iter().position(|&i| i == n)) {
        None => if down { ok[0] } else { ok[ok.len() - 1] },
        Some(k) => if down { ok[(k + 1) % ok.len()] } else { ok[(k + ok.len() - 1) % ok.len()] },
    })
}

#[derive(Default)]
struct St {
    items: Vec<Item>,
    hover: Option<usize>,
    done: Option<Option<u32>>,
    scroll: f32, // a list taller than the screen scrolls (wheel, or the keys keep the highlight in view)
    view: f32,   // the menu's visible height (DIPs)
    rt: Option<ID2D1DCRenderTarget>,
    dw: Option<IDWriteFactory>,
}

thread_local! {
    static ST: RefCell<St> = RefCell::new(St::default());
}

unsafe fn draw(st: &mut St, w: f32) -> windows::core::Result<()> {
    let rt = st.rt.clone().unwrap();
    let dw = st.dw.clone().unwrap();
    rt.Clear(Some(&crate::flyout::base(rgb(0x2C2C2C))));
    let b = |c: u32| rt.CreateSolidColorBrush(&rgb(c), None);
    let fmt = |family: windows::core::PCWSTR, size: f32, align: DWRITE_TEXT_ALIGNMENT| -> windows::core::Result<IDWriteTextFormat> {
        let f = dw.CreateTextFormat(family, None, DWRITE_FONT_WEIGHT_NORMAL, DWRITE_FONT_STYLE_NORMAL, DWRITE_FONT_STRETCH_NORMAL, size, w!("en-us"))?;
        f.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER)?;
        f.SetTextAlignment(align)?;
        f.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP)?;
        Ok(f)
    };
    let text = fmt(w!("Segoe UI Variable Text"), 14.0, DWRITE_TEXT_ALIGNMENT_LEADING)?;
    let icons = fmt(w!("Segoe Fluent Icons"), 16.0, DWRITE_TEXT_ALIGNMENT_CENTER)?;
    let icons12 = fmt(w!("Segoe Fluent Icons"), 12.0, DWRITE_TEXT_ALIGNMENT_CENTER)?;
    let (rows, _) = layout(&st.items);
    let rows: Vec<(f32, f32)> = rows.into_iter().map(|(a, b)| (a - st.scroll, b - st.scroll)).collect();
    let any_glyph = st.items.iter().any(|i| i.glyph != 0 || i.checked);
    for (k, (it, (y0, y1))) in st.items.iter().zip(rows).enumerate() {
        if it.id == 0 {
            rt.FillRectangle(&rect(0.0, (y0 + y1) / 2.0, w, (y0 + y1) / 2.0 + 1.0), &b(0x3B3B3B)?);
            continue;
        }
        if st.hover == Some(k) && it.enabled {
            rt.FillRoundedRectangle(&D2D1_ROUNDED_RECT { rect: rect(PAD, y0, w - PAD, y1), radiusX: 4.0, radiusY: 4.0 }, &b(0x383838)?);
        }
        let fg = b(if it.enabled { 0xFFFFFF } else { 0x7A7A7A })?;
        if it.checked {
            rt.DrawText(&utf16("\u{E73E}"), &icons12, &rect(12.0, y0, 32.0, y1), &fg, D2D1_DRAW_TEXT_OPTIONS_NONE, DWRITE_MEASURING_MODE_NATURAL);
        } else if it.glyph != 0 {
            let g = char::from_u32(it.glyph).map(|c| c.to_string()).unwrap_or_default();
            rt.DrawText(&utf16(&g), &icons, &rect(12.0, y0, 32.0, y1), &fg, D2D1_DRAW_TEXT_OPTIONS_NONE, DWRITE_MEASURING_MODE_NATURAL);
        }
        let x = if any_glyph { 44.0 } else { 16.0 };
        rt.DrawText(&utf16(&it.label), &text, &rect(x, y0, w - 16.0, y1), &fg, D2D1_DRAW_TEXT_OPTIONS_NONE, DWRITE_MEASURING_MODE_NATURAL);
        if !it.hint.is_empty() {
            let hint = fmt(w!("Segoe UI Variable Text"), 12.0, DWRITE_TEXT_ALIGNMENT_TRAILING)?;
            rt.DrawText(&utf16(&it.hint), &hint, &rect(x, y0, w - 16.0, y1), &b(0x9F9F9F)?, D2D1_DRAW_TEXT_OPTIONS_NONE, DWRITE_MEASURING_MODE_NATURAL);
        }
    }
    Ok(())
}

unsafe extern "system" fn proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if ST.with(|s| s.try_borrow_mut().is_err()) {
        return DefWindowProcW(hwnd, msg, wp, lp);
    }
    let s = GetDpiForWindow(hwnd) as f32 / 96.0;
    let at = |lp: LPARAM| ((lp.0 & 0xFFFF) as i16 as f32 / s, ((lp.0 >> 16) & 0xFFFF) as i16 as f32 / s);
    let row_at = |y: f32| ST.with(|st| { let st = st.borrow(); let (rows, _) = layout(&st.items); let y = y + st.scroll; rows.iter().position(|(a, b)| y >= *a && y < *b).filter(|&k| st.items[k].id != 0 && st.items[k].enabled) });
    match msg {
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let hdc = BeginPaint(hwnd, &mut ps);
            let mut rc = RECT::default();
            let _ = GetClientRect(hwnd, &mut rc);
            let params = BP_PAINTPARAMS { cbSize: size_of::<BP_PAINTPARAMS>() as u32, ..Default::default() };
            let mut mem = HDC::default();
            let pb = BeginBufferedPaint(hdc, &rc, BPBF_TOPDOWNDIB, Some(&params), &mut mem);
            if !mem.is_invalid() {
                ST.with(|st| {
                    let mut st = st.borrow_mut();
                    if st.rt.is_none() {
                        if let Ok(f) = D2D1CreateFactory::<ID2D1Factory>(D2D1_FACTORY_TYPE_SINGLE_THREADED, None) {
                            let props = D2D1_RENDER_TARGET_PROPERTIES { pixelFormat: D2D1_PIXEL_FORMAT { format: DXGI_FORMAT_B8G8R8A8_UNORM, alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED }, r#type: crate::flyout::rt_type(), ..Default::default() };
                            st.rt = f.CreateDCRenderTarget(&props).ok();
                            if let Some(rt) = &st.rt { crate::flyout::crisp_text(rt); }
                            st.dw = DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED).ok();
                        }
                    }
                    if let Some(rt) = st.rt.clone() {
                        if rt.BindDC(mem, &rc).is_ok() {
                            rt.SetDpi(96.0 * s, 96.0 * s);
                            rt.BeginDraw();
                            let _ = draw(&mut st, rc.right as f32 / s);
                            if rt.EndDraw(None, None).is_err() { st.rt = None; }
                        }
                    }
                });
                let _ = EndBufferedPaint(pb, true);
            }
            let _ = EndPaint(hwnd, &ps);
            LRESULT(0)
        }
        WM_ERASEBKGND => LRESULT(1),
        WM_MOUSEMOVE => {
            let (_, y) = at(lp);
            let k = row_at(y);
            if ST.with(|st| std::mem::replace(&mut st.borrow_mut().hover, k) != k) {
                let _ = InvalidateRect(Some(hwnd), None, false);
            }
            LRESULT(0)
        }
        WM_MOUSEWHEEL => {
            let d = ((wp.0 >> 16) & 0xFFFF) as i16 as f32 / 120.0;
            ST.with(|st| { let mut st = st.borrow_mut(); let (_, h) = layout(&st.items); let max = (h - st.view).max(0.0); st.scroll = (st.scroll - d * ROW * 3.0).clamp(0.0, max); });
            let _ = InvalidateRect(Some(hwnd), None, false);
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            let (_, y) = at(lp);
            if let Some(k) = row_at(y) {
                ST.with(|st| { let mut st = st.borrow_mut(); let id = st.items[k].id; st.done = Some(Some(id)); });
            }
            LRESULT(0)
        }
        WM_KEYDOWN => {
            match VIRTUAL_KEY(wp.0 as u16) {
                VK_ESCAPE => ST.with(|st| st.borrow_mut().done = Some(None)),
                VK_DOWN | VK_UP => {
                    ST.with(|st| {
                        let mut st = st.borrow_mut();
                        let n = step(&st.items, st.hover, wp.0 as u16 == VK_DOWN.0);
                        st.hover = n;
                        // keep it in view
                        if let Some(k) = n {
                            let (rows, _) = layout(&st.items);
                            let (a, b) = rows[k];
                            if a - PAD < st.scroll { st.scroll = (a - PAD).max(0.0); }
                            if b + PAD > st.scroll + st.view { st.scroll = b + PAD - st.view; }
                        }
                    });
                    let _ = InvalidateRect(Some(hwnd), None, false);
                }
                VK_RETURN | VK_SPACE => ST.with(|st| { let mut st = st.borrow_mut(); if let Some(k) = st.hover { let id = st.items[k].id; st.done = Some(Some(id)); } }),
                _ => {}
            }
            LRESULT(0)
        }
        WM_LBUTTONDOWN | WM_RBUTTONDOWN => {
            let (x, y) = at(lp);
            let mut rc = RECT::default();
            let _ = GetClientRect(hwnd, &mut rc);
            if x < 0.0 || y < 0.0 || x * s >= rc.right as f32 || y * s >= rc.bottom as f32 {
                ST.with(|st| st.borrow_mut().done = Some(None));
            }
            LRESULT(0)
        }
        WM_CAPTURECHANGED if HWND(lp.0 as *mut c_void) != hwnd => {
            ST.with(|st| { let mut st = st.borrow_mut(); if st.done.is_none() { st.done = Some(None); } });
            LRESULT(0)
        }
        WM_ACTIVATE if (wp.0 & 0xFFFF) as u32 == WA_INACTIVE => {
            ST.with(|st| { let mut st = st.borrow_mut(); if st.done.is_none() { st.done = Some(None); } });
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wp, lp),
    }
}

/// Show the menu with its top-left at screen point (x, y) (moved to stay on the screen; above the point
/// when there is no room below) and wait for a choice. `owner` gets the focus back afterwards.
pub unsafe fn pick(owner: HWND, items: Vec<Item>, x: i32, y: i32) -> Option<u32> {
    show(owner, items, x, y, false)
}

/// The same, with the menu's bottom edge at `y` (it opens upward: Start's footer, the taskbar).
pub unsafe fn pick_up(owner: HWND, items: Vec<Item>, x: i32, y: i32) -> Option<u32> {
    show(owner, items, x, y, true)
}

unsafe fn show(owner: HWND, items: Vec<Item>, x: i32, y: i32, up: bool) -> Option<u32> {
    let inst: HINSTANCE = windows::Win32::System::LibraryLoader::GetModuleHandleW(None).map(|m| HINSTANCE(m.0)).unwrap_or_default();
    static REG: std::sync::Once = std::sync::Once::new();
    REG.call_once(|| {
        let wc = WNDCLASSW { lpfnWndProc: Some(proc), hInstance: inst, lpszClassName: w!("shellbits_menu"), hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(), style: CS_DROPSHADOW, ..Default::default() };
        RegisterClassW(&wc);
    });
    // size from the longest label (measured), at the owner's scale
    let s = if owner.is_invalid() { crate::flyout::primary_scale() } else { GetDpiForWindow(owner) as f32 / 96.0 };
    let longest = items.iter().map(|i| i.label.chars().count() as f32 * 7.6 + if i.hint.is_empty() { 0.0 } else { i.hint.chars().count() as f32 * 6.4 + 32.0 }).fold(30.0, f32::max);
    let w = ((longest + 44.0 + 40.0).max(180.0).min(720.0) * s).round() as i32;
    let (_, hgt) = layout(&items);
    // keep it on the screen the point is on
    let mon = MonitorFromPoint(POINT { x, y }, MONITOR_DEFAULTTONEAREST);
    let mut mi = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
    let _ = GetMonitorInfoW(mon, &mut mi);
    let wa = mi.rcWork;
    let room = if up { y - wa.top } else { wa.bottom - y }.max((wa.bottom - wa.top) / 2) - 8;
    let h = ((hgt * s).round() as i32).min(room);
    let px = x.min(wa.right - w).max(wa.left);
    let py = if up || y + h > wa.bottom { (y - h).max(wa.top) } else { y };
    ST.with(|st| { let mut st = st.borrow_mut(); st.items = items; st.hover = None; st.done = None; st.scroll = 0.0; st.view = h as f32 / s; });
    // never takes the focus (a panel like Start closes when it loses it): the mouse is captured instead,
    // and the keys pressed meanwhile are routed here, as Win32 menus do
    let Ok(hwnd) = CreateWindowExW(WS_EX_TOOLWINDOW | WS_EX_TOPMOST | WS_EX_NOACTIVATE, w!("shellbits_menu"), w!(""), WS_POPUP, px, py, w, h, Some(owner), None, Some(inst), None) else { return None };
    let _ = crate::fluent_window(hwnd); // Windows' acrylic material and rounded corners
    // opens the way Windows 11's menus do: the items slide in from the edge at the button over ~170 ms,
    // easing out; driven by a timer inside the modal loop, so it takes clicks and keys while it runs.
    // (A window region would clip it, but DWM ignores regions on a window with a backdrop.)
    let lift = h as f32 / s * 0.25 * if up { -1.0 } else { 1.0 };
    let reveal = |k: f32| {
        let e = 1.0 - (1.0 - k.clamp(0.0, 1.0)).powi(3);
        ST.with(|st| st.borrow_mut().scroll = (1.0 - e) * lift);
        let _ = InvalidateRect(Some(hwnd), None, false);
    };
    reveal(0.0);
    let t0 = std::time::Instant::now();
    const T_OPEN: usize = 0x6D65;
    SetTimer(Some(hwnd), T_OPEN, 8, None);
    let _ = ShowWindow(hwnd, SW_SHOWNA);
    let _ = UpdateWindow(hwnd); // painted before the first frame: no empty grey block
    SetCapture(hwnd);
    // modal loop: a press outside the menu (anywhere else on screen) closes it, like a Win32 menu
    let mut msg = MSG::default();
    while ST.with(|st| st.borrow().done.is_none()) {
        if !GetMessageW(&mut msg, None, 0, 0).as_bool() {
            PostQuitMessage(msg.wParam.0 as i32);
            break;
        }
        if msg.message == WM_TIMER && msg.hwnd == hwnd && msg.wParam.0 == T_OPEN {
            let k = t0.elapsed().as_secs_f32() / 0.17;
            if k >= 1.0 {
                let _ = KillTimer(Some(hwnd), T_OPEN);
                reveal(1.0);
            } else {
                reveal(k);
            }
            continue;
        }
        if matches!(msg.message, WM_KEYDOWN | WM_SYSKEYDOWN) {
            msg.hwnd = hwnd; // the keys belong to the menu while it is open
        }
        if matches!(msg.message, WM_LBUTTONDOWN | WM_RBUTTONDOWN | WM_NCLBUTTONDOWN | WM_NCRBUTTONDOWN) && msg.hwnd != hwnd {
            ST.with(|st| st.borrow_mut().done = Some(None));
            break;
        }
        let _ = TranslateMessage(&msg);
        DispatchMessageW(&msg);
    }
    let picked = ST.with(|st| { let mut st = st.borrow_mut(); st.rt = None; st.done.take().flatten() });
    let _ = ReleaseCapture();
    let _ = DestroyWindow(hwnd);
    picked
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn layout_and_keys() {
        let items = vec![Item::new(1, 0xE710, "New"), Item::sep(), Item { enabled: false, ..Item::new(2, 0, "Paste") }, Item::new(3, 0, "Refresh")];
        let (rows, h) = layout(&items);
        assert_eq!(rows[0], (4.0, 36.0));
        assert_eq!(rows[1], (36.0, 45.0));
        assert_eq!(h, 4.0 + 32.0 + 9.0 + 32.0 + 32.0 + 4.0);
        assert_eq!(step(&items, None, true), Some(0));
        assert_eq!(step(&items, Some(0), true), Some(3)); // skips the separator and the greyed item
        assert_eq!(step(&items, Some(3), true), Some(0)); // wraps
        assert_eq!(step(&items, Some(0), false), Some(3));
    }
}
