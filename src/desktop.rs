//! Desktop icons for when shellbits is the shell (Explorer draws them today). Same items Explorer
//! shows (the desktop namespace: your files + public desktop + Recycle Bin and any icons enabled in
//! "Desktop icon settings"), medium 48px icons on Explorer's 100% grid (76 x 86 cells, column-major),
//! white 12px labels with a soft shadow, Windows' own context menus, Delete to the Recycle Bin.
//! Drawn into a per-pixel-alpha layered window that sits above the wallpaper.

use std::cell::RefCell;
use std::ffi::c_void;
use std::sync::atomic::{AtomicIsize, Ordering::Relaxed};

use windows::core::{w, HSTRING, PCWSTR, PWSTR};
use windows::Win32::UI::Controls::WM_MOUSELEAVE;
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Direct2D::Common::*;
use windows::Win32::Graphics::Direct2D::*;
use windows::Win32::Graphics::DirectWrite::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::Graphics::Imaging::*;
use windows::Win32::System::Com::*;
use windows::Win32::System::Registry::*;
use windows::Win32::UI::Shell::Common::*;
use windows::Win32::UI::Shell::*;
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::flyout::{rect, utf16};

pub static DESK: AtomicIsize = AtomicIsize::new(0);
const WM_DESK_REFRESH: u32 = WM_APP + 90;

pub const CELL_W: f32 = 76.0;
pub const CELL_H: f32 = 86.0;
const ICON: f32 = 48.0;
const MARGIN: f32 = 2.0;
const RECYCLE: &str = "::{645FF040-5081-101B-9F08-08002B27D9AA}";

#[derive(Clone)]
struct Item {
    name: String,
    parse: String, // full path, or ::{GUID} for shell items like Recycle Bin
}

#[derive(Default)]
struct State {
    items: Vec<Item>,
    icons: Vec<Option<Vec<u8>>>,
    sel: Vec<usize>,
    hover: Option<usize>,
    size: (i32, i32),
    scale: f32, // the main screen's scale: layout is in 100% units, drawn at this scale
    cells: Vec<(usize, usize)>, // each item's grid cell (column, row)
    press: Option<(f32, f32, Option<usize>)>, // mouse down: where (100% units) and on which item
    drag: Option<(f32, f32)>, // icons being dragged: offset from where they were pressed
    band: Option<(f32, f32, f32, f32)>, // selection rectangle being drawn (x0, y0, x1, y1)
}

thread_local! {
    static ST: RefCell<State> = RefCell::new(State::default());
}

/// Grid cell of the i-th item: column-major, top to bottom then left to right (Explorer's auto-arrange).
pub fn cell(i: usize, screen_h: f32) -> (f32, f32) {
    let rows = rows_for(screen_h);
    (MARGIN + (i / rows) as f32 * CELL_W, MARGIN + (i % rows) as f32 * CELL_H)
}

fn rows_for(screen_h: f32) -> usize {
    ((screen_h - MARGIN) / CELL_H).floor().max(1.0) as usize
}

/// Top-left of a grid cell (100% units).
pub fn cell_xy(c: (usize, usize)) -> (f32, f32) {
    (MARGIN + c.0 as f32 * CELL_W, MARGIN + c.1 as f32 * CELL_H)
}

/// The grid cell under a point (100% units), clamped to the screen's grid.
pub fn cell_at(x: f32, y: f32, rows: usize, cols: usize) -> (usize, usize) {
    let c = ((x - MARGIN) / CELL_W).floor().max(0.0) as usize;
    let r = ((y - MARGIN) / CELL_H).floor().max(0.0) as usize;
    (c.min(cols.saturating_sub(1)), r.min(rows.saturating_sub(1)))
}

/// Where every icon goes: icons you placed keep their cell (if it is on screen and free), the rest fill
/// the free cells column by column, like Explorer with "Align icons to grid" on and "Auto arrange" off.
pub fn place(keys: &[String], saved: &std::collections::HashMap<String, (usize, usize)>, rows: usize, cols: usize) -> Vec<(usize, usize)> {
    let mut taken = std::collections::HashSet::new();
    let mut out: Vec<Option<(usize, usize)>> = keys.iter().map(|k| {
        saved.get(k).copied().filter(|c| c.0 < cols && c.1 < rows && taken.insert(*c))
    }).collect();
    let mut next = 0usize;
    for o in out.iter_mut().filter(|o| o.is_none()) {
        while taken.contains(&(next / rows, next % rows)) {
            next += 1;
        }
        let c = (next / rows, next % rows);
        taken.insert(c);
        *o = Some(c);
    }
    out.into_iter().map(|o| o.unwrap()).collect()
}

/// Move the dragged icons by a whole number of cells; one that would land on another icon or off the
/// grid takes the nearest free cell (column-major from there). Returns the new cells.
pub fn moved(cells: &[(usize, usize)], sel: &[usize], dc: i64, dr: i64, rows: usize, cols: usize) -> Vec<(usize, usize)> {
    let mut out = cells.to_vec();
    let mut taken: std::collections::HashSet<(usize, usize)> = cells.iter().enumerate().filter(|(i, _)| !sel.contains(i)).map(|(_, c)| *c).collect();
    for &i in sel {
        let Some(c) = cells.get(i) else { continue };
        let want = ((c.0 as i64 + dc).clamp(0, cols as i64 - 1) as usize, (c.1 as i64 + dr).clamp(0, rows as i64 - 1) as usize);
        let mut k = want.0 * rows + want.1;
        while taken.contains(&(k / rows % cols.max(1), k % rows)) {
            k += 1;
        }
        let c = (k / rows % cols.max(1), k % rows);
        taken.insert(c);
        out[i] = c;
    }
    out
}

pub fn hit_cells(cells: &[(usize, usize)], x: f32, y: f32) -> Option<usize> {
    cells.iter().position(|c| {
        let (cx, cy) = cell_xy(*c);
        x >= cx && x < cx + CELL_W && y >= cy && y < cy + CELL_H
    })
}

fn positions_path() -> std::path::PathBuf {
    if let Some(d) = std::env::var_os("SHELLBITS_DESK_DIR") {
        return std::path::PathBuf::from(d).with_extension("positions.txt"); // tests keep their own
    }
    std::path::PathBuf::from(std::env::var("LOCALAPPDATA").unwrap_or_default()).join("shellbits").join("desktop-positions.txt")
}

/// Saved icon cells: one line per icon, "column row path".
fn load_positions() -> std::collections::HashMap<String, (usize, usize)> {
    std::fs::read_to_string(positions_path()).unwrap_or_default().lines().filter_map(|l| {
        let mut it = l.splitn(3, ' ');
        Some((it.nth(2)?.to_string(), (l.split(' ').next()?.parse().ok()?, l.split(' ').nth(1)?.parse().ok()?)))
    }).collect()
}

fn save_positions(items: &[Item], cells: &[(usize, usize)]) {
    let text: String = items.iter().zip(cells).map(|(it, c)| format!("{} {} {}\r\n", c.0, c.1, it.parse)).collect();
    let _ = std::fs::create_dir_all(positions_path().parent().unwrap());
    let _ = std::fs::write(positions_path(), text);
}

/// The grid's size on this screen (100% units).
fn grid(st: &State) -> (usize, usize) {
    let sc = if st.scale > 0.0 { st.scale } else { 1.0 };
    let (w, h) = (st.size.0 as f32 / sc, st.size.1 as f32 / sc);
    (rows_for(h), (((w - MARGIN) / CELL_W).floor().max(1.0)) as usize)
}

/// Explorer's "Desktop icon settings": a ::{GUID} item shows when its HideDesktopIcons value is 0.
/// Recycle Bin is on unless hidden; everything else (This PC, Network...) is off unless enabled.
fn shown(parse: &str) -> bool {
    let Some(guid) = parse.strip_prefix("::") else { return true };
    let mut v = 0u32;
    let mut size = 4u32;
    let set = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            w!("Software\\Microsoft\\Windows\\CurrentVersion\\Explorer\\HideDesktopIcons\\NewStartPanel"),
            &HSTRING::from(guid),
            RRF_RT_REG_DWORD,
            None,
            Some(&mut v as *mut _ as *mut c_void),
            Some(&mut size),
        )
        .is_ok()
    };
    if set { v == 0 } else { parse.eq_ignore_ascii_case(RECYCLE) }
}

fn hide_all() -> bool {
    if std::env::var_os("SHELLBITS_SHOW_ICONS").is_some() {
        return false; // renders only: show them even when Windows has desktop icons turned off
    }
    let mut v = 0u32;
    let mut size = 4u32;
    unsafe {
        RegGetValueW(HKEY_CURRENT_USER, w!("Software\\Microsoft\\Windows\\CurrentVersion\\Explorer\\Advanced"), w!("HideIcons"), RRF_RT_REG_DWORD, None, Some(&mut v as *mut _ as *mut c_void), Some(&mut size)).is_ok() && v == 1
    }
}

/// The desktop namespace, the way Explorer lists it (shell items first, then by name).
unsafe fn enumerate() -> Vec<Item> {
    let mut out = Vec::new();
    // tests: SHELLBITS_DESK_DIR shows that folder instead of the real desktop, so a test can drag, drop
    // and delete without ever touching the user's files
    if let Some(dir) = std::env::var_os("SHELLBITS_DESK_DIR") {
        out = std::fs::read_dir(&dir).into_iter().flatten().flatten().map(|e| Item { name: e.file_name().to_string_lossy().into(), parse: e.path().to_string_lossy().into() }).collect();
        sort(&mut out);
        return out;
    }
    if hide_all() && std::env::var_os("SHELLBITS_SHOW_ICONS").is_none() {
        return out;
    }
    let Ok(desk) = SHGetDesktopFolder() else { return out };
    let mut en = None;
    if desk.EnumObjects(HWND::default(), (SHCONTF_FOLDERS.0 | SHCONTF_NONFOLDERS.0) as u32, &mut en).is_err() {
        return out;
    }
    let Some(en) = en else { return out };
    loop {
        let mut pidl = [std::ptr::null_mut(); 1];
        let mut got = 0;
        if en.Next(&mut pidl, Some(&mut got)).is_err() || got == 0 {
            break;
        }
        let name = |flags: SHGDNF| -> String {
            let mut sr = STRRET::default();
            if desk.GetDisplayNameOf(pidl[0], flags, &mut sr).is_ok() {
                let mut p = PWSTR::null();
                if StrRetToStrW(&mut sr, Some(pidl[0]), &mut p).is_ok() {
                    let s = p.to_string().unwrap_or_default();
                    CoTaskMemFree(Some(p.0 as *const c_void));
                    return s;
                }
            }
            String::new()
        };
        let it = Item { name: name(SHGDN_NORMAL), parse: name(SHGDN_FORPARSING) };
        CoTaskMemFree(Some(pidl[0] as *const c_void));
        if !it.name.is_empty() && shown(&it.parse) {
            out.push(it);
        }
    }
    sort(&mut out);
    out
}

fn sort(v: &mut [Item]) {
    v.sort_by(|a, b| b.parse.starts_with("::").cmp(&a.parse.starts_with("::")).then(a.name.to_lowercase().cmp(&b.name.to_lowercase())));
}

unsafe fn load_icons(items: &[Item]) -> Vec<Option<Vec<u8>>> {
    let px = (ICON * crate::flyout::primary_scale()).round() as u32;
    load_icons_at(items, px)
}
unsafe fn load_icons_at(items: &[Item], px: u32) -> Vec<Option<Vec<u8>>> {
    let wic: Option<IWICImagingFactory> = CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER).ok();
    items.iter().map(|it| wic.as_ref().and_then(|w| crate::launcher::icon_pixels(w, &it.parse, px).ok())).collect()
}

// ======================= drawing =======================

unsafe fn render(st: &State, w: i32, h: i32, opaque_bg: bool) -> windows::core::Result<(HBITMAP, *mut c_void)> {
    let bi = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER { biSize: size_of::<BITMAPINFOHEADER>() as u32, biWidth: w, biHeight: -h, biPlanes: 1, biBitCount: 32, ..Default::default() },
        ..Default::default()
    };
    let mut bits = std::ptr::null_mut();
    let dib = CreateDIBSection(None, &bi, DIB_RGB_COLORS, &mut bits, None, 0)?;
    let dc = CreateCompatibleDC(None);
    let old = SelectObject(dc, dib.into());
    let f: ID2D1Factory = D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None)?;
    let props = D2D1_RENDER_TARGET_PROPERTIES {
        pixelFormat: D2D1_PIXEL_FORMAT { format: DXGI_FORMAT_B8G8R8A8_UNORM, alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED }, r#type: crate::flyout::rt_type(),
        ..Default::default()
    };
    let rt = f.CreateDCRenderTarget(&props)?;
    crate::flyout::crisp_text(&rt);
    rt.SetTextAntialiasMode(D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE);
    let dw: IDWriteFactory = DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED)?;
    let fmt = dw.CreateTextFormat(w!("Segoe UI"), None, DWRITE_FONT_WEIGHT_NORMAL, DWRITE_FONT_STYLE_NORMAL, DWRITE_FONT_STRETCH_NORMAL, 12.0, w!("en-us"))?;
    fmt.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_CENTER)?;
    fmt.SetWordWrapping(DWRITE_WORD_WRAPPING_EMERGENCY_BREAK)?;
    let trim = DWRITE_TRIMMING { granularity: DWRITE_TRIMMING_GRANULARITY_CHARACTER, ..Default::default() };
    fmt.SetTrimming(&trim, &dw.CreateEllipsisTrimmingSign(&fmt)?)?;
    rt.BindDC(dc, &RECT { left: 0, top: 0, right: w, bottom: h })?;
    // laid out in 100% units and drawn at the screen's scale, like Explorer's desktop
    let sc = if st.scale > 0.0 { st.scale } else { 1.0 };
    rt.SetDpi(96.0 * sc, 96.0 * sc);
    let (w, h) = ((w as f32 / sc) as i32, (h as f32 / sc) as i32);
    rt.BeginDraw();
    rt.Clear(Some(&D2D1_COLOR_F { r: 0.0, g: 0.0, b: 0.0, a: if opaque_bg { 1.0 } else { 0.0 } }));
    if opaque_bg {
        // stand-in for the wallpaper in snapshots
        let stops = [D2D1_GRADIENT_STOP { position: 0.0, color: crate::quick::rgb(0x1E3A5F) }, D2D1_GRADIENT_STOP { position: 1.0, color: crate::quick::rgb(0x5B2A4E) }];
        let coll = rt.CreateGradientStopCollection(&stops, D2D1_GAMMA_2_2, D2D1_EXTEND_MODE_CLAMP)?;
        let g = rt.CreateLinearGradientBrush(&D2D1_LINEAR_GRADIENT_BRUSH_PROPERTIES { startPoint: windows_numerics::Vector2 { X: 0.0, Y: 0.0 }, endPoint: windows_numerics::Vector2 { X: w as f32, Y: h as f32 } }, None, &coll)?;
        rt.FillRectangle(&rect(0.0, 0.0, w as f32, h as f32), &g);
    }
    let white = rt.CreateSolidColorBrush(&crate::quick::rgb(0xFFFFFF), None)?;
    let shadow = rt.CreateSolidColorBrush(&D2D1_COLOR_F { r: 0.0, g: 0.0, b: 0.0, a: 0.75 }, None)?;
    let selb = rt.CreateSolidColorBrush(&D2D1_COLOR_F { r: 1.0, g: 1.0, b: 1.0, a: 0.22 }, None)?;
    let hovb = rt.CreateSolidColorBrush(&D2D1_COLOR_F { r: 1.0, g: 1.0, b: 1.0, a: 0.12 }, None)?;
    let edge = rt.CreateSolidColorBrush(&D2D1_COLOR_F { r: 1.0, g: 1.0, b: 1.0, a: 0.35 }, None)?;
    let bp = D2D1_BITMAP_PROPERTIES {
        pixelFormat: D2D1_PIXEL_FORMAT { format: DXGI_FORMAT_B8G8R8A8_UNORM, alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED },
        dpiX: 96.0,
        dpiY: 96.0,
    };
    for (i, it) in st.items.iter().enumerate() {
        let (cx, cy) = st.cells.get(i).map(|c| cell_xy(*c)).unwrap_or_else(|| cell(i, h as f32));
        let sel = st.sel.contains(&i);
        let r = rect(cx + 1.0, cy + 1.0, cx + CELL_W - 1.0, cy + CELL_H - 1.0);
        if sel || st.hover == Some(i) {
            rt.FillRectangle(&r, if sel { &selb } else { &hovb });
            if sel {
                rt.DrawRectangle(&rect(r.left + 0.5, r.top + 0.5, r.right - 0.5, r.bottom - 0.5), &edge, 1.0, None);
            }
        }
        if let Some(Some(px)) = st.icons.get(i) {
            let _ = &bp;
            if let Some(b) = crate::flyout::icon_bitmap(&rt, px) {
                crate::flyout::draw_icon(&rt, &b, cx + (CELL_W - ICON) / 2.0, cy + 2.0, ICON);
            }
        }
        // two lines max unless selected, white with a soft dark shadow like Explorer's desktop
        let lines = if sel { 5.0 } else { 2.0 };
        let tr = rect(cx + 2.0, cy + ICON + 5.0, cx + CELL_W - 2.0, cy + ICON + 5.0 + 16.0 * lines);
        let text = utf16(&it.name);
        for (dx, dy) in [(1.0, 1.0), (0.0, 1.0), (1.0, 0.0)] {
            rt.DrawText(&text, &fmt, &rect(tr.left + dx, tr.top + dy, tr.right + dx, tr.bottom + dy), &shadow, D2D1_DRAW_TEXT_OPTIONS_CLIP, DWRITE_MEASURING_MODE_NATURAL);
        }
        rt.DrawText(&text, &fmt, &tr, &white, D2D1_DRAW_TEXT_OPTIONS_CLIP, DWRITE_MEASURING_MODE_NATURAL);
    }
    // dragged icons follow the pointer, see-through, like Explorer's drag image
    if let Some((dx, dy)) = st.drag {
        for &i in &st.sel {
            let (Some(c), Some(Some(px))) = (st.cells.get(i), st.icons.get(i)) else { continue };
            let (cx, cy) = cell_xy(*c);
            if let Some(b) = crate::flyout::icon_bitmap(&rt, px) {
                rt.DrawBitmap(&b, Some(&rect(cx + dx + (CELL_W - ICON) / 2.0, cy + dy + 2.0, cx + dx + (CELL_W + ICON) / 2.0, cy + dy + 2.0 + ICON)), 0.6, D2D1_BITMAP_INTERPOLATION_MODE_NEAREST_NEIGHBOR, None);
            }
        }
    }
    // the selection rectangle: Windows' translucent accent box with a solid edge
    if let Some((x0, y0, x1, y1)) = st.band {
        let r = rect(x0.min(x1), y0.min(y1), x0.max(x1), y0.max(y1));
        rt.FillRectangle(&r, &rt.CreateSolidColorBrush(&D2D1_COLOR_F { r: 0.0, g: 0.47, b: 0.84, a: 0.35 }, None)?);
        rt.DrawRectangle(&rect(r.left + 0.5, r.top + 0.5, r.right - 0.5, r.bottom - 0.5), &rt.CreateSolidColorBrush(&D2D1_COLOR_F { r: 0.0, g: 0.47, b: 0.84, a: 1.0 }, None)?, 1.0, None);
    }
    rt.EndDraw(None, None)?;
    let _ = GdiFlush();
    SelectObject(dc, old);
    let _ = DeleteDC(dc);
    Ok((dib, bits))
}

/// Push the rendered icons to the layered window (per-pixel alpha over the wallpaper).
unsafe fn present(hwnd: HWND) {
    ST.with(|s| {
        let st = s.borrow();
        let (w, h) = st.size;
        if w == 0 {
            return;
        }
        if let Ok((dib, _)) = render(&st, w, h, false) {
            let src = CreateCompatibleDC(None);
            let old = SelectObject(src, dib.into());
            let blend = BLENDFUNCTION { BlendOp: AC_SRC_OVER as u8, SourceConstantAlpha: 255, AlphaFormat: AC_SRC_ALPHA as u8, ..Default::default() };
            let size = SIZE { cx: w, cy: h };
            let zero = POINT::default();
            let _ = UpdateLayeredWindow(hwnd, None, None, Some(&size), Some(src), Some(&zero), COLORREF(0), Some(&blend), ULW_ALPHA);
            SelectObject(src, old);
            let _ = DeleteDC(src);
            let _ = DeleteObject(dib.into());
        }
    });
}

/// The screen changed: cover the main screen again at its new size and scale, icons remade.
pub unsafe fn relayout() {
    let hwnd = HWND(DESK.load(Relaxed) as *mut c_void);
    if hwnd.is_invalid() {
        return;
    }
    let (w, h) = (GetSystemMetrics(SM_CXSCREEN), GetSystemMetrics(SM_CYSCREEN));
    let _ = SetWindowPos(hwnd, None, 0, 0, w, h, SWP_NOZORDER | SWP_NOACTIVATE);
    ST.with(|s| { if let Ok(mut st) = s.try_borrow_mut() { st.size = (w, h); st.scale = crate::flyout::primary_scale(); } });
    reload(hwnd);
}

static ICON_RETRIES: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
const T_ICON_RETRY: usize = 77;

unsafe fn reload(hwnd: HWND) {
    let items = enumerate();
    let icons = load_icons(&items);
    // just after sign-in the shell's icon service may not answer yet: try the missing ones again in 3 s (up to 10 times)
    if icons.iter().any(|i| i.is_none()) && ICON_RETRIES.fetch_add(1, Relaxed) < 10 {
        SetTimer(Some(hwnd), T_ICON_RETRY, 3000, None);
    }
    ST.with(|s| {
        let mut st = s.borrow_mut();
        // keep the selection by path across a refresh (a rename or new file must not drop it)
        let picked: Vec<String> = st.sel.iter().filter_map(|&i| st.items.get(i).map(|it| it.parse.clone())).collect();
        let (rows, cols) = grid(&st);
        let keys: Vec<String> = items.iter().map(|it| it.parse.clone()).collect();
        st.cells = place(&keys, &load_positions(), rows, cols);
        st.sel = keys.iter().enumerate().filter(|(_, k)| picked.contains(k)).map(|(i, _)| i).collect();
        st.items = items;
        st.icons = icons;
    });
    present(hwnd);
}

// ======================= actions =======================

unsafe fn open(it: &Item) {
    // folders open in the Rust File Explorer
    if !it.parse.starts_with("::") && std::path::Path::new(&it.parse).is_dir() {
        crate::files::request(&it.parse);
        return;
    }
    // things the shell has its own Rust app for (pictures, Calculator ...) open there
    if !it.parse.starts_with("::") && crate::launcher::open_rust(&it.parse) {
        return;
    }
    let (file, args) = if it.parse.starts_with("::") { (String::from("explorer.exe"), format!("shell:{}", it.parse)) } else { (it.parse.clone(), String::new()) };
    crate::launcher::start_front(&file, &args, "open");
}

/// Windows' own context menu for the selected items, or for the desktop background when none.
unsafe fn context_menu(hwnd: HWND, items: &[Item], pt: POINT) {
    let Ok(desk) = SHGetDesktopFolder() else { return };
    let menu: Option<IContextMenu> = if items.is_empty() {
        desk.CreateViewObject(hwnd).ok()
    } else {
        let pidls: Vec<*mut windows::Win32::UI::Shell::Common::ITEMIDLIST> = items
            .iter()
            .filter_map(|it| {
                let mut p = std::ptr::null_mut();
                desk.ParseDisplayName(hwnd, None, &HSTRING::from(it.parse.as_str()), None, &mut p, std::ptr::null_mut()).ok().map(|_| p)
            })
            .collect();
        let consts: Vec<*const windows::Win32::UI::Shell::Common::ITEMIDLIST> = pidls.iter().map(|p| *p as *const _).collect();
        let r = desk.GetUIObjectOf(hwnd, &consts, None).ok();
        for p in pidls {
            CoTaskMemFree(Some(p as *const c_void));
        }
        r
    };
    let Some(cm) = menu else { return };
    let Ok(m) = CreatePopupMenu() else { return };
    if cm.QueryContextMenu(m, 0, 1, 0x7FFF, CMF_NORMAL | if items.is_empty() { CMF_NODEFAULT } else { CMF_EXPLORE }).is_ok() {
        crate::flyout::force_foreground(hwnd);
        let cmd = crate::menu::track(m, hwnd, pt.x, pt.y, Some(&|sub| unsafe { crate::menu::shell_sub(&cm, sub) })) as i32;
        // the background menu's Display settings / Personalize open the Rust Settings pages
        let mut label = [0u16; 128];
        let n = if cmd > 0 { GetMenuStringW(m, cmd as u32, Some(&mut label), MF_BYCOMMAND) } else { 0 };
        let label = String::from_utf16_lossy(&label[..n.max(0) as usize]).replace('&', "");
        let rust_page = if label.starts_with("Display settings") { Some("ms-settings:display") } else if label.starts_with("Personali") { Some("ms-settings:personalization") } else { None };
        if let Some(page) = rust_page.filter(|_| items.is_empty()) {
            crate::launcher::open_rust(page);
        } else if cmd > 0 {
            let ici = CMINVOKECOMMANDINFOEX {
                cbSize: size_of::<CMINVOKECOMMANDINFOEX>() as u32,
                fMask: 0x4000 | CMIC_MASK_PTINVOKE, // CMIC_MASK_UNICODE
                hwnd,
                lpVerb: windows::core::PCSTR((cmd - 1) as usize as *const u8),
                lpVerbW: PCWSTR((cmd - 1) as usize as *const u16),
                nShow: SW_SHOWNORMAL.0,
                ptInvoke: pt,
                ..Default::default()
            };
            let _ = cm.InvokeCommand(&ici as *const _ as *const CMINVOKECOMMANDINFO);
        }
    }
    let _ = DestroyMenu(m);
    let _ = PostMessageW(Some(hwnd), WM_DESK_REFRESH, WPARAM(0), LPARAM(0));
}

// ---- rename in place (F2) ----
static RENAME_OF: std::sync::Mutex<String> = std::sync::Mutex::new(String::new());
static RENAME_PROC: AtomicIsize = AtomicIsize::new(0);

/// A text box over the icon's name. The desktop is a layered window, which cannot show child
/// controls, so the box is its own small popup window placed over the label.
unsafe fn rename_box(hwnd: HWND, k: usize) {
    let Some((name, path, cx, cy, sc)) = ST.with(|s| { let st = s.borrow(); let sc = if st.scale > 0.0 { st.scale } else { 1.0 }; st.items.get(k).map(|it| { let (x, y) = st.cells.get(k).map(|c| cell_xy(*c)).unwrap_or_default(); (it.name.clone(), it.parse.clone(), x, y, sc) }) }) else { return };
    if path.starts_with("::") { return; } // This PC, Recycle Bin: not renamed here
    *RENAME_OF.lock().unwrap() = path;
    let (x, y, w, h) = (((cx - 6.0) * sc) as i32, ((cy + ICON + 4.0) * sc) as i32, ((CELL_W + 12.0) * sc) as i32, (22.0 * sc) as i32);
    let Ok(e) = CreateWindowExW(WS_EX_TOOLWINDOW | WS_EX_TOPMOST, w!("EDIT"), &HSTRING::from(name.as_str()), WS_POPUP | WS_BORDER | WS_VISIBLE | WINDOW_STYLE((ES_AUTOHSCROLL | ES_CENTER) as u32), x, y, w, h, Some(hwnd), None, None, None) else { return };
    let font = CreateFontW(-(12.0 * sc) as i32, 0, 0, 0, 400, 0, 0, 0, DEFAULT_CHARSET, OUT_DEFAULT_PRECIS, CLIP_DEFAULT_PRECIS, CLEARTYPE_QUALITY, 0, w!("Segoe UI"));
    SendMessageW(e, WM_SETFONT, Some(WPARAM(font.0 as usize)), Some(LPARAM(1)));
    // the name without its extension is selected, as Explorer does
    let stem = std::path::Path::new(&name).file_stem().map(|s| s.to_string_lossy().encode_utf16().count()).unwrap_or(0);
    SendMessageW(e, windows::Win32::UI::Controls::EM_SETSEL, Some(WPARAM(0)), Some(LPARAM(stem as isize)));
    RENAME_PROC.store(SetWindowLongPtrW(e, GWLP_WNDPROC, rename_proc as *const () as usize as isize), Relaxed);
    crate::flyout::force_foreground(e);
    let _ = SetFocus(Some(e));
}

unsafe extern "system" fn rename_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let finish = |save: bool| {
        if save {
            let len = GetWindowTextLengthW(hwnd) as usize;
            let mut buf = vec![0u16; len + 1];
            let n = GetWindowTextW(hwnd, &mut buf) as usize;
            let new = String::from_utf16_lossy(&buf[..n]).trim().to_string();
            let old = RENAME_OF.lock().unwrap().clone();
            if !new.is_empty() && !new.contains(['\\', '/', ':', '*', '?', '"', '<', '>', '|']) {
                // the shell's own rename: undoable, and it asks about clashes itself
                if let (Ok(op), Ok(item)) = (CoCreateInstance::<_, IFileOperation>(&FileOperation, None, CLSCTX_ALL), SHCreateItemFromParsingName::<_, _, IShellItem>(&HSTRING::from(old.as_str()), None)) {
                    let _ = op.RenameItem(&item, &HSTRING::from(new.as_str()), None);
                    let _ = op.PerformOperations();
                }
            }
        }
        let desk = GetWindow(hwnd, GW_OWNER).unwrap_or_default();
        let _ = DestroyWindow(hwnd);
        let _ = PostMessageW(Some(desk), WM_DESK_REFRESH, WPARAM(0), LPARAM(0));
    };
    match msg {
        WM_KEYDOWN if wp.0 == 0x0D => { finish(true); return LRESULT(0); }
        WM_KEYDOWN if wp.0 == 0x1B => { finish(false); return LRESULT(0); }
        WM_CHAR if wp.0 == 13 || wp.0 == 27 => return LRESULT(0),
        WM_KILLFOCUS => { finish(true); return LRESULT(0); }
        _ => {}
    }
    let prev: WNDPROC = std::mem::transmute(RENAME_PROC.load(Relaxed));
    CallWindowProcW(prev, hwnd, msg, wp, lp)
}

/// Delete key: send the selection to the Recycle Bin (undoable, with Windows' own progress UI).
unsafe fn recycle(hwnd: HWND, items: &[Item]) {
    let Ok(op) = CoCreateInstance::<_, IFileOperation>(&FileOperation, None, CLSCTX_ALL) else { return };
    let _ = op.SetOwnerWindow(hwnd);
    let _ = op.SetOperationFlags(FOF_ALLOWUNDO | FOFX_RECYCLEONDELETE);
    for it in items.iter().filter(|i| !i.parse.starts_with("::")) {
        if let Ok(si) = SHCreateItemFromParsingName::<_, _, IShellItem>(&HSTRING::from(it.parse.as_str()), None) {
            let _ = op.DeleteItem(&si, None);
        }
    }
    let _ = op.PerformOperations();
}

/// Icons dropped on a folder (moved; Ctrl copies) or on the Recycle Bin (deleted, undoable).
unsafe fn drop_into(hwnd: HWND, dest: &Item, files: &[Item], copy: bool) {
    if dest.parse.eq_ignore_ascii_case(RECYCLE) {
        recycle(hwnd, files);
        return;
    }
    let Ok(op) = CoCreateInstance::<_, IFileOperation>(&FileOperation, None, CLSCTX_ALL) else { return };
    let _ = op.SetOwnerWindow(hwnd);
    let _ = op.SetOperationFlags(FOF_ALLOWUNDO);
    let Ok(to) = SHCreateItemFromParsingName::<_, _, IShellItem>(&HSTRING::from(dest.parse.as_str()), None) else { return };
    for f in files.iter().filter(|f| !f.parse.starts_with("::")) {
        if let Ok(si) = SHCreateItemFromParsingName::<_, _, IShellItem>(&HSTRING::from(f.parse.as_str()), None) {
            let _ = if copy { op.CopyItem(&si, &to, None, None) } else { op.MoveItem(&si, &to, None, None) };
        }
    }
    let _ = op.PerformOperations();
}

/// Refresh when anything changes on either desktop folder.
fn watch(hwnd: HWND) {
    let h = hwnd.0 as isize;
    std::thread::spawn(move || unsafe {
        use windows::Win32::Storage::FileSystem::*;
        use windows::Win32::System::Threading::WaitForMultipleObjects;
        let test_dir = std::env::var("SHELLBITS_DESK_DIR").ok();
        let dirs: Vec<String> = if let Some(d) = test_dir { vec![d] } else { [&FOLDERID_Desktop, &FOLDERID_PublicDesktop]
            .iter()
            .filter_map(|id| SHGetKnownFolderPath(*id, KF_FLAG_DEFAULT, None).ok().map(|p| { let s = p.to_string().unwrap_or_default(); CoTaskMemFree(Some(p.0 as *const c_void)); s }))
            .collect() };
        let flags = FILE_NOTIFY_CHANGE_FILE_NAME | FILE_NOTIFY_CHANGE_DIR_NAME | FILE_NOTIFY_CHANGE_ATTRIBUTES;
        let handles: Vec<HANDLE> = dirs.iter().filter_map(|d| FindFirstChangeNotificationW(&HSTRING::from(d.as_str()), false, flags).ok()).collect();
        if handles.is_empty() {
            return;
        }
        loop {
            let r = WaitForMultipleObjects(&handles, false, u32::MAX);
            let i = r.0 as usize;
            if i >= handles.len() {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(250)); // a burst of changes -> one refresh
            let _ = PostMessageW(Some(HWND(h as *mut c_void)), WM_DESK_REFRESH, WPARAM(0), LPARAM(0));
            let _ = FindNextChangeNotification(handles[i]);
        }
    });
}

// ======================= window =======================

pub unsafe extern "system" fn proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let xy = |lp: LPARAM| ((lp.0 & 0xFFFF) as i16 as f32, ((lp.0 >> 16) & 0xFFFF) as i16 as f32);
    // the point in 100% units
    let dip = |lp: LPARAM| ST.with(|s| { let st = s.borrow(); let (x, y) = xy(lp); let sc = if st.scale > 0.0 { st.scale } else { 1.0 }; (x / sc, y / sc) });
    let at = |lp: LPARAM| { let (x, y) = dip(lp); ST.with(|s| hit_cells(&s.borrow().cells, x, y)) };
    match msg {
        WM_DESK_REFRESH => reload(hwnd),
        WM_TIMER if wp.0 == T_ICON_RETRY => {
            let _ = KillTimer(Some(hwnd), T_ICON_RETRY);
            reload(hwnd);
        }
        WM_LBUTTONDOWN => {
            let i = at(lp);
            let (x, y) = dip(lp);
            let ctrl = (wp.0 & 0x8) != 0; // MK_CONTROL
            ST.with(|s| {
                let mut st = s.borrow_mut();
                match (i, ctrl) {
                    (Some(i), true) => {
                        if let Some(p) = st.sel.iter().position(|&x| x == i) { st.sel.remove(p); } else { st.sel.push(i); }
                    }
                    // pressing on an icon that is already selected keeps the selection, so all of them drag
                    (Some(i), false) => if !st.sel.contains(&i) { st.sel = vec![i] },
                    (None, true) => {}
                    (None, false) => st.sel.clear(),
                }
                st.press = Some((x, y, i));
            });
            let _ = SetFocus(Some(hwnd));
            let _ = windows::Win32::UI::Input::KeyboardAndMouse::SetCapture(hwnd);
            present(hwnd);
        }
        WM_LBUTTONUP => {
            let _ = windows::Win32::UI::Input::KeyboardAndMouse::ReleaseCapture();
            let (x, y) = dip(lp);
            let target = at(lp);
            let ctrl = (wp.0 & 0x8) != 0;
            // what the drag ended on: another icon (a folder or the Recycle Bin takes the files), or a place
            let drop = ST.with(|s| {
                let mut st = s.borrow_mut();
                let press = st.press.take();
                st.band = None;
                let Some((px, py, Some(pi))) = press else { return None };
                if st.drag.take().is_none() {
                    // a plain click on a selected icon: just that one
                    if !ctrl && st.sel.len() > 1 { st.sel = vec![pi]; }
                    return None;
                }
                let into = target.filter(|t| !st.sel.contains(t)).and_then(|t| st.items.get(t).cloned());
                if let Some(dest) = into.filter(|d| d.parse.eq_ignore_ascii_case(RECYCLE) || std::path::Path::new(&d.parse).is_dir()) {
                    let files: Vec<Item> = st.sel.iter().filter_map(|&k| st.items.get(k).cloned()).collect();
                    return Some((dest, files, ctrl));
                }
                let (rows, cols) = grid(&st);
                let (dc, dr) = (((x - px) / CELL_W).round() as i64, ((y - py) / CELL_H).round() as i64);
                let sel = st.sel.clone();
                st.cells = moved(&st.cells, &sel, dc, dr, rows, cols);
                save_positions(&st.items, &st.cells);
                None
            });
            if let Some((dest, files, copy)) = drop {
                drop_into(hwnd, &dest, &files, copy);
            }
            present(hwnd);
        }
        WM_LBUTTONDBLCLK => {
            if let Some(i) = at(lp) {
                if let Some(it) = ST.with(|s| s.borrow().items.get(i).cloned()) {
                    open(&it);
                }
            }
        }
        WM_RBUTTONUP => {
            let i = at(lp);
            let items = ST.with(|s| {
                let mut st = s.borrow_mut();
                match i {
                    Some(i) if !st.sel.contains(&i) => st.sel = vec![i],
                    None => st.sel.clear(),
                    _ => {}
                }
                st.sel.iter().filter_map(|&k| st.items.get(k).cloned()).collect::<Vec<_>>()
            });
            present(hwnd);
            let mut pt = POINT::default();
            let _ = GetCursorPos(&mut pt);
            context_menu(hwnd, &items, pt);
        }
        WM_KEYDOWN => {
            let items = ST.with(|s| { let st = s.borrow(); st.sel.iter().filter_map(|&k| st.items.get(k).cloned()).collect::<Vec<_>>() });
            match wp.0 as u16 {
                0x2E => recycle(hwnd, &items), // Delete
                0x41 if windows::Win32::UI::Input::KeyboardAndMouse::GetKeyState(0x11) < 0 => { // Ctrl+A
                    ST.with(|s| { let mut st = s.borrow_mut(); st.sel = (0..st.items.len()).collect(); });
                    present(hwnd);
                }
                0x25..=0x28 => { // arrows: the next icon on the grid in that direction
                    ST.with(|s| {
                        let mut st = s.borrow_mut();
                        let cur = st.sel.last().copied();
                        let next = match cur {
                            None => (!st.cells.is_empty()).then_some(0),
                            Some(c) => {
                                let at = st.cells[c];
                                let (dc, dr): (i64, i64) = match wp.0 { 0x25 => (-1, 0), 0x26 => (0, -1), 0x27 => (1, 0), _ => (0, 1) };
                                // nearest icon in that direction: same row/column first, then closest
                                st.cells.iter().enumerate().filter(|(i, k)| *i != c && {
                                    let (ex, ey) = (k.0 as i64 - at.0 as i64, k.1 as i64 - at.1 as i64);
                                    if dc != 0 { ex.signum() == dc } else { ey.signum() == dr }
                                }).min_by_key(|(_, k)| {
                                    let (ex, ey) = ((k.0 as i64 - at.0 as i64).abs(), (k.1 as i64 - at.1 as i64).abs());
                                    if dc != 0 { (ey, ex) } else { (ex, ey) }
                                }).map(|(i, _)| i).or(Some(c))
                            }
                        };
                        if let Some(n) = next { st.sel = vec![n]; }
                    });
                    present(hwnd);
                }
                0x0D => items.iter().for_each(|i| open(i)), // Enter
                0x74 => reload(hwnd), // F5
                0x71 => { // F2: rename the selected icon in place
                    let k = ST.with(|s| s.borrow().sel.first().copied());
                    if let Some(k) = k { rename_box(hwnd, k); }
                }
                _ => return DefWindowProcW(hwnd, msg, wp, lp),
            }
        }
        WM_MOUSEMOVE if wp.0 & 0x1 != 0 => {
            // the button is down: dragging icons, or drawing the selection rectangle
            let (x, y) = dip(lp);
            // dragged icons over another window: hand them to Windows' drag and drop, so any app can take
            // them (Explorer does the same: the files travel as the shell's own data object)
            let mut sp = POINT::default();
            let _ = GetCursorPos(&mut sp);
            let over = GetAncestor(WindowFromPoint(sp), GA_ROOT);
            let leaving = !over.is_invalid() && over != hwnd && ST.with(|s| s.borrow().drag.is_some());
            if leaving {
                let paths: Vec<String> = ST.with(|s| {
                    let mut st = s.borrow_mut();
                    st.press = None;
                    st.drag = None;
                    st.sel.iter().filter_map(|&i| st.items.get(i)).filter(|it| !it.parse.starts_with("::")).map(|it| it.parse.clone()).collect()
                });
                let _ = windows::Win32::UI::Input::KeyboardAndMouse::ReleaseCapture();
                present(hwnd);
                if !paths.is_empty() {
                    crate::files::drag_out(hwnd, &paths);
                }
                return LRESULT(0);
            }
            let changed = ST.with(|s| {
                let mut st = s.borrow_mut();
                let Some((px, py, on)) = st.press else { return false };
                let far = (x - px).abs() > 4.0 || (y - py).abs() > 4.0;
                match on {
                    Some(_) if far || st.drag.is_some() => { st.drag = Some((x - px, y - py)); true }
                    None if far || st.band.is_some() => {
                        st.band = Some((px, py, x, y));
                        let (l, r, t, b) = (px.min(x), px.max(x), py.min(y), py.max(y));
                        st.sel = st.cells.iter().enumerate().filter(|(_, c)| {
                            let (cx, cy) = cell_xy(**c);
                            cx + CELL_W > l && cx < r && cy + CELL_H > t && cy < b
                        }).map(|(i, _)| i).collect();
                        true
                    }
                    _ => false,
                }
            });
            if changed { present(hwnd); }
        }
        WM_MOUSEMOVE => {
            let i = at(lp);
            if ST.with(|s| std::mem::replace(&mut s.borrow_mut().hover, i) != i) {
                let mut tme = windows::Win32::UI::Input::KeyboardAndMouse::TRACKMOUSEEVENT { cbSize: 16 + size_of::<HWND>() as u32, dwFlags: windows::Win32::UI::Input::KeyboardAndMouse::TME_LEAVE, hwndTrack: hwnd, dwHoverTime: 0 };
                let _ = windows::Win32::UI::Input::KeyboardAndMouse::TrackMouseEvent(&mut tme);
                present(hwnd);
            }
        }
        WM_MOUSELEAVE => {
            ST.with(|s| s.borrow_mut().hover = None);
            present(hwnd);
        }
        WM_WINDOWPOSCHANGING => {
            // always the bottom-most window (just above the wallpaper)
            let p = &mut *(lp.0 as *mut WINDOWPOS);
            if !crate::session::DESKTOP_UP.load(std::sync::atomic::Ordering::Relaxed) {
                p.hwndInsertAfter = HWND_BOTTOM; // (Win+D raises the desktop over the windows for a while)
            }
            return LRESULT(0);
        }
        _ => return DefWindowProcW(hwnd, msg, wp, lp),
    }
    LRESULT(0)
}

use windows::Win32::UI::Input::KeyboardAndMouse::SetFocus;

/// Shell mode: full-screen desktop icon layer at the bottom of the z-order.
pub unsafe fn create(inst: HINSTANCE) -> windows::core::Result<HWND> {
    let wc = WNDCLASSW { style: CS_DBLCLKS, lpfnWndProc: Some(proc), hInstance: inst, lpszClassName: w!("shellbits_desktop"), hCursor: LoadCursorW(None, IDC_ARROW)?, ..Default::default() };
    RegisterClassW(&wc);
    let (w, h) = (GetSystemMetrics(SM_CXSCREEN), GetSystemMetrics(SM_CYSCREEN));
    // owned by the wallpaper window: owned windows always stay just above their owner
    let wall = HWND(crate::wallpaper::WALL.load(Relaxed) as *mut c_void);
    let owner = (!wall.is_invalid()).then_some(wall);
    let hwnd = CreateWindowExW(WS_EX_TOOLWINDOW | WS_EX_LAYERED, w!("shellbits_desktop"), w!("Desktop"), WS_POPUP | WS_VISIBLE, 0, 0, w, h, owner, None, Some(inst), None)?;
    ST.with(|s| { let mut st = s.borrow_mut(); st.size = (w, h); st.scale = crate::flyout::primary_scale(); });
    DESK.store(hwnd.0 as isize, Relaxed);
    let _ = SetWindowPos(hwnd, Some(HWND_BOTTOM), 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE);
    reload(hwnd);
    watch(hwnd);
    Ok(hwnd)
}

/// `shellbits --snapshot-desktop out.bmp`: the real desktop icons over a stand-in wallpaper.
pub unsafe fn snapshot(path: &str) -> windows::core::Result<()> {
    let items = enumerate();
    let icons = load_icons(&items);
    let (w, h) = (1920, 1032);
    let mut st = State { scale: crate::flyout::primary_scale(), sel: if items.len() > 1 { vec![1] } else { vec![] }, hover: (items.len() > 2).then_some(2), items, icons, size: (w, h), ..Default::default() };
    let (rows, cols) = grid(&st);
    st.cells = place(&st.items.iter().map(|i| i.parse.clone()).collect::<Vec<_>>(), &load_positions(), rows, cols);
    if std::env::var_os("SHELLBITS_DESK_BAND").is_some() {
        st.band = Some((40.0, 40.0, 300.0, 260.0)); // renders only: show the selection rectangle
    }
    let (dib, bits) = render(&st, w, h, true)?;
    let px = std::slice::from_raw_parts(bits as *const u8, (w * h * 4) as usize);
    let mut out = Vec::with_capacity(54 + px.len());
    out.extend_from_slice(b"BM");
    out.extend_from_slice(&((54 + px.len()) as u32).to_le_bytes());
    out.extend_from_slice(&[0; 4]);
    out.extend_from_slice(&54u32.to_le_bytes());
    out.extend_from_slice(&40u32.to_le_bytes());
    out.extend_from_slice(&w.to_le_bytes());
    out.extend_from_slice(&(-h).to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&32u16.to_le_bytes());
    out.extend_from_slice(&[0; 24]);
    for p in px.chunks(4) {
        out.extend_from_slice(&[p[0], p[1], p[2], 255]);
    }
    let _ = std::fs::write(path, out);
    let _ = DeleteObject(dib.into());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn grid_is_column_major() {
        // 1032px tall work area at 86px rows -> 11 rows
        assert_eq!(cell(0, 1032.0), (MARGIN, MARGIN));
        assert_eq!(cell(1, 1032.0), (MARGIN, MARGIN + CELL_H));
        assert_eq!(cell(11, 1032.0), (MARGIN + CELL_W, MARGIN));
        let cells: Vec<(usize, usize)> = (0..12).map(|i| (i / 11, i % 11)).collect();
        assert_eq!(hit_cells(&cells, MARGIN + CELL_W + 5.0, MARGIN + 5.0), Some(11));
        assert_eq!(hit_cells(&cells[..5], 1000.0, 5.0), None);
    }
    #[test]
    fn placed_icons_keep_their_cells() {
        let keys: Vec<String> = ["a", "b", "c"].iter().map(|s| s.to_string()).collect();
        let mut saved = std::collections::HashMap::new();
        saved.insert("b".to_string(), (3, 2));
        saved.insert("c".to_string(), (0, 0)); // c owns the first cell, so a goes next
        assert_eq!(place(&keys, &saved, 5, 10), vec![(0, 1), (3, 2), (0, 0)]);
        // a saved cell off this screen is ignored
        saved.insert("b".to_string(), (40, 2));
        assert_eq!(place(&keys, &saved, 5, 10)[1], (0, 2));
    }
    #[test]
    fn dragged_icons_skip_taken_cells() {
        let cells = vec![(0, 0), (0, 1), (0, 2)];
        // move the first one down by two: (0,2) is taken, so it takes the next free cell (0,3)
        assert_eq!(moved(&cells, &[0], 0, 2, 5, 10), vec![(0, 3), (0, 1), (0, 2)]);
        // to another column
        assert_eq!(moved(&cells, &[1], 2, 0, 5, 10)[1], (2, 1));
        // clamped at the grid edge
        assert_eq!(moved(&cells, &[2], 50, 0, 5, 10)[2], (9, 2));
        assert_eq!(cell_at(MARGIN + CELL_W * 2.5, MARGIN + 5.0, 5, 10), (2, 0));
    }
    #[test]
    fn shell_items_first_then_names() {
        let mut v = vec![
            Item { name: "b".into(), parse: "C:\\b".into() },
            Item { name: "Recycle Bin".into(), parse: RECYCLE.into() },
            Item { name: "A".into(), parse: "C:\\A".into() },
        ];
        sort(&mut v);
        assert_eq!(v.iter().map(|i| i.name.as_str()).collect::<Vec<_>>(), ["Recycle Bin", "A", "b"]);
    }
}
