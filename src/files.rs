//! File Explorer in Rust (Win+E / `shellbits --files [path]`): toolbar with back / forward / up /
//! refresh and an editable address box, a left pane with your folders and drives, and the details
//! list (name, date modified, type, size) with real shell icons, column sorting, keyboard and
//! double-click navigation, and Windows' own right-click menus for files and folders.

use std::cell::RefCell;
use std::collections::HashMap;
use std::ffi::c_void;
use std::os::windows::fs::MetadataExt;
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
use windows::Win32::UI::Controls::*;
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::Shell::*;
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::flyout::{glyph, rect, rrect, utf16};
use crate::quick::rgb;

pub static WIN: AtomicIsize = AtomicIsize::new(0);
static EDIT: AtomicIsize = AtomicIsize::new(0);
static EDIT_PROC: AtomicIsize = AtomicIsize::new(0);
static SEARCH: AtomicIsize = AtomicIsize::new(0);
const ROW: f32 = 28.0;
const THIS_PC: &str = "This PC";

#[derive(Clone, Debug, PartialEq)]
pub struct Entry {
    pub name: String,
    pub dir: bool,
    pub size: u64,
    pub modified: u64, // FILETIME
    pub kind: String,
    pub attrs: u32, // FILE_ATTRIBUTE_* (OneDrive's cloud state lives here)
}

/// OneDrive's Status glyph for a file's attributes: online-only cloud, always-keep (filled check), or none.
pub fn cloud_status(attrs: u32) -> Option<(char, u32)> {
    const PINNED: u32 = 0x0008_0000;
    const UNPINNED: u32 = 0x0010_0000;
    const RECALL: u32 = 0x0040_0000;
    if attrs & PINNED != 0 { Some(('\u{E930}', 0x6CCB5F)) } // CompletedSolid, green
    else if attrs & (UNPINNED | RECALL) != 0 { Some(('\u{E753}', 0x60CDFF)) } // Cloud, blue
    else { None }
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Hit {
    Back,
    Forward,
    Up,
    Refresh,
    Place(usize),
    Column(usize),
    Row(usize),
    Crumb(usize),
    CrumbBox,
    Search,
    Cmd(u8), // 0 new folder, 1 cut, 2 copy, 3 paste, 4 rename, 5 delete, 6 sort
    Win(u8), // minimise, maximise, close
    Tab(usize),
    TabX(usize),
    NewTab,
    Twist(usize), // a left-pane chevron: open / fold that row (index into Ui::nav)
    CrumbMenu(usize), // the chevron before breadcrumb i: the folders of the crumb before it
    Rec(usize),     // a Recommended card on Home (index into RECENT)
    HomeTab(usize), // Home's chips: Recent, Favorites, Shared
}

#[derive(Default)]
struct Ui {
    tab_drag: Option<usize>, // a tab being dragged along the strip
    path: String,
    all: Vec<Entry>,     // everything in the folder
    entries: Vec<Entry>, // what's listed (after the search filter)
    filter: String,
    editing: bool,           // address box is in typing mode
    searching: bool,         // search box has focus
    renaming: Option<usize>, // row being renamed in place
    view: u8,                // 0 details, 1 large icons, 2 list (remembered in files-view.txt)
    big: HashMap<String, (u32, u32, Vec<u8>)>, // 48px icons and picture thumbnails for the icons view
    no_preview: bool,        // preview pane closed. ponytail: starts open, not saved; persist when someone asks
    thumb: Option<(String, u32, u32, Vec<u8>)>, // preview of the selected file: path, width, height, pixels
    tabs: Vec<(String, Vec<String>, Vec<String>)>, // every tab's folder, back and forward lists (the active one's live copy is in path/back/fwd)
    tab: usize,
    nav_scroll: f32,
    more: Vec<usize>,        // extra selected rows (Ctrl / Shift click); `sel` is the anchor
    places: Vec<(String, String, u32)>, // label, path, glyph
    nav: Vec<(String, String, u32, u32)>, // the left pane as drawn: label, path, kind, depth (7 = a folder in the tree)
    tree_open: Vec<String>,          // drives / folders opened in the left pane's tree
    col_drag: Option<usize>,         // a column divider being dragged (1..=4)
    loading: bool,                   // the folder is still being read (a big or slow one)
    band: Option<(f32, f32, f32, f32)>, // the selection rectangle being dragged: start x, y, now x, y (window units)
    press: Option<(f32, f32)>,       // the left button went down on an item here: moving far enough drags it
    geom: (f32, f32, f32, f32),      // the list as last drawn: left, top, width, bottom
    pc_shut: bool,                   // This PC folded (its drives hidden)
    tree_kids: HashMap<String, Vec<(String, String)>>, // a tree folder's subfolders (name, path), read once
    sort: (usize, bool),               // column, ascending
    sel: Option<usize>,
    hover: Option<Hit>,
    scroll: f32,
    scroll_goal: Option<f32>, // where a wheel turn is gliding to
    scroll_max: f32,          // set by draw
    back: Vec<String>,
    fwd: Vec<String>,
    hits: Vec<(D2D_RECT_F, Hit)>,
    icons: HashMap<String, Vec<u8>>,
    gfx: Option<(ID2D1DCRenderTarget, IDWriteFactory)>,
}

thread_local! {
    static UI: RefCell<Ui> = RefCell::new(Ui { sort: (0, true), view: saved_view(), ..Default::default() });
}

// ======================= data =======================

fn known(id: *const windows::core::GUID) -> Option<String> {
    unsafe {
        let p = SHGetKnownFolderPath(id, KF_FLAG_DEFAULT, None).ok()?;
        let s = p.to_string().ok();
        CoTaskMemFree(Some(p.0 as *const c_void));
        s
    }
}

pub const HOME: &str = "Home";
static PINNED: std::sync::Mutex<Vec<(String, String)>> = std::sync::Mutex::new(Vec::new());
/// Home's recent files: name, full path, size, when it was last opened.
static RECENT: std::sync::Mutex<Vec<(String, String, u64, u64)>> = std::sync::Mutex::new(Vec::new());

/// The files you opened most recently, newest first: Windows keeps a shortcut per opened item in its
/// Recent folder; each one is resolved to its target and kept if that is a file that still exists.
/// Take a file off Windows' Recent list (its shortcut in the Recent folder, "<name>.lnk"); the file stays.
fn remove_recent(path: &str) {
    let Some(name) = std::path::Path::new(path).file_name().map(|n| n.to_string_lossy().to_string()) else { return };
    let lnk = std::path::PathBuf::from(std::env::var("APPDATA").unwrap_or_default()).join(r"Microsoft\Windows\Recent").join(format!("{name}.lnk"));
    let _ = std::fs::remove_file(lnk);
}

unsafe fn recent_files(max: usize) -> Vec<(String, String, u64, u64)> {
    use windows::Win32::System::Com::{IPersistFile, STGM_READ};
    use windows::Win32::UI::Shell::{IShellLinkW, ShellLink};
    let dir = format!("{}\\Microsoft\\Windows\\Recent", std::env::var("APPDATA").unwrap_or_default());
    let mut links: Vec<(u64, std::path::PathBuf)> = std::fs::read_dir(dir).into_iter().flatten().flatten()
        .filter(|e| e.path().extension().is_some_and(|x| x.eq_ignore_ascii_case("lnk")))
        .filter_map(|e| Some((e.metadata().ok()?.last_write_time(), e.path())))
        .collect();
    links.sort_by(|a, b| b.0.cmp(&a.0));
    let mut out: Vec<(String, String, u64, u64)> = Vec::new();
    // ponytail: looks at the newest 80 shortcuts only; plenty for a list of 20
    for (when, lnk) in links.into_iter().take(80) {
        if out.len() >= max {
            break;
        }
        let Ok(link) = CoCreateInstance::<_, IShellLinkW>(&ShellLink, None, CLSCTX_INPROC_SERVER) else { break };
        let Ok(file) = windows::core::Interface::cast::<IPersistFile>(&link) else { break };
        if file.Load(&HSTRING::from(lnk.as_os_str()), STGM_READ).is_err() {
            continue;
        }
        let mut buf = [0u16; 520];
        if link.GetPath(&mut buf, std::ptr::null_mut(), 0).is_err() {
            continue;
        }
        let target = String::from_utf16_lossy(&buf[..buf.iter().position(|c| *c == 0).unwrap_or(0)]);
        let path = std::path::Path::new(&target);
        let (Some(name), Ok(m)) = (path.file_name().map(|n| n.to_string_lossy().to_string()), std::fs::metadata(path)) else { continue };
        if m.is_file() && !out.iter().any(|r| r.0 == name) {
            out.push((name, target, m.len(), when));
        }
    }
    out
}

/// Where item `i` of `n` sits in the list area before scrolling, as (x, y, width, height) from the
/// list's top-left corner, and how tall the whole list is. `view`: 0 details, 1 large icons, 2 list.
// ponytail: the list view fills rows left to right and scrolls down; Windows' fills columns and scrolls sideways
fn view_file() -> std::path::PathBuf {
    std::path::PathBuf::from(std::env::var("LOCALAPPDATA").unwrap_or_default()).join("shellbits").join("files-view.txt")
}
fn saved_view() -> u8 {
    std::fs::read_to_string(view_file()).ok().and_then(|t| t.trim().parse().ok()).unwrap_or(0).min(2)
}
fn save_view(v: u8) {
    let _ = std::fs::create_dir_all(view_file().parent().unwrap());
    let _ = std::fs::write(view_file(), v.to_string());
}

// ---- thumbnails made off the window's thread ----
/// Pictures and icons waiting to be made, and the ones that are done (key -> pixels).
static THUMB_QUEUE: std::sync::Mutex<Vec<(String, String)>> = std::sync::Mutex::new(Vec::new());
static THUMB_DONE: std::sync::Mutex<Vec<(String, (u32, u32, Vec<u8>))>> = std::sync::Mutex::new(Vec::new());
static THUMB_WORKER: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Ask for a 48px image of `path` under `key`; one worker thread makes them in order and repaints.
/// Move finished icons and thumbnails from the worker into the window's caches.
fn take_done(ui: &mut Ui) {
    for (k, im) in THUMB_DONE.lock().unwrap().drain(..) {
        match k.strip_prefix("i16:") {
            Some(k) => { ui.icons.insert(k.to_string(), im.2); }
            None => { ui.big.insert(k, im); }
        }
    }
}

fn want_thumb(key: String, path: String) {
    THUMB_QUEUE.lock().unwrap().push((key, path));
    if THUMB_WORKER.swap(true, Relaxed) {
        return;
    }
    std::thread::spawn(|| unsafe {
        let _ = windows::Win32::System::Com::CoInitializeEx(None, windows::Win32::System::Com::COINIT_APARTMENTTHREADED);
        loop {
            let next = THUMB_QUEUE.lock().unwrap().pop(); // newest first: what is on screen now
            let Some((key, path)) = next else { break };
            // "i16:" keys are the 16px list icons, the rest 48px icons / thumbnails
            let im = if key.starts_with("i32:") {
                image(&path, 32, SIIGBF_ICONONLY).unwrap_or((0, 0, Vec::new()))
            } else if key.starts_with("i16:") {
                image(&path, 16, SIIGBF_ICONONLY).filter(|i| i.0 == 16 && i.1 == 16).unwrap_or((0, 0, Vec::new()))
            } else {
                image(&path, 48, SIIGBF_RESIZETOFIT).unwrap_or((0, 0, Vec::new()))
            };
            THUMB_DONE.lock().unwrap().push((key, im));
            let _ = PostMessageW(Some(HWND(WIN.load(Relaxed) as *mut c_void)), WM_APP + 78, WPARAM(0), LPARAM(0));
        }
        THUMB_WORKER.store(false, Relaxed);
    });
}

const T_GLIDE: usize = 0x6C1;
const T_TIP: usize = 0x6C6;

/// What Windows shows when the mouse rests on an item: type, size and date (a folder: date only).
pub fn tip_text(e: &Entry, home: bool) -> String {
    let when = date_text(e.modified);
    if e.dir {
        return if when.is_empty() { String::new() } else { format!("Date created: {when}") };
    }
    let mut lines = Vec::new();
    if !e.kind.is_empty() {
        lines.push(if home { format!("Location: {}", e.kind) } else { format!("Type: {}", e.kind) });
    }
    lines.push(format!("Size: {}", size_text(e.size)));
    if !when.is_empty() {
        lines.push(format!("{}: {when}", if home { "Date accessed" } else { "Date modified" }));
    }
    lines.join("\n")
}

/// One 8 ms step of a wheel glide: a third of the way each step (~100 ms for three rows). (value, finished)
pub fn glide(at: f32, goal: f32) -> (f32, bool) {
    let next = at + (goal - at) * 0.35;
    if (goal - next).abs() < 0.5 { (goal, true) } else { (next, false) }
}

pub fn cell(view: u8, i: usize, n: usize, width: f32) -> ((f32, f32, f32, f32), f32) {
    let (w, h) = match view {
        1 => (104.0, 112.0),
        2 => (260.0, 24.0),
        3 => (254.0, 56.0), // This PC's drive tiles: 250x52 with 4 between (measured from Windows' own)
        _ if ON_HOME.load(Relaxed) => (width, 44.0), // Home's rows: a 32px icon, name over folder
        _ => (width, ROW),
    };
    let cols = if view == 0 { 1 } else { ((width / w).floor() as usize).max(1) };
    // Details view with Group by on: each group's heading takes a row of its own above it
    let (before, all) = if view == 0 && !ON_HOME.load(Relaxed) {
        GROUP_HEADS.with(|g| { let g = g.borrow(); (g.iter().filter(|x| x.0 <= i).count(), g.len()) })
    } else {
        (0, 0)
    };
    (((i % cols) as f32 * w, (i / cols) as f32 * h + before as f32 * GROUP_H, w, h), n.div_ceil(cols) as f32 * h + all as f32 * GROUP_H)
}

/// Width the items have to lay themselves out in, for a window `cw` wide.
/// The layout in use: This PC always shows Windows' drive tiles, whatever the chosen view.
fn eff_view(ui: &Ui) -> u8 {
    if ui.path == THIS_PC { 3 } else { ui.view }
}

fn list_width(ui: &Ui, cw: f32) -> f32 {
    if eff_view(ui) == 0 { cols_end() - 4.0 - cols()[0].1 } else { (if ui.no_preview { cw - 14.0 } else { cw - 290.0 }) - cols()[0].1 }
}

/// Your pinned folders: Windows' own Quick access list (name, path).
unsafe fn quick_access() -> Vec<(String, String, bool)> {
    let mut out = Vec::new();
    let mut pidl = std::ptr::null_mut();
    if SHParseDisplayName(w!("shell:::{679f85cb-0220-4080-b29b-5540cc05aab6}"), None, &mut pidl, 0, None).is_err() {
        return out;
    }
    if let Ok(folder) = SHBindToObject::<Option<&IShellFolder>, Option<&IBindCtx>, IShellFolder>(None, pidl, None) {
        let mut en = None;
        let _ = folder.EnumObjects(HWND::default(), SHCONTF_FOLDERS.0 as u32, &mut en);
        // Windows marks the ones you pinned (the rest are just frequent folders)
        let mut key = windows::Win32::Foundation::PROPERTYKEY::default();
        let pin_key = windows::Win32::UI::Shell::PropertiesSystem::PSGetPropertyKeyFromName(w!("System.Home.IsPinned"), &mut key).is_ok();
        let f2: Option<IShellFolder2> = windows::core::Interface::cast(&folder).ok();
        while let Some(e) = en.as_ref() {
            let mut item = [std::ptr::null_mut(); 1];
            let mut got = 0;
            if e.Next(&mut item, Some(&mut got)).is_err() || got == 0 {
                break;
            }
            let name = |flags: SHGDNF| -> String {
                let mut sr = windows::Win32::UI::Shell::Common::STRRET::default();
                if folder.GetDisplayNameOf(item[0], flags, &mut sr).is_ok() {
                    let mut pw = windows::core::PWSTR::null();
                    if StrRetToStrW(&mut sr, Some(item[0]), &mut pw).is_ok() {
                        let v = pw.to_string().unwrap_or_default();
                        CoTaskMemFree(Some(pw.0 as *const c_void));
                        return v;
                    }
                }
                String::new()
            };
            let (label, path) = (name(SHGDN_NORMAL), name(SHGDN_FORPARSING));
            let pinned = pin_key && f2.as_ref().and_then(|f| f.GetDetailsEx(item[0], &key).ok()).and_then(|v| bool::try_from(&v).ok()).unwrap_or(false);
            CoTaskMemFree(Some(item[0] as *const c_void));
            if !label.is_empty() && std::path::Path::new(&path).is_dir() {
                out.push((label, path, pinned));
            }
        }
    }
    CoTaskMemFree(Some(pidl as *const c_void));
    out
}

fn reg_str(key: &str, name: PCWSTR) -> Option<String> {
    use windows::Win32::System::Registry::*;
    let mut buf = [0u16; 520];
    let mut size = 1040u32;
    unsafe { RegGetValueW(HKEY_CURRENT_USER, &HSTRING::from(key), name, RRF_RT_REG_SZ, None, Some(buf.as_mut_ptr() as *mut c_void), Some(&mut size)).ok().ok()? };
    Some(String::from_utf16_lossy(&buf[..buf.iter().position(|c| *c == 0).unwrap_or(0)]))
}

static NS_ICONS: std::sync::Mutex<Vec<(String, String)>> = std::sync::Mutex::new(Vec::new());

/// Extra top-level entries apps add to the left pane (phone link's "me", cloud drives...):
/// the ones registered for this user and marked as pinned to the tree. Returns (label, folder, icon source).
unsafe fn namespaces() -> Vec<(String, String, String)> {
    use windows::Win32::System::Registry::*;
    let mut out = Vec::new();
    let mut h = HKEY::default();
    if RegOpenKeyExW(HKEY_CURRENT_USER, w!(r"Software\Microsoft\Windows\CurrentVersion\Explorer\Desktop\NameSpace"), None, KEY_READ, &mut h).is_err() {
        return out;
    }
    for i in 0.. {
        let mut name = [0u16; 64];
        let mut len = 64u32;
        if RegEnumKeyExW(h, i, Some(windows::core::PWSTR(name.as_mut_ptr())), &mut len, None, None, None, None).is_err() {
            break;
        }
        let clsid = String::from_utf16_lossy(&name[..len as usize]);
        let key = format!(r"Software\Classes\CLSID\{clsid}");
        if crate::qsx::reg_dword(PCWSTR(HSTRING::from(key.as_str()).as_ptr()), w!("System.IsPinnedToNameSpaceTree")) != Some(1) {
            continue;
        }
        if let (Some(label), Some(target)) = (reg_str(&key, PCWSTR::null()), reg_str(&format!(r"{key}\Instance\InitPropertyBag"), w!("TargetFolderPath"))) {
            if std::path::Path::new(&target).is_dir() {
                out.push((label, target, format!("shell:::{clsid}")));
            }
        }
    }
    let _ = RegCloseKey(h);
    out
}

/// Left pane rows: (label, path, kind) with kind 0 = plain, 1 = pinned, 2 = drive, 3 = frequent folder, 4 = app-added entry, 9 = separator.
fn places() -> Vec<(String, String, u32)> {
    let pinned = unsafe { quick_access() };
    *PINNED.lock().unwrap() = pinned.iter().map(|(n, p, _)| (n.clone(), p.clone())).collect();
    *RECENT.lock().unwrap() = unsafe { recent_files(20) };
    let mut v = vec![(HOME.to_string(), HOME.to_string(), 0)];
    // ponytail: Gallery opens your Pictures folder as a list; Windows' photo-timeline view isn't built yet
    if let Some(pics) = known(&FOLDERID_Pictures) {
        v.push(("Gallery".into(), pics, 0));
    }
    v.push((String::new(), String::new(), 9));
    v.extend(pinned.into_iter().map(|(n, p, pin)| (n, p, if pin { 1 } else { 3 })));
    v.push((String::new(), String::new(), 9));
    let ns = unsafe { namespaces() };
    *NS_ICONS.lock().unwrap() = ns.iter().map(|(_, t, i)| (t.clone(), i.clone())).collect();
    v.extend(ns.into_iter().map(|(n, t, _)| (n, t, 4)));
    v.push((THIS_PC.into(), THIS_PC.into(), 0));
    for d in drives() {
        v.push((d.name.clone(), d.name[d.name.len() - 3..d.name.len() - 1].to_string() + "\\", 2));
    }
    // Linux: shown, like Windows, only when WSL has a distribution to list
    // ponytail: no Network row; browsing the network needs Windows' discovery (WSD/SSDP); type \\name in the address bar
    if std::fs::read_dir(r"\\wsl.localhost\").is_ok_and(|mut d| d.next().is_some()) {
        v.push((String::new(), String::new(), 9));
        v.push(("Linux".into(), r"\\wsl.localhost\".into(), 0));
    }
    v
}

/// What Ctrl+Z can take back: a rename (from, to) or an item this window made.
#[derive(Debug, PartialEq)]
pub enum Undo { Rename(String, String), Created(String) }
static UNDO: std::sync::Mutex<Vec<Undo>> = std::sync::Mutex::new(Vec::new());

/// Undo one step. A made item is only removed while it is still empty (a folder with nothing in it, a
/// file no longer than the template it was made from) - anything you put in it is never thrown away.
pub fn undo(op: &Undo) -> bool {
    match op {
        Undo::Rename(from, to) => !std::path::Path::new(from).exists() && std::fs::rename(to, from).is_ok(),
        Undo::Created(p) => {
            let path = std::path::Path::new(p);
            if path.is_dir() {
                std::fs::remove_dir(path).is_ok() // fails, and keeps it, when it is not empty
            } else {
                let small = std::fs::metadata(path).map(|m| m.len() <= 64).unwrap_or(false);
                small && std::fs::remove_file(path).is_ok()
            }
        }
    }
}

/// Home's top part, measured from Windows 11's: a folding "Recommended" heading, cards for the files
/// you opened most recently (228x190, 240 apart: a light band with why it is there and when, the
/// file's picture, a band with its name and folder), then the Recent / Favorites / Shared chips.
unsafe fn draw_home_top(ui: &mut Ui, rt: &ID2D1DCRenderTarget, dw: &IDWriteFactory, hover: Option<Hit>, list_r: f32, hits: &mut Vec<(D2D_RECT_F, Hit)>) -> windows::core::Result<()> {
    struct F { icons10: IDWriteTextFormat, icons16: IDWriteTextFormat, semi: IDWriteTextFormat, semi_small: IDWriteTextFormat, small: IDWriteTextFormat, ui9: IDWriteTextFormat }
    let mk = |family: windows::core::PCWSTR, size: f32, weight: DWRITE_FONT_WEIGHT| -> windows::core::Result<IDWriteTextFormat> {
        let f = dw.CreateTextFormat(family, None, weight, DWRITE_FONT_STYLE_NORMAL, DWRITE_FONT_STRETCH_NORMAL, size, w!("en-us"))?;
        f.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER)?;
        f.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP)?;
        let trim = DWRITE_TRIMMING { granularity: DWRITE_TRIMMING_GRANULARITY_CHARACTER, ..Default::default() };
        f.SetTrimming(&trim, &dw.CreateEllipsisTrimmingSign(&f)?)?;
        Ok(f)
    };
    let (ic, tx) = (w!("Segoe Fluent Icons"), w!("Segoe UI Variable Text"));
    let g = F { icons10: mk(ic, 10.0, DWRITE_FONT_WEIGHT_NORMAL)?, icons16: mk(ic, 16.0, DWRITE_FONT_WEIGHT_NORMAL)?, semi: mk(tx, 14.0, DWRITE_FONT_WEIGHT_SEMI_BOLD)?, semi_small: mk(tx, 12.0, DWRITE_FONT_WEIGHT_SEMI_BOLD)?, small: mk(tx, 12.0, DWRITE_FONT_WEIGHT_NORMAL)?, ui9: mk(tx, 12.0, DWRITE_FONT_WEIGHT_NORMAL)? };
    let b = |c: u32| rt.CreateSolidColorBrush(&rgb(c), None);
    let txt = |s: &str, f: &IDWriteTextFormat, r: D2D_RECT_F, br: &ID2D1SolidColorBrush| {
        rt.DrawText(&utf16(s), f, &r, br, D2D1_DRAW_TEXT_OPTIONS_CLIP, DWRITE_MEASURING_MODE_NATURAL);
    };
    let (white, dim) = (b(0xFFFFFF)?, b(0xC5C5C5)?);
    let x0 = NAVW + 60.0;
    rt.PushAxisAlignedClip(&rect(NAVW + 1.0, CMD, list_r, CMD + HOME_EXTRA + 8.0), D2D1_ANTIALIAS_MODE_ALIASED);
    txt("\u{E70D}", &g.icons10, rect(x0 - 32.0, CMD + 12.0, x0 - 16.0, CMD + 38.0), &dim);
    txt("Recommended", &g.semi, rect(x0, CMD + 12.0, x0 + 300.0, CMD + 38.0), &white);
    let recent = RECENT.lock().unwrap().clone();
    for (k, (name, path, _, when)) in recent.iter().take(4).enumerate() {
        let c = rect(x0 + k as f32 * 240.0, CMD + 54.0, x0 + k as f32 * 240.0 + 228.0, CMD + 244.0);
        if c.right > list_r - 8.0 {
            break; // only whole cards, as Windows shows them
        }
        let on = hover == Some(Hit::Rec(k));
        rt.FillRoundedRectangle(&D2D1_ROUNDED_RECT { rect: c, radiusX: 4.0, radiusY: 4.0 }, &b(if on { 0x2D2D2D } else { 0x252525 })?);
        rt.FillRectangle(&rect(c.left, c.top + 47.0, c.right, c.top + 141.0), &b(if on { 0x313131 } else { 0x292929 })?);
        txt("\u{E8A7}", &g.icons16, rect(c.left + 12.0, c.top + 8.0, c.left + 32.0, c.top + 40.0), &b(0x4CC2FF)?);
        txt("You recently opened this", &g.small, rect(c.left + 44.0, c.top + 6.0, c.right - 8.0, c.top + 24.0), &white);
        txt(&date_text(*when), &g.small, rect(c.left + 44.0, c.top + 23.0, c.right - 8.0, c.top + 41.0), &dim);
        // the file's own big picture (or icon), made on the worker thread like the icons view's
        let bk = format!("big:{path}");
        take_done(ui);
        if !ui.big.contains_key(&bk) {
            ui.big.insert(bk.clone(), (0, 0, Vec::new()));
            want_thumb(bk.clone(), path.clone());
        }
        if let Some((w_, h_, px)) = ui.big.get(&bk).filter(|x| x.0 > 0) {
            let bp = D2D1_BITMAP_PROPERTIES { pixelFormat: D2D1_PIXEL_FORMAT { format: DXGI_FORMAT_B8G8R8A8_UNORM, alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED }, dpiX: 96.0, dpiY: 96.0 };
            if let Ok(bm) = rt.CreateBitmap(D2D_SIZE_U { width: *w_, height: *h_ }, Some(px.as_ptr() as *const c_void), w_ * 4, &bp) {
                let (cx, cy) = ((c.left + c.right) / 2.0, c.top + 94.0);
                rt.DrawBitmap(&bm, Some(&rect(cx - *w_ as f32 / 2.0, cy - *h_ as f32 / 2.0, cx + *w_ as f32 / 2.0, cy + *h_ as f32 / 2.0)), 1.0, D2D1_BITMAP_INTERPOLATION_MODE_LINEAR, None);
            }
        }
        let sk = format!("i16:{path}");
        if !ui.icons.contains_key(path.as_str()) {
            ui.icons.insert(path.clone(), Vec::new());
            want_thumb(sk, path.clone());
        }
        if let Some(px) = ui.icons.get(path.as_str()).filter(|p| p.len() == 16 * 16 * 4) {
            let bp = D2D1_BITMAP_PROPERTIES { pixelFormat: D2D1_PIXEL_FORMAT { format: DXGI_FORMAT_B8G8R8A8_UNORM, alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED }, dpiX: 96.0, dpiY: 96.0 };
            if let Ok(bm) = rt.CreateBitmap(D2D_SIZE_U { width: 16, height: 16 }, Some(px.as_ptr() as *const c_void), 64, &bp) {
                crate::flyout::draw_icon(rt, &bm, c.left + 14.0, c.top + 160.0, 16.0);
            }
        }
        txt(name, &g.semi_small, rect(c.left + 44.0, c.top + 150.0, c.right - 10.0, c.top + 168.0), &white);
        let folder = std::path::Path::new(path).parent().and_then(|d| d.file_name()).map(|d| d.to_string_lossy().to_string()).unwrap_or_default();
        txt(&folder, &g.small, rect(c.left + 44.0, c.top + 167.0, c.right - 10.0, c.top + 185.0), &dim);
        hits.push((c, Hit::Rec(k)));
    }
    // the cards' scroll arrows, at the right of the heading
    for (k, glyph) in ["\u{E76B}", "\u{E76C}"].iter().enumerate() {
        let r = rect(list_r - 92.0 + k as f32 * 36.0, CMD + 9.0, list_r - 60.0 + k as f32 * 36.0, CMD + 41.0);
        rt.FillRoundedRectangle(&D2D1_ROUNDED_RECT { rect: r, radiusX: 4.0, radiusY: 4.0 }, &b(0x2B2B2B)?);
        txt(glyph, &g.icons10, r, &white);
    }
    // chips: Recent (on), Favorites, Shared
    txt("\u{E70D}", &g.icons10, rect(x0 - 32.0, CMD + 271.0, x0 - 16.0, CMD + 301.0), &dim);
    let tab = HOME_TAB.load(Relaxed);
    let mut cx = x0;
    for (k, (glyph, label, w)) in [("\u{E823}", "Recent", 90.0), ("\u{E734}", "Favorites", 101.0), ("\u{E716}", "Shared", 89.0)].iter().enumerate() {
        let r = rect(cx, CMD + 271.0, cx + w, CMD + 301.0);
        let on = tab == k;
        rt.FillRoundedRectangle(&D2D1_ROUNDED_RECT { rect: r, radiusX: 15.0, radiusY: 15.0 }, &b(if on { 0x4CC2FF } else if hover == Some(Hit::HomeTab(k)) { 0x353535 } else { 0x2D2D2D })?);
        let fg = b(if on { 0x000000 } else { 0xFFFFFF })?;
        txt(glyph, &g.icons16, rect(r.left + 12.0, r.top, r.left + 32.0, r.bottom), &fg);
        txt(label, &g.ui9, rect(r.left + 36.0, r.top, r.right - 6.0, r.bottom), &fg);
        hits.push((r, Hit::HomeTab(k)));
        cx += w + 9.0;
    }
    rt.PopAxisAlignedClip();
    Ok(())
}

/// Where a command-bar menu opens: at the pointer's x, just under the command bar (Windows drops these
/// menus from their button).
/// Where a command bar button's menu opens: under the button's left edge, as in Windows' Explorer.
unsafe fn below_button(hwnd: HWND, id: u8) -> (i32, i32) {
    let s = GetDpiForWindow(hwnd) as f32 / 96.0;
    let left = UI.with(|u| u.try_borrow().ok().and_then(|ui| ui.hits.iter().find(|(_, h)| *h == Hit::Cmd(id)).map(|(r, _)| r.left)));
    let mut wr = POINT { x: (left.unwrap_or(0.0) * s) as i32, y: (CMD * s) as i32 };
    let _ = ClientToScreen(hwnd, &mut wr);
    (wr.x, wr.y + 2)
}

/// The left pane as shown: the places, with This PC's drives (unless folded) and every opened drive or
/// folder followed by its subfolders, one level deeper each time.
fn nav_rows(ui: &mut Ui) -> Vec<(String, String, u32, u32)> {
    let mut out = Vec::new();
    let places = ui.places.clone();
    for (label, path, kind) in places {
        if kind == 2 && ui.pc_shut {
            continue;
        }
        let depth = if kind == 2 { 1 } else { 0 };
        out.push((label, path.clone(), kind, depth));
        if kind == 2 {
            add_kids(ui, &path, depth + 1, &mut out);
        }
    }
    out
}

fn add_kids(ui: &mut Ui, path: &str, depth: u32, out: &mut Vec<(String, String, u32, u32)>) {
    if !ui.tree_open.iter().any(|x| x == path) || depth > 12 {
        return;
    }
    let kids = ui.tree_kids.entry(path.to_string()).or_insert_with(|| subfolders(path)).clone();
    for (name, p) in kids {
        out.push((name, p.clone(), 7, depth));
        add_kids(ui, &p, depth + 1, out);
    }
}

/// A folder's own subfolders (hidden and system ones left out, like Explorer), sorted by name.
pub fn subfolders(path: &str) -> Vec<(String, String)> {
    let skip = if show_hidden() { 0x4 } else { 0x6 };
    let mut v: Vec<(String, String)> = std::fs::read_dir(path).into_iter().flatten().flatten()
        .filter(|e| e.metadata().map(|m| m.is_dir() && m.file_attributes() & skip == 0).unwrap_or(false))
        .map(|e| (e.file_name().to_string_lossy().to_string(), e.path().display().to_string()))
        .take(500)
        .collect();
    v.sort_by_key(|x| x.0.to_lowercase());
    v
}

/// Drives as entries named like Explorer: "Local Disk (C:)".
fn drives() -> Vec<Entry> {
    let mut out = Vec::new();
    unsafe {
        let mask = windows::Win32::Storage::FileSystem::GetLogicalDrives();
        for i in 0..26 {
            if mask & (1 << i) == 0 {
                continue;
            }
            let root = format!("{}:\\", (b'A' + i as u8) as char);
            let mut label = [0u16; 64];
            let _ = windows::Win32::Storage::FileSystem::GetVolumeInformationW(&HSTRING::from(root.as_str()), Some(&mut label), None, None, None, None);
            let label = String::from_utf16_lossy(&label[..label.iter().position(|&c| c == 0).unwrap_or(0)]);
            let (mut free, mut total) = (0u64, 0u64);
            let _ = windows::Win32::Storage::FileSystem::GetDiskFreeSpaceExW(&HSTRING::from(root.as_str()), None, Some(&mut total), Some(&mut free));
            out.push(Entry {
                name: format!("{} ({}:)", if label.is_empty() { "Local Disk" } else { &label }, (b'A' + i as u8) as char),
                dir: true,
                size: total,
                modified: free, // drives have no date; the tile's bar needs the free space
                kind: format!("{:.0} GB free of {:.0} GB", (free as f64 / 1073741824.0).floor(), (total as f64 / 1073741824.0).floor()) /* Windows rounds down */,
            attrs: 0,
            });
        }
    }
    out
}

fn type_name(path: &str, dir: bool, cache: &mut HashMap<String, String>) -> String {
    if dir {
        return "File folder".into();
    }
    let ext = std::path::Path::new(path).extension().map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_default();
    if let Some(t) = cache.get(&ext) {
        return t.clone();
    }
    let mut info = SHFILEINFOW::default();
    unsafe {
        SHGetFileInfoW(&HSTRING::from(format!("x.{ext}")), windows::Win32::Storage::FileSystem::FILE_ATTRIBUTE_NORMAL, Some(&mut info), size_of::<SHFILEINFOW>() as u32, SHGFI_TYPENAME | SHGFI_USEFILEATTRIBUTES);
    }
    let t = String::from_utf16_lossy(&info.szTypeName[..info.szTypeName.iter().position(|&c| c == 0).unwrap_or(0)]);
    cache.insert(ext, t.clone());
    t
}

const ADVANCED: PCWSTR = w!(r"Software\Microsoft\Windows\CurrentVersion\Explorer\Advanced");
/// Windows' own folder-view switches (shared with the real Explorer): Hidden == 1 shows hidden items,
/// HideFileExt == 1 hides extensions.
fn show_hidden() -> bool {
    crate::qsx::reg_dword(ADVANCED, w!("Hidden")) == Some(1)
}
fn hide_ext() -> bool {
    crate::qsx::reg_dword(ADVANCED, w!("HideFileExt")) == Some(1)
}

pub fn list(path: &str) -> Vec<Entry> {
    if path == THIS_PC {
        return drives();
    }
    if path == HOME {
        // the files you opened most recently, newest first, with the folder each is in (Windows 11's Home;
        // your pinned folders are in the left pane, as there)
        if HOME_TAB.load(Relaxed) != 0 {
            return Vec::new(); // Favorites / Shared: nothing kept on this PC for them
        }
        return RECENT.lock().unwrap().iter().map(|(n, p, size, when)| Entry {
            name: n.clone(),
            dir: false,
            size: *size,
            modified: *when,
            kind: std::path::Path::new(p).parent().and_then(|d| d.file_name()).map(|d| d.to_string_lossy().to_string()).unwrap_or_default(), attrs: 0,
        }).collect();
    }
    let mut types = HashMap::new();
    let mut out = Vec::new();
    let skip = if show_hidden() { 0x4 } else { 0x6 }; // system files stay hidden either way
    for e in std::fs::read_dir(path).into_iter().flatten().flatten() {
        let Ok(m) = e.metadata() else { continue };
        if m.file_attributes() & skip != 0 {
            continue;
        }
        let name = e.file_name().to_string_lossy().to_string();
        let full = e.path().display().to_string();
        out.push(Entry { kind: type_name(&full, m.is_dir(), &mut types), name, dir: m.is_dir(), size: m.len(), modified: m.last_write_time(), attrs: std::os::windows::fs::MetadataExt::file_attributes(&m) });
    }
    out
}

/// Group by: 0 none, 1 name, 2 date modified, 3 type (the Sort menu's "Group by" items).
static GROUP_BY: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
const GROUP_H: f32 = 34.0; // a group's heading row, in Details view
thread_local! {
    static GROUP_HEADS: RefCell<Vec<(usize, String)>> = const { RefCell::new(Vec::new()) }; // (first item, label with count)
}

/// Which group an item falls in: (order, label). `now` is a FILETIME.
pub fn group_of(e: &Entry, by: usize, now: u64) -> (u64, String) {
    match by {
        1 => {
            let c = e.name.chars().next().map(|c| c.to_ascii_uppercase()).unwrap_or('#');
            if c.is_ascii_alphabetic() { (c as u64, c.to_string()) } else { (0, "#".into()) }
        }
        2 => {
            let days = now.saturating_sub(e.modified) / 864_000_000_000;
            let r = [(1, "Today"), (2, "Yesterday"), (7, "Earlier this week"), (14, "Last week"), (31, "Earlier this month"), (62, "Last month"), (365, "Earlier this year")].iter().position(|(d, _)| days < *d);
            match r {
                Some(k) => (k as u64, ["Today", "Yesterday", "Earlier this week", "Last week", "Earlier this month", "Last month", "Earlier this year"][k].into()),
                None => (99, "A long time ago".into()),
            }
        }
        3 => (0, if e.dir { "File folder".into() } else { e.kind.clone() }),
        _ => (0, String::new()),
    }
}

/// Folders first (always), then by the chosen column; with Group by on, the groups come first and get headings.
pub fn sort(v: &mut [Entry], col: usize, asc: bool) {
    v.sort_by(|a, b| {
        let o = match col {
            1 => a.modified.cmp(&b.modified),
            2 => a.kind.to_lowercase().cmp(&b.kind.to_lowercase()),
            3 => a.size.cmp(&b.size),
            _ => a.name.to_lowercase().cmp(&b.name.to_lowercase()),
        };
        b.dir.cmp(&a.dir).then(if asc { o } else { o.reverse() })
    });
    let by = GROUP_BY.load(Relaxed);
    let mut heads = Vec::new();
    if by > 0 {
        let now = unsafe { let f = windows::Win32::System::SystemInformation::GetSystemTimeAsFileTime(); (f.dwHighDateTime as u64) << 32 | f.dwLowDateTime as u64 };
        v.sort_by_cached_key(|e| { let (o, l) = group_of(e, by, now); (o, l.to_lowercase()) });
        let keys: Vec<String> = v.iter().map(|e| group_of(e, by, now).1).collect();
        for (i, k) in keys.iter().enumerate() {
            if i == 0 || keys[i - 1] != *k {
                heads.push((i, k.clone()));
            }
        }
        for h in 0..heads.len() {
            let end = heads.get(h + 1).map(|x| x.0).unwrap_or(v.len());
            heads[h].1 = format!("{} ({})", heads[h].1, end - heads[h].0);
        }
    }
    GROUP_HEADS.with(|g| *g.borrow_mut() = heads);
}

pub fn size_text(bytes: u64) -> String {
    if bytes == 0 {
        return "0 KB".into();
    }
    let kb = bytes.div_ceil(1024);
    let s = kb.to_string();
    let mut out = String::new();
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(c);
    }
    out + " KB"
}

fn date_text(ft: u64) -> String {
    if ft == 0 {
        return String::new();
    }
    unsafe {
        let f = FILETIME { dwLowDateTime: ft as u32, dwHighDateTime: (ft >> 32) as u32 };
        let (mut utc, mut loc) = (SYSTEMTIME::default(), SYSTEMTIME::default());
        if windows::Win32::System::Time::FileTimeToSystemTime(&f, &mut utc).is_err() || windows::Win32::System::Time::SystemTimeToTzSpecificLocalTime(None, &utc, &mut loc).is_err() {
            return String::new();
        }
        let h = loc.wHour % 12;
        format!("{}/{}/{} {}:{:02} {}", loc.wMonth, loc.wDay, loc.wYear, if h == 0 { 12 } else { h }, loc.wMinute, if loc.wHour < 12 { "AM" } else { "PM" })
    }
}

fn full(path: &str, e: &Entry) -> String {
    if path == HOME {
        if !e.dir {
            return RECENT.lock().unwrap().iter().find(|r| r.0 == e.name).map(|r| r.1.clone()).unwrap_or_default();
        }
        return PINNED.lock().unwrap().iter().find(|(n, _)| *n == e.name).map(|(_, p)| p.clone()).unwrap_or_default();
    }
    if path == THIS_PC {
        // "Local Disk (C:)" -> "C:\"
        let n = &e.name;
        return n[n.len() - 3..n.len() - 1].to_string() + "\\";
    }
    std::path::Path::new(path).join(&e.name).display().to_string()
}

pub fn parent(path: &str) -> String {
    if path == THIS_PC || path == HOME {
        return THIS_PC.into();
    }
    match std::path::Path::new(path).parent() {
        Some(p) if !p.as_os_str().is_empty() => p.display().to_string(),
        _ => THIS_PC.into(),
    }
}

// ======================= navigation =======================

/// A folder read on the worker thread that took longer than the wait: (path, its items).
static LATE: std::sync::Mutex<Option<(String, Vec<Entry>)>> = std::sync::Mutex::new(None);
const WM_LISTED: u32 = WM_APP + 79;

fn load(ui: &mut Ui) {
    ON_HOME.store(ui.path == HOME, Relaxed);
    // read the folder on a worker thread; most folders come back within the wait and show at once, a big
    // or slow one (System32: 150 ms, WinSxS: 600 ms, a network share) shows "Working on it..." instead
    // of freezing the window, and fills in when it arrives
    let path = ui.path.clone();
    // shared: (the items when read, the window stopped waiting); both under one lock, so the hand-over
    // cannot be lost between "it timed out" and "it just finished"
    let slot = std::sync::Arc::new((std::sync::Mutex::new((None::<Vec<Entry>>, false)), std::sync::Condvar::new()));
    let worker = slot.clone();
    std::thread::spawn(move || {
        let _ = unsafe { windows::Win32::System::Com::CoInitializeEx(None, windows::Win32::System::Com::COINIT_APARTMENTTHREADED) };
        let v = list(&path);
        let (m, cv) = &*worker;
        let mut g = m.lock().unwrap();
        if g.1 {
            *LATE.lock().unwrap() = Some((path, v));
            unsafe { let _ = PostMessageW(Some(HWND(WIN.load(Relaxed) as *mut c_void)), WM_LISTED, WPARAM(0), LPARAM(0)); }
        } else {
            g.0 = Some(v);
            cv.notify_one();
        }
    });
    let (m, cv) = &*slot;
    let g = m.lock().unwrap();
    let (mut g, _) = cv.wait_timeout_while(g, std::time::Duration::from_millis(60), |g| g.0.is_none()).unwrap();
    match g.0.take() {
        Some(v) => { ui.all = v; ui.loading = false; }
        None => { g.1 = true; ui.all = Vec::new(); ui.loading = true; }
    }
    drop(g);
    refilter(ui);
    ui.scroll = 0.0;
    ui.scroll_goal = None;
    ui.tree_kids.clear(); // the tree is read again: folders may have come or gone
    unsafe {
        let name = tab_title(&ui.path);
        let _ = SetWindowTextW(HWND(WIN.load(Relaxed) as *mut c_void), &HSTRING::from(name));
    }
}

fn refilter(ui: &mut Ui) {
    let q = ui.filter.to_lowercase();
    ui.entries = ui.all.iter().filter(|e| q.is_empty() || e.name.to_lowercase().contains(&q)).cloned().collect();
    if ui.path != HOME && ui.path != THIS_PC {
        sort(&mut ui.entries, ui.sort.0, ui.sort.1); // This PC keeps drive-letter order, as Windows does // Home stays as built: pinned folders, then newest opened first
    }
    ui.sel = None;
    ui.more.clear();
}

/// Every selected row, anchor first.
fn selected(ui: &Ui) -> Vec<usize> {
    let mut v: Vec<usize> = ui.sel.into_iter().collect();
    v.extend(ui.more.iter().copied().filter(|i| Some(*i) != ui.sel));
    v
}

/// What a click does to the selection: plain = just that row, Ctrl = toggle it, Shift = range from the anchor.
pub fn click_select(sel: Option<usize>, more: &[usize], i: usize, ctrl: bool, shift: bool) -> (Option<usize>, Vec<usize>) {
    if shift {
        if let Some(a) = sel {
            return (Some(a), (a.min(i)..=a.max(i)).filter(|x| *x != a).collect());
        }
    }
    if ctrl {
        let mut m: Vec<usize> = more.to_vec();
        match (sel, m.iter().position(|x| *x == i)) {
            (Some(a), _) if a == i => return (m.pop(), m), // un-select the anchor: another row becomes it
            (_, Some(k)) => {
                m.remove(k);
            }
            (None, None) => return (Some(i), m),
            (Some(_), None) => m.push(i),
        }
        return (sel, m);
    }
    (Some(i), Vec::new())
}


/// A free "<base><ext>" / "<base> (2)<ext>" ... name in `dir`.
pub fn new_name(dir: &str, base: &str, ext: &str) -> String {
    let d = std::path::Path::new(dir);
    (1..).map(|n| if n == 1 { format!("{base}{ext}") } else { format!("{base} ({n}){ext}") }).find(|n| !d.join(n).exists()).unwrap()
}

/// Windows' New menu: (label, base name, extension, starting bytes); an empty extension makes a folder.
pub const NEW_KINDS: [(&str, &str, &str, &[u8]); 4] = [
    ("Folder", "New folder", "", b""),
    ("Text Document", "New Text Document", ".txt", b""),
    ("Rich Text Document", "New Rich Text Document", ".rtf", b"{\rtf1}"),
    // an empty zip: just the end-of-central-directory record
    ("Compressed (zipped) Folder", "New Compressed (zipped) Folder", ".zip", b"PK                  "),
];

/// Run one of Windows' own file commands ("cut", "copy", "paste", "delete") on the given items of
/// `folder` (all at once, like a multi-selection), or on the folder itself when `items` is empty.
unsafe fn shell_verb(hwnd: HWND, folder: &str, items: &[String], verb: &'static [u8]) {
    let mut pidls = Vec::new();
    for t in if items.is_empty() { std::slice::from_ref(&folder.to_string()).to_vec() } else { items.to_vec() } {
        let mut pidl = std::ptr::null_mut();
        if SHParseDisplayName(&HSTRING::from(t.as_str()), None, &mut pidl, 0, None).is_ok() {
            pidls.push(pidl);
        }
    }
    let Some(first) = pidls.first().copied() else { return };
    let menu: Option<IContextMenu> = if items.is_empty() {
        SHBindToObject::<Option<&IShellFolder>, Option<&IBindCtx>, IShellFolder>(None, first, None).ok().and_then(|f| f.CreateViewObject(hwnd).ok())
    } else {
        let children: Vec<*const windows::Win32::UI::Shell::Common::ITEMIDLIST> = pidls.iter().map(|p| ILFindLastID(*p) as *const _).collect();
        SHBindToParent::<IShellFolder>(first, None).ok().and_then(|f| f.GetUIObjectOf(hwnd, &children, None).ok())
    };
    if let (Some(cm), Ok(m)) = (menu, CreatePopupMenu()) {
        if cm.QueryContextMenu(m, 0, 1, 0x7FFF, CMF_NORMAL).is_ok() {
            let ici = CMINVOKECOMMANDINFO { cbSize: size_of::<CMINVOKECOMMANDINFO>() as u32, hwnd, lpVerb: windows::core::PCSTR(verb.as_ptr()), nShow: SW_SHOWNORMAL.0, ..Default::default() };
            let _ = cm.InvokeCommand(&ici);
        }
        let _ = DestroyMenu(m);
    }
    for p in pidls {
        CoTaskMemFree(Some(p as *const c_void));
    }
}

// ======================= drag and drop =======================

/// The drag source Windows asks while one of our items is being dragged: carry on while the left button
/// is held, drop when it is let go, stop on Esc; Windows draws the cursors.
#[windows::core::implement(windows::Win32::System::Ole::IDropSource)]
struct DragSource;
impl windows::Win32::System::Ole::IDropSource_Impl for DragSource_Impl {
    fn QueryContinueDrag(&self, escape: windows::core::BOOL, keys: windows::Win32::System::SystemServices::MODIFIERKEYS_FLAGS) -> windows::core::HRESULT {
        if escape.as_bool() {
            DRAGDROP_S_CANCEL
        } else if keys.0 & windows::Win32::System::SystemServices::MK_LBUTTON.0 == 0 {
            DRAGDROP_S_DROP
        } else {
            windows::core::HRESULT(0)
        }
    }
    fn GiveFeedback(&self, _effect: windows::Win32::System::Ole::DROPEFFECT) -> windows::core::HRESULT {
        DRAGDROP_S_USEDEFAULTCURSORS
    }
}

/// Drag these items out: to another folder here, to Windows' Explorer, the desktop, or any app that
/// takes files. The shell's own data object carries them, so every target understands it.
pub(crate) unsafe fn drag_out(hwnd: HWND, paths: &[String]) {
    // DoDragDrop needs OLE on this thread (CoInitialize is not enough); harmless if it is already up
    let _ = windows::Win32::System::Ole::OleInitialize(None);
    let mut pidls = Vec::new();
    for t in paths {
        let mut pidl = std::ptr::null_mut();
        if SHParseDisplayName(&HSTRING::from(t.as_str()), None, &mut pidl, 0, None).is_ok() {
            pidls.push(pidl);
        }
    }
    if let Some(first) = pidls.first().copied() {
        let children: Vec<*const windows::Win32::UI::Shell::Common::ITEMIDLIST> = pidls.iter().map(|p| ILFindLastID(*p) as *const _).collect();
        let data: Option<IDataObject> = SHBindToParent::<IShellFolder>(first, None).ok().and_then(|f| f.GetUIObjectOf(hwnd, &children, None).ok());
        if let Some(data) = data {
            use windows::Win32::System::Ole::*;
            let src: IDropSource = DragSource.into();
            let mut effect = DROPEFFECT(0);
            let _ = DoDragDrop(&data, &src, DROPEFFECT_COPY | DROPEFFECT_MOVE | DROPEFFECT_LINK, &mut effect);
        }
    }
    for p in pidls {
        CoTaskMemFree(Some(p as *const c_void));
    }
}

/// Files dropped on the window: into the folder under the pointer, or the folder on screen. Same drive:
/// moved; another drive: copied (Ctrl copies, Shift moves) - Windows' rules. Windows' own file
/// operation does it, so it shows its progress window, asks about clashes and can be undone.
pub fn drop_is_move(from: &str, to: &str, ctrl: bool, shift: bool) -> bool {
    if ctrl {
        return false;
    }
    if shift {
        return true;
    }
    let root = |p: &str| p.get(..2).map(|r| r.to_ascii_uppercase()).unwrap_or_default();
    root(from) == root(to)
}

unsafe fn drop_files(hwnd: HWND, files: &[String], dest: &str, ctrl: bool, shift: bool) {
    let Ok(op) = CoCreateInstance::<_, IFileOperation>(&FileOperation, None, CLSCTX_ALL) else { return };
    let _ = op.SetOwnerWindow(hwnd);
    let Ok(to) = SHCreateItemFromParsingName::<_, _, IShellItem>(&HSTRING::from(dest), None) else { return };
    let mut any = false;
    for f in files {
        let parent = std::path::Path::new(f).parent().map(|p| p.display().to_string()).unwrap_or_default();
        if parent.eq_ignore_ascii_case(dest.trim_end_matches('\\')) || f.eq_ignore_ascii_case(dest) {
            continue; // already there, or onto itself
        }
        if let Ok(item) = SHCreateItemFromParsingName::<_, _, IShellItem>(&HSTRING::from(f.as_str()), None) {
            let r = if drop_is_move(f, dest, ctrl, shift) { op.MoveItem(&item, &to, PCWSTR::null(), None) } else { op.CopyItem(&item, &to, PCWSTR::null(), None) };
            any |= r.is_ok();
        }
    }
    if any {
        let _ = op.PerformOperations();
    }
}

fn go(ui: &mut Ui, path: String, remember: bool) {
    if path != THIS_PC && path != HOME && !std::path::Path::new(&path).is_dir() {
        return;
    }
    if remember && path != ui.path {
        let old = std::mem::take(&mut ui.path);
        ui.back.push(old);
        ui.fwd.clear();
    }
    ui.path = path;
    ui.filter.clear();
    unsafe {
        let _ = SetWindowTextW(HWND(SEARCH.load(Relaxed) as *mut c_void), w!(""));
    }
    load(ui);
}

/// Which tab is active after closing tab `k` of `n`; None when it was the last one (the window closes).
pub fn after_close(n: usize, active: usize, k: usize) -> Option<usize> {
    if n <= 1 {
        return None;
    }
    Some(if k < active || (k == active && active == n - 1) { active - 1 } else { active })
}

fn switch_tab(ui: &mut Ui, k: usize) {
    if k == ui.tab || k >= ui.tabs.len() {
        return;
    }
    let cur = ui.tab;
    ui.tabs[cur] = (ui.path.clone(), std::mem::take(&mut ui.back), std::mem::take(&mut ui.fwd));
    ui.tab = k;
    let (p, b, f) = ui.tabs[k].clone();
    (ui.back, ui.fwd) = (b, f);
    go(ui, p, false);
}

fn new_tab(ui: &mut Ui) {
    ui.tabs.push((HOME.to_string(), Vec::new(), Vec::new()));
    switch_tab(ui, ui.tabs.len() - 1);
}

/// Where tab `i` ends up when the tab at `from` is moved to `to`.
pub fn moved_index(i: usize, from: usize, to: usize) -> usize {
    if i == from {
        to
    } else if from < i && i <= to {
        i - 1
    } else if to <= i && i < from {
        i + 1
    } else {
        i
    }
}

/// Drag a tab along the strip: it takes the place of the tab under the pointer (the active tab stays active).
fn move_tab(ui: &mut Ui, from: usize, to: usize) {
    if from == to || to >= ui.tabs.len() {
        return;
    }
    let t = ui.tabs.remove(from);
    ui.tabs.insert(to, t);
    ui.tab = moved_index(ui.tab, from, to);
}

/// Close tab `k`; true means it was the only one, so the window should close.
fn close_tab(ui: &mut Ui, k: usize) -> bool {
    let Some(a) = after_close(ui.tabs.len(), ui.tab, k) else { return true };
    let was_active = k == ui.tab;
    ui.tabs.remove(k);
    ui.tab = a;
    if was_active {
        let (p, b, f) = ui.tabs[a].clone();
        (ui.back, ui.fwd) = (b, f);
        go(ui, p, false);
    }
    false
}

fn tab_title(path: &str) -> String {
    if path == THIS_PC || path == HOME {
        return path.to_string();
    }
    // a drive's root reads like Windows: "Windows (C:)"
    if path.len() <= 3 && path.ends_with(":\\") {
        if let Some(d) = drives().into_iter().find(|d| d.name.ends_with(&format!("({})", &path[..2]))) {
            return d.name;
        }
    }
    std::path::Path::new(path).file_name().map(|s| s.to_string_lossy().to_string()).unwrap_or_else(|| path.to_string())
}

unsafe fn open(ui: &mut Ui, i: usize) {
    let Some(e) = ui.entries.get(i).cloned() else { return };
    let p = full(&ui.path, &e);
    if e.dir {
        go(ui, p, true);
    } else if crate::photos::is_picture(&p) {
        // pictures open in the Rust Photos viewer, in a working apps host
        crate::photos::request(&p);
        if let Some(h) = crate::live_apps_window() {
            let _ = PostMessageW(Some(h), WM_HOTKEY, WPARAM(crate::PHOTOS_ID as usize), LPARAM(0));
        }
    } else if crate::mediaplayer::is_media(&p) {
        // sound and video files play in the Rust Media Player
        crate::mediaplayer::request(&p);
        if let Some(h) = crate::live_apps_window() {
            let _ = PostMessageW(Some(h), WM_HOTKEY, WPARAM(crate::MEDIA_ID as usize), LPARAM(0));
        }
    } else {
        // On its own thread: starting a program can show a prompt (UAC, SmartScreen, "open with") that
        // runs a message loop. Done here, with the window's state borrowed, that re-entered the window
        // procedure and the double borrow ended the whole process - opening an .exe crashed the shell.
        let dir = ui.path.clone();
        std::thread::spawn(move || {
            let _ = windows::Win32::System::Com::CoInitializeEx(None, windows::Win32::System::Com::COINIT_APARTMENTTHREADED);
            ShellExecuteW(None, w!("open"), &HSTRING::from(p), PCWSTR::null(), &HSTRING::from(dir.as_str()), SW_SHOWNORMAL);
        });
    }
}

/// Windows' own context menu for a file or folder (or for the folder background when `item` is None).
unsafe fn context_menu(hwnd: HWND, folder: &str, item: Option<&str>, pt: POINT) {
    let target = item.unwrap_or(folder);
    let mut pidl = std::ptr::null_mut();
    if SHParseDisplayName(&HSTRING::from(target), None, &mut pidl, 0, None).is_err() {
        return;
    }
    let menu: Option<IContextMenu> = if item.is_some() {
        let mut child = std::ptr::null_mut();
        SHBindToParent::<IShellFolder>(pidl, Some(&mut child)).ok().and_then(|f| f.GetUIObjectOf(hwnd, &[child as *const _], None).ok())
    } else {
        SHBindToObject::<Option<&IShellFolder>, Option<&IBindCtx>, IShellFolder>(None, pidl, None).ok().and_then(|f| f.CreateViewObject(hwnd).ok())
    };
    if let (Some(cm), Ok(m)) = (menu, CreatePopupMenu()) {
        if cm.QueryContextMenu(m, 0, 1, 0x7FFF, CMF_NORMAL | CMF_EXPLORE).is_ok() {
            let cmd = crate::menu::track(m, hwnd, pt.x, pt.y, Some(&|sub| unsafe { crate::menu::shell_sub(&cm, sub) })) as i32;
            if cmd > 0 {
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
    }
    CoTaskMemFree(Some(pidl as *const c_void));
}

// ======================= drawing (measured from Windows' File Explorer at 100%) =======================

const TAB: f32 = 40.0; // tab strip
const TOOL: f32 = 88.0; // bottom of the address row
const CMD: f32 = 136.0; // bottom of the command bar
const NAVW: f32 = 158.0;
const LIST_TOP: f32 = 165.0;
const STATUS: f32 = 24.0;
// column left edges and the right edge of the last one, like Explorer's defaults
/// Column left edges (Name, Date modified, Type, Size) and the right edge of the last: Explorer's
/// defaults, changed by dragging a divider in the header.
static COLX: std::sync::Mutex<[f32; 5]> = std::sync::Mutex::new([174.0, 432.0, 576.0, 696.0, 776.0]);
/// Home's columns, measured from Windows' (Name text at 251, Date accessed at 474).
static HOME_COLX: std::sync::Mutex<[f32; 5]> = std::sync::Mutex::new([235.0, 462.0, 577.0, 693.0, 800.0]);
const COL_NAMES: [&str; 4] = ["Name", "Date modified", "Type", "Size"];
const HOME_COL_NAMES: [&str; 4] = ["Name", "Date accessed", "Account", "Activity"];
/// The window is showing Home (set when a folder loads): Home's own columns and layout apply.
static ON_HOME: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
/// Home's chips: 0 Recent, 1 Favorites, 2 Shared.
static HOME_TAB: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
/// How far Home's list sits below a folder's (the Recommended cards and the chips above it).
const HOME_EXTRA: f32 = 322.0;
fn colx() -> std::sync::MutexGuard<'static, [f32; 5]> {
    if ON_HOME.load(Relaxed) { HOME_COLX.lock().unwrap() } else { COLX.lock().unwrap() }
}
fn cols() -> [(&'static str, f32); 4] {
    let c = *colx();
    let n = if ON_HOME.load(Relaxed) { HOME_COL_NAMES } else { COL_NAMES };
    [(n[0], c[0]), (n[1], c[1]), (n[2], c[2]), (n[3], c[3])]
}
fn cols_end() -> f32 {
    colx()[4]
}
/// The extra drop of the list on Home in the details view (0 elsewhere).
fn extra(ui: &Ui) -> f32 {
    if ui.path == HOME && eff_view(ui) == 0 { HOME_EXTRA } else { 0.0 }
}

/// Drag divider `k` (1..=4: the right edge of column k-1) to `x`: that column takes the width it is
/// given (never under 50) and every column after it moves along, as in Windows.
pub fn resize_col(c: &mut [f32; 5], k: usize, x: f32) {
    let new = x.max(c[k - 1] + 50.0);
    let d = new - c[k];
    for v in c.iter_mut().skip(k) {
        *v += d;
    }
}

/// The header divider within 5 px of `x`, if any.
fn divider_at(x: f32) -> Option<usize> {
    let c = *colx();
    (1..=4).find(|&k| (x - c[k]).abs() <= 5.0)
}

/// "C:\Users\me" -> [("This PC", "This PC"), ("Windows (C:)", "C:\"), ("Users", "C:\Users"), ("me", "C:\Users\me")]
pub fn crumbs(path: &str, drive_label: impl Fn(&str) -> String) -> Vec<(String, String)> {
    if path == HOME {
        return vec![(HOME.to_string(), HOME.to_string())];
    }
    let mut out = vec![(THIS_PC.to_string(), THIS_PC.to_string())];
    if path == THIS_PC {
        return out;
    }
    let mut acc = String::new();
    for (i, part) in path.split('\\').filter(|p| !p.is_empty()).enumerate() {
        if i == 0 {
            acc = format!("{part}\\");
            out.push((drive_label(&acc), acc.clone()));
        } else {
            acc = std::path::Path::new(&acc).join(part).display().to_string();
            out.push((part.to_string(), acc.clone()));
        }
    }
    out
}

/// What Windows shows for a file in the preview pane: its thumbnail (pictures, videos, PDFs...) or
/// its big icon, fitted into `side` pixels. Returns width, height and premultiplied BGRA pixels.
unsafe fn thumb(path: &str, side: i32) -> Option<(u32, u32, Vec<u8>)> {
    image(path, side, SIIGBF_THUMBNAILONLY).or_else(|| image(path, side, SIIGBF_RESIZETOFIT)) // the real picture if it has one, else its icon
}

pub(crate) unsafe fn image(path: &str, side: i32, flags: SIIGBF) -> Option<(u32, u32, Vec<u8>)> {
    let item: IShellItem = SHCreateItemFromParsingName(&HSTRING::from(path), None).ok()?;
    let f: IShellItemImageFactory = windows::core::Interface::cast(&item).ok()?;
    let hbm = f.GetImage(SIZE { cx: side, cy: side }, flags).ok()?;
    let wic: IWICImagingFactory = CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER).ok()?;
    let bmp = wic.CreateBitmapFromHBITMAP(hbm, HPALETTE::default(), WICBitmapUsePremultipliedAlpha);
    let _ = DeleteObject(hbm.into());
    let conv = wic.CreateFormatConverter().ok()?;
    conv.Initialize(&bmp.ok()?, &GUID_WICPixelFormat32bppPBGRA, WICBitmapDitherTypeNone, None, 0.0, WICBitmapPaletteTypeCustom).ok()?;
    let (mut w_, mut h_) = (0, 0);
    conv.GetSize(&mut w_, &mut h_).ok()?;
    let mut px = vec![0u8; (w_ * h_ * 4) as usize];
    conv.CopyPixels(std::ptr::null(), w_ * 4, &mut px).ok()?;
    // pictures without transparency come back with an empty alpha channel: make those opaque. A
    // picture that is all zeros has nothing in it at all (fully transparent) and is left that way,
    // instead of being turned into a black square.
    if px.chunks(4).all(|p| p[3] == 0) && px.iter().any(|v| *v != 0) {
        px.chunks_mut(4).for_each(|p| p[3] = 255);
    }
    Some((w_, h_, px))
}

fn drive_label(root: &str) -> String {
    drives().into_iter().find(|d| d.name.ends_with(&format!("({})", &root[..2]))).map(|d| d.name).unwrap_or_else(|| root.to_string())
}

unsafe fn draw(ui: &mut Ui, cw: f32, ch: f32, maximized: bool) -> windows::core::Result<()> {
    let Some((rt, dw)) = ui.gfx.clone() else { return Ok(()) };
    let mut hits = Vec::new();
    rt.Clear(Some(&rgb(0x191919)));
    let b = |c: u32| rt.CreateSolidColorBrush(&rgb(c), None);
    let white = b(0xFFFFFF)?;
    let dim = b(0xC5C5C5)?;
    let off = b(0x6B6B6B)?;
    let fmt = |size: f32, family: PCWSTR| -> windows::core::Result<IDWriteTextFormat> {
        let t = dw.CreateTextFormat(family, None, DWRITE_FONT_WEIGHT_NORMAL, DWRITE_FONT_STYLE_NORMAL, DWRITE_FONT_STRETCH_NORMAL, size, w!("en-us"))?;
        t.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER)?;
        t.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP)?;
        let trim = DWRITE_TRIMMING { granularity: DWRITE_TRIMMING_GRANULARITY_CHARACTER, ..Default::default() };
        t.SetTrimming(&trim, &dw.CreateEllipsisTrimmingSign(&t)?)?;
        Ok(t)
    };
    let body = fmt(12.0, w!("Segoe UI Variable Text"))?;
    let body14 = fmt(14.0, w!("Segoe UI Variable Text"))?;
    let icons = fmt(14.0, w!("Segoe Fluent Icons"))?;
    icons.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_CENTER)?;
    let icons12 = fmt(12.0, w!("Segoe Fluent Icons"))?;
    icons12.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_CENTER)?;
    let icons10 = fmt(10.0, w!("Segoe Fluent Icons"))?;
    icons10.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_CENTER)?;
    let ui9 = fmt(12.0, w!("Segoe UI"))?; // the list, tree and status bar are classic controls: Segoe UI 9pt, GDI spacing
    let right = fmt(12.0, w!("Segoe UI"))?;
    right.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_TRAILING)?;
    let txt = |s: &str, f: &IDWriteTextFormat, r: D2D_RECT_F, br: &ID2D1SolidColorBrush| rt.DrawText(&utf16(s), f, &r, br, D2D1_DRAW_TEXT_OPTIONS_CLIP, DWRITE_MEASURING_MODE_NATURAL);
    let gtxt = |s: &str, f: &IDWriteTextFormat, r: D2D_RECT_F, br: &ID2D1SolidColorBrush| rt.DrawText(&utf16(s), f, &r, br, D2D1_DRAW_TEXT_OPTIONS_CLIP, DWRITE_MEASURING_MODE_GDI_CLASSIC);
    let ico = |cp: u32, f: &IDWriteTextFormat, r: D2D_RECT_F, br: &ID2D1SolidColorBrush| rt.DrawText(&glyph(cp), f, &r, br, D2D1_DRAW_TEXT_OPTIONS_NONE, DWRITE_MEASURING_MODE_NATURAL);
    let width = |s: &str, f: &IDWriteTextFormat| -> f32 {
        dw.CreateTextLayout(&utf16(s), f, 2000.0, 40.0).ok().map(|l| { let mut m = DWRITE_TEXT_METRICS::default(); let _ = l.GetMetrics(&mut m); m.widthIncludingTrailingWhitespace }).unwrap_or(40.0)
    };
    let hover = ui.hover;
    let bp = D2D1_BITMAP_PROPERTIES {
        pixelFormat: D2D1_PIXEL_FORMAT { format: DXGI_FORMAT_B8G8R8A8_UNORM, alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED },
        dpiX: 96.0,
        dpiY: 96.0,
    };
    let icon16 = |ui: &mut Ui, key: &str, path: &str, x: f32, y: f32| {
        if !ui.icons.contains_key(key) {
            // Windows' own 16px icon, made on the worker thread: asking the shell for icons on this thread
            // made the first paint of a folder take 200-700 ms
            ui.icons.insert(key.to_string(), Vec::new());
            want_thumb(format!("i16:{key}"), path.to_string());
        }
        if let Some(px) = ui.icons.get(key).filter(|p| p.len() == 16 * 16 * 4) {
            if let Ok(bm) = rt.CreateBitmap(D2D_SIZE_U { width: 16, height: 16 }, Some(px.as_ptr() as *const c_void), 64, &bp) {
                crate::flyout::draw_icon(&rt, &bm, x, y, 16.0);
            }
        }
    };

    // ---- tab strip, window buttons ----
    let title = tab_title(&ui.path);
    rt.FillRectangle(&rect(0.0, 0.0, cw, TAB), &b(0x0A0A0A)?);
    let n_tabs = ui.tabs.len().max(1);
    let tw = 240f32.min((cw - 8.0 - 138.0 - 44.0) / n_tabs as f32);
    for k in 0..n_tabs {
        let x0 = 8.0 + k as f32 * tw;
        let active = k == ui.tab;
        let path = if active { ui.path.clone() } else { ui.tabs[k].0.clone() };
        if active {
            rt.FillRoundedRectangle(&rrect(rect(x0, 8.0, x0 + tw, TAB + 8.0), 8.0), &b(0x1F1F1F)?);
        } else if matches!(hover, Some(Hit::Tab(h) | Hit::TabX(h)) if h == k) {
            rt.FillRoundedRectangle(&rrect(rect(x0, 8.0, x0 + tw, TAB - 2.0), 6.0), &b(0x151515)?);
        }
        icon16(ui, &format!("tab:{path}"), match path.as_str() { THIS_PC => "shell:MyComputerFolder", HOME => "shell:::{f874310e-b6b7-47dc-bc84-b9e6b38f5903}", c => c }, x0 + 12.0, 16.0);
        txt(&tab_title(&path), &body, rect(x0 + 34.0, 8.0, x0 + tw - 32.0, TAB), if active { &white } else { &dim });
        let close_tab = rect(x0 + tw - 32.0, 12.0, x0 + tw - 4.0, 36.0);
        if hover == Some(Hit::TabX(k)) {
            rt.FillRoundedRectangle(&rrect(close_tab, 4.0), &b(0x2D2D2D)?);
        }
        ico(0xE8BB, &icons10, close_tab, &white);
        hits.push((rect(x0, 8.0, x0 + tw - 32.0, TAB), Hit::Tab(k)));
        hits.push((close_tab, Hit::TabX(k)));
    }
    let plus = rect(8.0 + n_tabs as f32 * tw + 8.0, 10.0, 8.0 + n_tabs as f32 * tw + 36.0, 38.0);
    if hover == Some(Hit::NewTab) {
        rt.FillRoundedRectangle(&rrect(plus, 4.0), &b(0x2D2D2D)?);
    }
    ico(0xE710, &icons10, plus, &white);
    hits.push((plus, Hit::NewTab));
    for (k, cp) in [0xE921u32, if maximized { 0xE923 } else { 0xE922 }, 0xE8BB].iter().enumerate() {
        let r = rect(cw - 46.0 * (3 - k) as f32, 0.0, cw - 46.0 * (2 - k) as f32, 32.0);
        if hover == Some(Hit::Win(k as u8)) {
            rt.FillRectangle(&r, &b(if k == 2 { 0xC42B1C } else { 0x2D2D2D })?);
        }
        ico(*cp, &icons10, r, &white);
        hits.push((r, Hit::Win(k as u8)));
    }

    // ---- address row: back / forward / up / refresh, breadcrumbs, search ----
    rt.FillRectangle(&rect(0.0, TAB, cw, TOOL), &b(0x1F1F1F)?);
    rt.FillRectangle(&rect(0.0, TOOL, cw, TOOL + 1.0), &b(0x3A3A3A)?);
    let enabled = [!ui.back.is_empty(), !ui.fwd.is_empty(), ui.path != THIS_PC, true];
    for (k, (h, cp)) in [(Hit::Back, 0xE72Bu32), (Hit::Forward, 0xE72A), (Hit::Up, 0xE74A), (Hit::Refresh, 0xE72C)].iter().enumerate() {
        let r = rect(9.0 + k as f32 * 48.0, 46.0, 45.0 + k as f32 * 48.0, 82.0);
        if hover == Some(*h) && enabled[k] {
            rt.FillRoundedRectangle(&rrect(r, 4.0), &b(0x2D2D2D)?);
        }
        ico(*cp, &icons, r, if enabled[k] { &white } else { &off });
        hits.push((r, *h));
    }
    let crumb_box = rect(201.0, 48.0, cw - 273.0, 80.0);
    rt.FillRoundedRectangle(&rrect(crumb_box, 4.0), &b(0x2C2C2C)?);
    hits.push((crumb_box, Hit::CrumbBox));
    if !ui.editing {
        ico(if ui.path == HOME { 0xE80F } else { 0xE7F4 }, &icons, rect(crumb_box.left + 8.0, 48.0, crumb_box.left + 36.0, 80.0), &white);
        let mut x = crumb_box.left + 44.0;
        for (i, (label, _)) in crumbs(&ui.path, drive_label).iter().enumerate() {
            // the chevron before each name opens a list of the folders in the one before it, as in Windows
            let cr = rect(x - 3.0, 52.0, x + 19.0, 76.0);
            if hover == Some(Hit::CrumbMenu(i)) {
                rt.FillRoundedRectangle(&rrect(cr, 4.0), &b(0x383838)?);
            }
            ico(0xE76C, &icons10, rect(x, 48.0, x + 16.0, 80.0), &white);
            hits.push((cr, Hit::CrumbMenu(i)));
            x += 24.0;
            let w_ = width(label, &body14);
            if x + w_ > crumb_box.right - 30.0 {
                break;
            }
            let r = rect(x - 6.0, 52.0, x + w_ + 6.0, 76.0);
            if hover == Some(Hit::Crumb(i)) {
                rt.FillRoundedRectangle(&rrect(r, 4.0), &b(0x383838)?);
            }
            txt(label, &body14, rect(x, 48.0, x + w_ + 2.0, 80.0), &white);
            hits.push((r, Hit::Crumb(i)));
            x += w_ + 14.0;
        }
        // and one after the last name: the folders inside the folder you are in
        let n = crumbs(&ui.path, drive_label).len();
        if n > 0 && ui.path != HOME && x + 20.0 < crumb_box.right - 10.0 {
            let cr = rect(x - 3.0, 52.0, x + 19.0, 76.0);
            if hover == Some(Hit::CrumbMenu(n)) {
                rt.FillRoundedRectangle(&rrect(cr, 4.0), &b(0x383838)?);
            }
            ico(0xE76C, &icons10, rect(x, 48.0, x + 16.0, 80.0), &white);
            hits.push((cr, Hit::CrumbMenu(n)));
        }
    }
    let search_box = rect(cw - 265.0, 48.0, cw - 15.0, 80.0);
    rt.FillRoundedRectangle(&rrect(search_box, 4.0), &b(0x2C2C2C)?);
    hits.push((search_box, Hit::Search));
    if ui.filter.is_empty() && !ui.searching {
        txt(&format!("Search {title}"), &body14, rect(search_box.left + 14.0, 48.0, search_box.right - 36.0, 80.0), &dim);
    }
    ico(0xE721, &icons10, rect(search_box.right - 34.0, 48.0, search_box.right - 6.0, 80.0), &white);

    // ---- command bar ----
    rt.FillRectangle(&rect(0.0, CMD - 1.0, cw, CMD), &b(0x3A3A3A)?);
    let in_folder = ui.path != THIS_PC && ui.path != HOME;
    let has_sel = ui.sel.is_some() && in_folder;
    let mut x = 3.0;
    let cmds: [(u8, u32, &str, bool); 10] = [(0, 0xECC8, "New", in_folder), (1, 0xE8C6, "", has_sel), (2, 0xE8C8, "", has_sel), (3, 0xE77F, "", in_folder), (4, 0xE8AC, "", has_sel), (8, 0xE72D, "", has_sel), (5, 0xE74D, "", has_sel), (6, 0xE8CB, "Sort", true), (7, 0xE8FD, "View", true), (9, 0xE712, "", true)];
    for (id, cp, label, on) in cmds {
        let w_ = if label.is_empty() { 44.0 } else { 44.0 + width(label, &body) + 16.0 };
        match id {
            1 => {
                rt.FillRectangle(&rect(x + 3.0, 100.0, x + 4.0, 124.0), &b(0x3A3A3A)?);
                x += 8.0;
            }
            6 => {
                rt.FillRectangle(&rect(x, 100.0, x + 1.0, 124.0), &b(0x3A3A3A)?);
                x += 3.0;
            }
            9 => x += 9.0,
            _ => {}
        }
        let r = rect(x, 94.0, x + w_, 130.0);
        if hover == Some(Hit::Cmd(id)) && on {
            rt.FillRoundedRectangle(&rrect(r, 4.0), &b(0x2D2D2D)?);
        }
        ico(cp, &icons, rect(x + 6.0, 94.0, x + 38.0, 130.0), if on { &white } else { &off });
        if !label.is_empty() {
            txt(label, &body, rect(x + 40.0, 94.0, x + w_, 130.0), if on { &white } else { &off });
            ico(0xE70D, &icons10, rect(x + w_ - 20.0, 94.0, x + w_ - 4.0, 130.0), if on { &dim } else { &off });
        }
        hits.push((r, Hit::Cmd(id)));
        x += w_ + 4.0;
    }

    // ---- Preview switch (right end of the command bar) and the pane itself ----
    let pr = rect(cw - 100.0, 94.0, cw - 8.0, 130.0);
    if hover == Some(Hit::Cmd(10)) {
        rt.FillRoundedRectangle(&rrect(pr, 4.0), &b(0x2D2D2D)?);
    }
    ico(0xE90D, &icons, rect(cw - 97.0, 94.0, cw - 65.0, 130.0), &white);
    txt("Preview", &body, rect(cw - 64.0, 94.0, cw, 130.0), &white);
    hits.push((pr, Hit::Cmd(10)));
    if !ui.no_preview {
        let px0 = cw - 276.0;
        rt.FillRectangle(&rect(px0, CMD, cw, ch - STATUS), &b(0x202020)?);
        rt.FillRectangle(&rect(px0, CMD, px0 + 1.0, ch - STATUS), &b(0x2B2B2B)?);
        let one = selected(ui);
        let target = (one.len() == 1).then(|| ui.entries.get(one[0])).flatten().filter(|e| !e.dir).map(|e| (full(&ui.path, e), e.name.clone()));
        let centered = fmt(12.0, w!("Segoe UI Variable Text"))?;
        centered.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_CENTER)?;
        match target {
            Some((p, name)) => {
                if ui.thumb.as_ref().map(|t| t.0 != p).unwrap_or(true) {
                    ui.thumb = thumb(&p, 240).map(|(w_, h_, px)| (p.clone(), w_, h_, px));
                }
                let mid = (CMD + ch - STATUS) / 2.0;
                if let Some((_, w_, h_, px)) = ui.thumb.as_ref() {
                    if let Ok(bm) = rt.CreateBitmap(D2D_SIZE_U { width: *w_, height: *h_ }, Some(px.as_ptr() as *const c_void), w_ * 4, &bp) {
                        let (x, y) = ((px0 + (276.0 - *w_ as f32) / 2.0).round(), (mid - *h_ as f32 / 2.0).round());
                        rt.DrawBitmap(&bm, Some(&rect(x, y, x + *w_ as f32, y + *h_ as f32)), 1.0, D2D1_BITMAP_INTERPOLATION_MODE_NEAREST_NEIGHBOR, None);
                    }
                }
                txt(&name, &centered, rect(px0 + 12.0, mid + 130.0, cw - 12.0, mid + 160.0), &white);
                // the details Windows shows for one file: type, size, date modified
                if let Some(e) = ui.entries.get(one[0]) {
                    let dim = b(0xA0A0A0)?;
                    for (k, line) in [e.kind.clone(), size_text(e.size), date_text(e.modified)].iter().filter(|l| !l.is_empty()).enumerate() {
                        let y = mid + 162.0 + k as f32 * 20.0;
                        txt(line, &centered, rect(px0 + 12.0, y, cw - 12.0, y + 20.0), &dim);
                    }
                }
            }
            None => txt(if one.len() > 1 { "Select a single file to preview." } else { "Select a file to preview." }, &centered, rect(px0, CMD, cw, ch - STATUS + 6.0), &white),
        }
    }

    // ---- left pane ----
    rt.PushAxisAlignedClip(&rect(0.0, CMD, NAVW, ch - STATUS), D2D1_ANTIALIAS_MODE_ALIASED);
    let places = nav_rows(ui);
    ui.nav = places.clone();
    let nav_h = ch - STATUS - CMD;
    let nav_all = places.len() as f32 * 32.0 + 10.0;
    ui.nav_scroll = ui.nav_scroll.clamp(0.0, (nav_all - nav_h).max(0.0));
    let mut y = CMD + 6.0 - ui.nav_scroll;
    for (i, (label, path, kind, depth)) in places.iter().enumerate() {
        if *kind == 9 {
            rt.FillRectangle(&rect(10.0, y + 15.0, NAVW - 28.0, y + 16.0), &b(0x3A3A3A)?);
            y += 32.0;
            continue;
        }
        let indent = 8.0 * *depth as f32;
        let r = rect(2.0, y, NAVW - 20.0, y + 32.0);
        // a drive lights up while you are somewhere inside it (unless one of your folders is the match)
        let inside = *kind == 2 && ui.path.starts_with(path.as_str()) && !places.iter().any(|(_, p, _, _)| *p == ui.path);
        let on = *path == ui.path || inside;
        if on || hover == Some(Hit::Place(i)) {
            rt.FillRoundedRectangle(&rrect(rect(r.left, r.top + 2.0, r.right, r.bottom - 2.0), 4.0), &b(if on { 0x2D2D2D } else { 0x262626 })?);
        }
        let shell_path = match path.as_str() {
            THIS_PC => "shell:MyComputerFolder",
            HOME => "shell:::{f874310e-b6b7-47dc-bc84-b9e6b38f5903}",
            _ if *kind == 0 && label == "Gallery" => "shell:::{e88865ea-0e1c-4e20-9aa6-edcd0212c87c}",
            other => other,
        };
        // chevrons: This PC, drives and tree folders open and fold here (down when open)
        if path == THIS_PC || *kind == 2 || *kind == 7 {
            let open = if path == THIS_PC { !ui.pc_shut } else { ui.tree_open.contains(path) };
            let cr = rect(8.0 + indent, y, 24.0 + indent, y + 32.0);
            if hover == Some(Hit::Twist(i)) {
                rt.FillRoundedRectangle(&rrect(rect(cr.left - 2.0, y + 6.0, cr.right + 2.0, y + 26.0), 3.0), &b(0x333333)?);
            }
            ico(if open { 0xE70D } else { 0xE76C }, &icons10, cr, &dim);
            if r.bottom > CMD && r.top < ch - STATUS {
                hits.push((rect(cr.left - 2.0, y, cr.right + 2.0, y + 32.0), Hit::Twist(i)));
            }
        } else if *kind == 4 {
            ico(0xE76C, &icons10, rect(8.0, y, 24.0, y + 32.0), &dim);
        }
        let ns_icon = NS_ICONS.lock().unwrap().iter().find(|(t, _)| *kind == 4 && t == path).map(|(_, i)| i.clone());
        let shell_path = ns_icon.as_deref().unwrap_or(shell_path);
        icon16(ui, &format!("place:{label}:{path}"), shell_path, 33.0 + indent, y + 8.0);
        gtxt(label, &ui9, rect(55.0 + indent, y, NAVW - if *kind == 1 { 32.0 } else { 12.0 }, y + 32.0), &white);
        if *kind == 1 {
            ico(0xE842, &icons12, rect(NAVW - 37.0, y, NAVW - 19.0, y + 32.0), &b(0x9F9F9F)?);
        }
        if r.bottom > CMD && r.top < ch - STATUS {
            hits.insert(hits.len().saturating_sub(if path == THIS_PC || *kind == 2 || *kind == 7 { 1 } else { 0 }), (r, Hit::Place(i)));
        }
        y += 32.0;
    }
    rt.PopAxisAlignedClip();
    let bar = b(0x9F9F9F)?;
    if nav_all > nav_h {
        let (t0, t1) = (CMD + 17.0, ch - STATUS - 12.0);
        let (len, at) = ((t1 - t0) * nav_h / nav_all, (t1 - t0) * ui.nav_scroll / nav_all);
        rt.FillRectangle(&rect(NAVW - 11.0, t0 + at, NAVW - 9.0, t0 + at + len), &bar);
    }

    // the list's own area: it stops where the preview pane starts (columns wider than that are cut, as in Explorer)
    let list_r = if ui.no_preview { cw } else { cw - 278.0 };
    rt.PushAxisAlignedClip(&rect(NAVW + 1.0, CMD, list_r, ch), D2D1_ANTIALIAS_MODE_ALIASED);
    // ---- column headers (details view only, as in Explorer) ----
    let ex = extra(ui);
    if ex > 0.0 {
        let dw = ui.gfx.as_ref().map(|g| g.1.clone()).unwrap();
        draw_home_top(ui, &rt, &dw, hover, list_r, &mut hits)?;
    }
    for (i, (name, x0)) in cols().iter().enumerate().filter(|_| eff_view(ui) == 0) {
        let x1 = if i + 1 < 4 { cols()[i + 1].1 } else { cols_end() };
        let r = rect(*x0, CMD + ex + 1.0, x1, LIST_TOP + ex - 4.0);
        gtxt(name, &ui9, rect(x0 + if i == 0 { 16.0 } else { 6.0 }, CMD + ex + 1.0, x1 - 4.0, LIST_TOP + ex - 5.0), &b(if hover == Some(Hit::Column(i)) { 0xFFFFFF } else { 0xDEDEDE })?);
        if ui.sort.0 == i {
            if ex == 0.0 {
                ico(if ui.sort.1 { 0xE70E } else { 0xE70D }, &icons10, rect((x0 + x1) / 2.0 - 8.0, CMD - 2.0, (x0 + x1) / 2.0 + 8.0, CMD + 8.0), &dim);
            }
        }
        rt.FillRectangle(&rect(x1 - 1.0, CMD + ex + 2.0, x1, LIST_TOP + ex - 6.0), &b(0x3A3A3A)?);
        if r.left < list_r {
            hits.push((rect(r.left, r.top, r.right.min(list_r), r.bottom), Hit::Column(i)));
        }
    }

    // ---- rows ----
    let view_bot = ch - STATUS;
    let no_ext = hide_ext();
    let (n_items, lw) = (ui.entries.len(), list_width(ui, cw));
    let total = cell(eff_view(&ui), 0, n_items, lw).1;
    let lt = LIST_TOP + ex;
    ui.geom = (cols()[0].1, lt, lw, view_bot);
    let max = (total - (view_bot - lt)).max(0.0);
    ui.scroll = ui.scroll.clamp(0.0, max);
    ui.scroll_max = max;
    let name_mid = fmt(12.0, w!("Segoe UI Variable Text"))?;
    name_mid.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_CENTER)?;
    // This PC's group heading, above the tiles
    if eff_view(ui) == 3 {
        ico(0xE70D, &icons10, rect(cols()[0].1 - 10.0, CMD + 8.0, cols()[0].1 + 4.0, CMD + 30.0), &dim);
        txt("Devices and drives", &fmt(14.0, w!("Segoe UI Variable Text"))?, rect(cols()[0].1 + 7.0, CMD + 8.0, cw, CMD + 30.0), &white);
    }
    rt.PushAxisAlignedClip(&rect(NAVW + 1.0, lt, list_r, view_bot), D2D1_ANTIALIAS_MODE_ALIASED);
    if ui.entries.is_empty() {
        let empty = if ui.loading { "Working on it..." } else if ex > 0.0 && HOME_TAB.load(Relaxed) == 1 { "After you've favorited some files, we'll show them here." } else if ex > 0.0 && HOME_TAB.load(Relaxed) == 2 { "Files people have shared with you will show up here." } else if ui.filter.is_empty() { "This folder is empty." } else { "No items match your search." };
        txt(empty, &ui9, rect(cols()[0].1 + 16.0, lt + 8.0, cw - 12.0, lt + 36.0), &dim);
    }
    if eff_view(ui) == 0 && !ON_HOME.load(Relaxed) {
        let heads = GROUP_HEADS.with(|g| g.borrow().clone());
        let gfmt = fmt(14.0, w!("Segoe UI Variable Text"))?;
        for (start, label) in heads.iter().filter(|h| h.0 < n_items) {
            let y = lt + cell(0, *start, n_items, lw).0 .1 - GROUP_H - ui.scroll;
            if y + GROUP_H < lt || y > view_bot {
                continue;
            }
            let x = cols()[0].1;
            ico(0xE70D, &icons10, rect(x + 2.0, y + 6.0, x + 16.0, y + 28.0), &dim);
            txt(label, &gfmt, rect(x + 22.0, y + 4.0, x + lw, y + 30.0), &white);
            rt.FillRectangle(&rect(x + 22.0 + 8.0 * label.len() as f32 + 12.0, y + 17.0, x + lw - 8.0, y + 18.0), &b(0x3A3A3A)?);
        }
    }
    for i in 0..ui.entries.len() {
        let ((cx, cy, cwid, chgt), _) = cell(eff_view(&ui), i, n_items, lw);
        let (x, y) = (cols()[0].1 + cx, lt + cy - ui.scroll);
        if y + chgt < lt || y > view_bot {
            continue;
        }
        let e = ui.entries[i].clone();
        let r = rect(x, y, x + cwid, y + chgt);
        let is_sel = ui.sel == Some(i) || ui.more.contains(&i);
        if is_sel || hover == Some(Hit::Row(i)) {
            rt.FillRoundedRectangle(&rrect(rect(r.left, r.top + 1.0, r.right, r.bottom - 1.0), 3.0), &b(if is_sel { 0x383838 } else { 0x2B2B2B })?);
        }
        let p = full(&ui.path, &e);
        let ext = std::path::Path::new(&e.name).extension().map(|x| x.to_string_lossy().to_lowercase()).unwrap_or_default();
        let key = if e.dir { if ui.path == THIS_PC || ui.path == HOME { p.clone() } else { "<dir>".into() } } else if matches!(ext.as_str(), "exe" | "lnk" | "ico" | "url") { p.clone() } else { format!(".{ext}") };
        let shown = if no_ext && !e.dir { std::path::Path::new(&e.name).file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_else(|| e.name.clone()) } else { e.name.clone() };
        if eff_view(ui) == 3 {
            // a drive tile measured from Windows' This PC: 250x52, 48px icon, name, a light bar with a 1px
            // grey edge filled in #0070CB (red when nearly full), "N GB free of M GB"; tiles start 6px lower
            // than list rows because the "Devices and drives" heading sits above them
            let (x, y) = (x, y + 6.0);
            let r = rect(x, y, x + 250.0, y + 52.0);
            if is_sel {
                rt.DrawRectangle(&rect(r.left + 0.5, r.top + 0.5, r.right - 0.5, r.bottom - 0.5), &b(0xFFFFFF)?, 1.0, None);
            }
            let bk = format!("big:{key}");
            take_done(ui);
            if !ui.big.contains_key(&bk) {
                ui.big.insert(bk.clone(), (0, 0, Vec::new()));
                want_thumb(bk.clone(), p.clone());
            }
            if let Some((w_, h_, px)) = ui.big.get(&bk).filter(|b| b.0 > 0) {
                if let Ok(bm) = rt.CreateBitmap(D2D_SIZE_U { width: *w_, height: *h_ }, Some(px.as_ptr() as *const c_void), w_ * 4, &bp) {
                    let (ix, iy) = ((x + 27.0 - *w_ as f32 / 2.0).round(), (y + 20.0 - *h_ as f32 / 2.0).round());
                    rt.DrawBitmap(&bm, Some(&rect(ix, iy, ix + *w_ as f32, iy + *h_ as f32)), 1.0, D2D1_BITMAP_INTERPOLATION_MODE_NEAREST_NEIGHBOR, None);
                }
            }
            gtxt(&shown, &ui9, rect(x + 57.0, y - 1.0, x + 248.0, y + 19.0), &white);
            let used = if e.size > 0 { 1.0 - e.modified as f32 / e.size as f32 } else { 0.0 };
            let bar = rect(x + 56.0, y + 19.0, x + 245.0, y + 32.0);
            rt.FillRectangle(&bar, &b(0xBCBCBC)?);
            let inner = rect(bar.left + 1.0, bar.top + 1.0, bar.right - 1.0, bar.bottom - 1.0);
            rt.FillRectangle(&inner, &b(0xE6E6E6)?);
            rt.FillRectangle(&rect(inner.left, inner.top, inner.left + (inner.right - inner.left) * used.clamp(0.0, 1.0), inner.bottom), &b(if used > 0.9 { 0xDA2626 } else { 0x0070CB })?);
            gtxt(&e.kind, &ui9, rect(x + 57.0, y + 30.0, x + 248.0, y + 50.0), &dim);
            hits.push((r, Hit::Row(i)));
            continue;
        }
        if ui.view == 1 {
            // large icons: the picture itself for pictures, else the 48px icon; name centred underneath
            // ponytail: thumbnails are made as they come into view, on this thread; a folder of big photos stutters once
            let bk = if matches!(ext.as_str(), "png" | "jpg" | "jpeg" | "gif" | "bmp" | "webp" | "ico") { format!("big:{p}") } else { format!("big:{key}") };
            take_done(ui);
            if !ui.big.contains_key(&bk) {
                ui.big.insert(bk.clone(), (0, 0, Vec::new())); // asked for: drawn once it is made
                want_thumb(bk.clone(), p.clone());
            }
            if let Some((w_, h_, px)) = ui.big.get(&bk).filter(|b| b.0 > 0) {
                if let Ok(bm) = rt.CreateBitmap(D2D_SIZE_U { width: *w_, height: *h_ }, Some(px.as_ptr() as *const c_void), w_ * 4, &bp) {
                    let (ix, iy) = ((x + (cwid - *w_ as f32) / 2.0).round(), (y + 6.0 + (48.0 - *h_ as f32) / 2.0).round());
                    rt.DrawBitmap(&bm, Some(&rect(ix, iy, ix + *w_ as f32, iy + *h_ as f32)), 1.0, D2D1_BITMAP_INTERPOLATION_MODE_NEAREST_NEIGHBOR, None);
                }
            }
            txt(&shown, &name_mid, rect(x + 4.0, y + 60.0, x + cwid - 4.0, y + chgt - 2.0), &white);
            hits.push((r, Hit::Row(i)));
            continue;
        }
        if ui.view == 2 {
            icon16(ui, &key, &p, x + 4.0, y + 4.0);
            gtxt(&shown, &ui9, rect(x + 24.0, y, x + cwid - 6.0, y + chgt), &white);
            hits.push((r, Hit::Row(i)));
            continue;
        }
        if ex > 0.0 {
            // Home: the file's 32px icon, its name over its folder, when you opened it
            let ik = format!("i32:{p}");
            take_done(ui);
            if !ui.big.contains_key(&ik) {
                ui.big.insert(ik.clone(), (0, 0, Vec::new()));
                want_thumb(ik.clone(), p.clone());
            }
            if let Some((w_, h_, px)) = ui.big.get(&ik).filter(|x| x.0 > 0) {
                if let Ok(bm) = rt.CreateBitmap(D2D_SIZE_U { width: *w_, height: *h_ }, Some(px.as_ptr() as *const c_void), w_ * 4, &bp) {
                    let (ix, iy) = ((cols()[0].1 + 20.0 + (32.0 - *w_ as f32) / 2.0).round(), (y + 6.0 + (32.0 - *h_ as f32) / 2.0).round());
                    rt.DrawBitmap(&bm, Some(&rect(ix, iy, ix + *w_ as f32, iy + *h_ as f32)), 1.0, D2D1_BITMAP_INTERPOLATION_MODE_NEAREST_NEIGHBOR, None);
                }
            }
            gtxt(&shown, &ui9, rect(cols()[0].1 + 60.0, y + 4.0, cols()[1].1 - 8.0, y + 22.0), &white);
            gtxt(&e.kind, &ui9, rect(cols()[0].1 + 60.0, y + 21.0, cols()[1].1 - 8.0, y + 40.0), &dim);
            gtxt(&date_text(e.modified), &ui9, rect(cols()[1].1 + 6.0, y, cols()[2].1 - 8.0, y + 44.0), &dim);
            hits.push((r, Hit::Row(i)));
            continue;
        }
        icon16(ui, &key, &p, cols()[0].1 + 4.0, y + 6.0);
        gtxt(&shown, &ui9, rect(cols()[0].1 + 24.0, y, cols()[1].1 - 30.0, y + ROW), &white);
        if let Some((g, c)) = cloud_status(e.attrs) {
            ico(g as u32, &icons10, rect(cols()[1].1 - 26.0, y, cols()[1].1 - 10.0, y + ROW), &b(c)?);
        }
        gtxt(&date_text(e.modified), &ui9, rect(cols()[1].1 + 6.0, y, cols()[2].1 - 8.0, y + ROW), &dim);
        gtxt(&e.kind, &ui9, rect(cols()[2].1 + 6.0, y, cols()[3].1 - 8.0, y + ROW), &dim);
        if !e.dir && ex == 0.0 {
            gtxt(&size_text(e.size), &right, rect(cols()[3].1, y, cols_end() - 12.0, y + ROW), &dim);
        }
        hits.push((r, Hit::Row(i)));
    }
    rt.PopAxisAlignedClip();
    if let Some((x0, y0, x1, y1)) = ui.band {
        // Windows' selection rectangle: accent edge over a light accent wash
        let r = rect(x0.min(x1), y0.min(y1) - ui.scroll, x0.max(x1), y0.max(y1) - ui.scroll);
        rt.FillRectangle(&r, &rt.CreateSolidColorBrush(&D2D1_COLOR_F { r: 0.0, g: 0.47, b: 0.84, a: 0.25 }, None)?);
        rt.DrawRectangle(&rect(r.left + 0.5, r.top + 0.5, r.right - 0.5, r.bottom - 0.5), &b(0x0078D4)?, 1.0, None);
    }
    rt.PopAxisAlignedClip(); // the list area

    if max > 0.0 {
        let all = total;
        let (t0, t1) = (lt + 4.0, view_bot - 12.0);
        let (len, at) = ((t1 - t0) * (view_bot - lt) / all, (t1 - t0) * ui.scroll / all);
        let x = list_r - 10.0;
        rt.FillRectangle(&rect(x, t0 + at, x + 2.0, t0 + at + len), &bar);
    }

    // ---- status bar ----
    rt.FillRectangle(&rect(0.0, ch - STATUS, cw, ch), &b(0x1C1C1C)?);
    let n = ui.entries.len();
    let mut status = format!("{n} item{}  |", if n == 1 { "" } else { "s" });
    let k = selected(ui).len();
    if k > 0 {
        status.push_str(&format!("  {k} item{} selected  |", if k == 1 { "" } else { "s" }));
    }
    // the view this list is in (details), marked like Explorer's two corner buttons
    // Explorer's two corner buttons: Details and Large icons; the current one outlined, both clickable
    let vb = rect(cw - 50.0, ch - STATUS + 1.0, cw - 28.0, ch - 1.0);
    let ib = rect(cw - 27.0, ch - STATUS + 1.0, cw - 5.0, ch - 1.0);
    let on = if ui.view == 1 { ib } else { vb };
    if ui.view != 2 {
        rt.DrawRectangle(&rect(on.left + 0.5, on.top + 0.5, on.right - 0.5, on.bottom - 0.5), &b(0x9F9F9F)?, 1.0, None);
    }
    ico(0xE8FD, &icons10, vb, &white);
    ico(0xE91B, &icons10, ib, &white);
    hits.push((vb, Hit::Cmd(30)));
    hits.push((ib, Hit::Cmd(31)));
    gtxt(&status, &ui9, rect(14.0, ch - STATUS, cw - 80.0, ch), &white);
    ui.hits = hits;
    Ok(())
}

unsafe fn paint(hwnd: HWND) {
    let t0 = std::time::Instant::now();
    paint_inner(hwnd);
    crate::flyout::paint_log("files", t0);
}

unsafe fn paint_inner(hwnd: HWND) {
    let mut ps = PAINTSTRUCT::default();
    let hdc = BeginPaint(hwnd, &mut ps);
    let mut rc = RECT::default();
    let _ = GetClientRect(hwnd, &mut rc);
    let params = BP_PAINTPARAMS { cbSize: size_of::<BP_PAINTPARAMS>() as u32, dwFlags: BPPF_ERASE, ..Default::default() };
    let mut mem = HDC::default();
    let pb = BeginBufferedPaint(hdc, &rc, BPBF_TOPDOWNDIB, Some(&params), &mut mem);
    if !mem.is_invalid() {
        let dpi = GetDpiForWindow(hwnd) as f32;
        UI.with(|u| {
            let mut ui = u.borrow_mut();
            if ui.gfx.is_none() {
                ui.gfx = make_gfx().ok();
            }
            if let Some((rt, _)) = ui.gfx.clone() {
                let _ = rt.BindDC(mem, &rc);
                rt.SetDpi(dpi, dpi);
                rt.BeginDraw();
                let max = IsZoomed(hwnd).as_bool();
                let _ = draw(&mut ui, rc.right as f32 * 96.0 / dpi, rc.bottom as f32 * 96.0 / dpi, max);
                let _ = rt.EndDraw(None, None);
            }
        });
        let _ = BufferedPaintSetAlpha(pb, None, 255);
        let _ = EndBufferedPaint(pb, true);
    }
    let _ = EndPaint(hwnd, &ps);
}

unsafe fn make_gfx() -> windows::core::Result<(ID2D1DCRenderTarget, IDWriteFactory)> {
    let f: ID2D1Factory = D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None)?;
    let props = D2D1_RENDER_TARGET_PROPERTIES {
        pixelFormat: D2D1_PIXEL_FORMAT { format: DXGI_FORMAT_B8G8R8A8_UNORM, alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED },
        r#type: crate::flyout::rt_type(),
        ..Default::default()
    };
    let rt = f.CreateDCRenderTarget(&props)?;
    crate::flyout::crisp_text(&rt);
    rt.SetTextAntialiasMode(D2D1_TEXT_ANTIALIAS_MODE_CLEARTYPE); // opaque window, so text can match Explorer's
    Ok((rt, DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED)?))
}

// ======================= window =======================

fn hit(x: f32, y: f32) -> Option<Hit> {
    // try_borrow: asked while the state is in use, the answer is "nothing there" rather than a panic
    UI.with(|u| u.try_borrow().ok().and_then(|ui| ui.hits.iter().rev().find(|(r, _)| x >= r.left && x < r.right && y >= r.top && y < r.bottom).map(|(_, h)| *h)))
}

unsafe extern "system" fn edit_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if msg == WM_KEYDOWN && wp.0 == VK_RETURN.0 as usize {
        let n = GetWindowTextLengthW(hwnd);
        let mut buf = vec![0u16; n as usize + 1];
        GetWindowTextW(hwnd, &mut buf);
        let p = String::from_utf16_lossy(&buf[..n as usize]).trim().trim_matches('"').to_string();
        UI.with(|u| {
            let mut ui = u.borrow_mut();
            match ui.renaming.take() {
                Some(i) => {
                    if let Some(e) = ui.entries.get(i).cloned() {
                        if !p.is_empty() && p != e.name {
                            let (from, to) = (full(&ui.path, &e), std::path::Path::new(&ui.path).join(&p).display().to_string());
                            if std::fs::rename(&from, &to).is_ok() {
                                UNDO.lock().unwrap().push(Undo::Rename(from, to));
                            }
                        }
                    }
                    load(&mut ui);
                }
                None => go(&mut ui, p, true),
            }
        });
        let main = HWND(WIN.load(Relaxed) as *mut c_void);
        let _ = SetFocus(Some(main));
        let _ = InvalidateRect(Some(main), None, false);
        return LRESULT(0);
    }
    if msg == WM_CHAR && wp.0 == 13 {
        return LRESULT(0);
    }
    let prev: WNDPROC = std::mem::transmute(EDIT_PROC.load(Relaxed));
    CallWindowProcW(prev, hwnd, msg, wp, lp)
}

pub unsafe extern "system" fn proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    // Re-entered while the window's state is in use: a handler called into Windows (a shell call, a
    // menu, a dialog) and that ran a message loop. Touching the state again would panic and close the
    // window, so this message gets default handling instead.
    if UI.with(|u| u.try_borrow_mut().is_err()) && !matches!(msg, WM_NCCREATE | WM_CREATE | WM_NCDESTROY | WM_DESTROY) {
        return DefWindowProcW(hwnd, msg, wp, lp);
    }
    let s = GetDpiForWindow(hwnd) as f32 / 96.0;
    let dips = |lp: LPARAM| ((lp.0 & 0xFFFF) as i16 as f32 / s, ((lp.0 >> 16) & 0xFFFF) as i16 as f32 / s);
    let redraw = || {
        let _ = InvalidateRect(Some(hwnd), None, false);
    };
    match msg {
        WM_CREATE => {
            let inst = windows::Win32::System::LibraryLoader::GetModuleHandleW(None).map(|m| HINSTANCE(m.0)).ok();
            let e = CreateWindowExW(WINDOW_EX_STYLE(0), w!("EDIT"), w!(""), WS_CHILD | WINDOW_STYLE(ES_AUTOHSCROLL as u32), 0, 0, 10, 10, Some(hwnd), None, inst, None).unwrap_or_default();
            let se = CreateWindowExW(WINDOW_EX_STYLE(0), w!("EDIT"), w!(""), WS_CHILD | WINDOW_STYLE(ES_AUTOHSCROLL as u32), 0, 0, 10, 10, Some(hwnd), None, inst, None).unwrap_or_default();
            // the address box suggests folders and paths as you type (Windows' own autocomplete list)
            let _ = windows::Win32::UI::Shell::SHAutoComplete(e, windows::Win32::UI::Shell::SHACF_FILESYS_DIRS | windows::Win32::UI::Shell::SHACF_FILESYSTEM | windows::Win32::UI::Shell::SHACF_AUTOSUGGEST_FORCE_ON | windows::Win32::UI::Shell::SHACF_AUTOAPPEND_FORCE_OFF);
            SEARCH.store(se.0 as isize, Relaxed);
            let font = CreateFontW(-(13.0 * s) as i32, 0, 0, 0, 400, 0, 0, 0, DEFAULT_CHARSET, OUT_DEFAULT_PRECIS, CLIP_DEFAULT_PRECIS, CLEARTYPE_QUALITY, 0, w!("Segoe UI Variable Text"));
            SendMessageW(e, WM_SETFONT, Some(WPARAM(font.0 as usize)), Some(LPARAM(1)));
            SendMessageW(se, WM_SETFONT, Some(WPARAM(font.0 as usize)), Some(LPARAM(1)));
            EDIT_PROC.store(SetWindowLongPtrW(e, GWLP_WNDPROC, edit_proc as *const () as usize as isize), Relaxed);
            EDIT.store(e.0 as isize, Relaxed);
        }
        WM_SIZE => {
            let mut rc = RECT::default();
            let _ = GetClientRect(hwnd, &mut rc);
            let cwd = rc.right as f32 / s;
            let px = |v: f32| (v * s) as i32;
            if UI.with(|u| u.borrow().renaming.is_none()) {
                let _ = SetWindowPos(HWND(EDIT.load(Relaxed) as *mut c_void), None, px(213.0), px(55.0), px(cwd - 273.0 - 225.0), px(19.0), SWP_NOZORDER);
            }
            let _ = SetWindowPos(HWND(SEARCH.load(Relaxed) as *mut c_void), None, px(cwd - 251.0), px(55.0), px(200.0), px(19.0), SWP_NOZORDER);
            redraw();
        }
        WM_CTLCOLOREDIT => {
            let dc = HDC(wp.0 as *mut c_void);
            SetTextColor(dc, COLORREF(0xFFFFFF));
            SetBkColor(dc, COLORREF(0x2C2C2C));
            thread_local! { static BR: HBRUSH = unsafe { CreateSolidBrush(COLORREF(0x2C2C2C)) }; }
            return LRESULT(BR.with(|b| b.0 as isize));
        }
        // our own frame: the tab strip is the title bar, like Explorer's
        WM_NCCALCSIZE if wp.0 == 1 => {
            if IsZoomed(hwnd).as_bool() {
                let p = &mut *(lp.0 as *mut NCCALCSIZE_PARAMS);
                let f = GetSystemMetrics(SM_CXSIZEFRAME) + GetSystemMetrics(SM_CXPADDEDBORDER);
                p.rgrc[0].left += f;
                p.rgrc[0].top += f;
                p.rgrc[0].right -= f;
                p.rgrc[0].bottom -= f;
            }
            return LRESULT(0);
        }
        WM_NCHITTEST => {
            let mut pt = POINT { x: (lp.0 & 0xFFFF) as i16 as i32, y: ((lp.0 >> 16) & 0xFFFF) as i16 as i32 };
            let _ = ScreenToClient(hwnd, &mut pt);
            let mut rc = RECT::default();
            let _ = GetClientRect(hwnd, &mut rc);
            let e = (6.0 * s) as i32;
            if !IsZoomed(hwnd).as_bool() {
                let (l, t, r, bt) = (pt.x < e, pt.y < e, pt.x >= rc.right - e, pt.y >= rc.bottom - e);
                let code = match (l, t, r, bt) {
                    (true, true, _, _) => HTTOPLEFT,
                    (_, true, true, _) => HTTOPRIGHT,
                    (true, _, _, true) => HTBOTTOMLEFT,
                    (_, _, true, true) => HTBOTTOMRIGHT,
                    (true, ..) => HTLEFT,
                    (_, true, ..) => HTTOP,
                    (_, _, true, _) => HTRIGHT,
                    (.., true) => HTBOTTOM,
                    _ => HTCLIENT,
                };
                if code != HTCLIENT {
                    return LRESULT(code as isize);
                }
            }
            let (x, y) = (pt.x as f32 / s, pt.y as f32 / s);
            if y < TAB && hit(x, y).is_none() {
                return LRESULT(HTCAPTION as isize);
            }
            return LRESULT(HTCLIENT as isize);
        }
        WM_COMMAND => {
            // notifications from the two text boxes
            let (code, ctl) = ((wp.0 >> 16) as u32 & 0xFFFF, lp.0);
            if ctl == SEARCH.load(Relaxed) {
                let se = HWND(ctl as *mut c_void);
                if code == 0x0300 {
                    // EN_CHANGE: filter as you type
                    let n = GetWindowTextLengthW(se);
                    let mut buf = vec![0u16; n as usize + 1];
                    GetWindowTextW(se, &mut buf);
                    UI.with(|u| {
                        // changing folders clears this box from inside a borrow: nothing to do then
                        if let Ok(mut ui) = u.try_borrow_mut() {
                            ui.filter = String::from_utf16_lossy(&buf[..n as usize]);
                            refilter(&mut ui);
                            ui.scroll = 0.0;
                        }
                    });
                } else if code == 0x0200 {
                    // EN_KILLFOCUS: an empty box goes back to showing "Search <folder>"
                    UI.with(|u| {
                        if let Ok(mut ui) = u.try_borrow_mut() {
                            ui.searching = false;
                        }
                    });
                    if GetWindowTextLengthW(se) == 0 {
                        let _ = ShowWindow(se, SW_HIDE);
                    }
                }
                redraw();
            } else if ctl == EDIT.load(Relaxed) && code == 0x0200 {
                let _ = ShowWindow(HWND(ctl as *mut c_void), SW_HIDE);
                UI.with(|u| {
                    if let Ok(mut ui) = u.try_borrow_mut() {
                        ui.editing = false;
                        ui.renaming = None;
                    }
                });
                redraw();
            }
        }
        WM_MOUSEMOVE if UI.with(|u| u.try_borrow().map(|ui| ui.band.is_some()).unwrap_or(false)) => {
            let (x, y) = dips(lp);
            UI.with(|u| {
                let mut ui = u.borrow_mut();
                let sc = ui.scroll;
                if let Some(b) = ui.band.as_mut() {
                    b.2 = x;
                    b.3 = y + sc;
                }
                let (x0, y0, x1, y1) = ui.band.unwrap();
                let (lx, lt, lw, _) = ui.geom;
                let v = eff_view(&ui);
                let n = ui.entries.len();
                // every item the rectangle touches (list coordinates: before scrolling)
                let picked: Vec<usize> = (0..n).filter(|&i| {
                    let ((cx, cy, cw_, ch_), _) = cell(v, i, n, lw);
                    let (ix0, iy0) = (lx + cx, lt + cy);
                    ix0 < x0.max(x1) && ix0 + cw_.min(if v == 0 { 260.0 } else { cw_ }) > x0.min(x1) && iy0 < y0.max(y1) && iy0 + ch_ > y0.min(y1)
                }).collect();
                ui.sel = picked.first().copied();
                ui.more = picked.into_iter().skip(1).collect();
            });
            redraw();
            return LRESULT(0);
        }
        WM_MOUSEMOVE if wp.0 & 1 != 0 && UI.with(|u| u.try_borrow().map(|ui| ui.press.is_some()).unwrap_or(false)) => {
            let (x, y) = dips(lp);
            let start = UI.with(|u| u.borrow().press).unwrap();
            if (x - start.0).abs() > 5.0 || (y - start.1).abs() > 5.0 {
                // far enough: drag the selected items (worked out first - nothing may stay borrowed while
                // Windows runs the drag)
                let paths: Vec<String> = UI.with(|u| {
                    let mut ui = u.borrow_mut();
                    ui.press = None;
                    selected(&ui).iter().filter_map(|&i| ui.entries.get(i).map(|e| full(&ui.path, e))).filter(|p| std::path::Path::new(p).exists()).collect()
                });
                if !paths.is_empty() {
                    drag_out(hwnd, &paths);
                    UI.with(|u| load(&mut u.borrow_mut()));
                    redraw();
                }
            }
            return LRESULT(0);
        }
        WM_MOUSEMOVE => {
            let (x, y) = dips(lp);
            if let Some(k) = UI.with(|u| u.borrow().col_drag) {
                resize_col(&mut colx(), k, x);
                redraw();
                return LRESULT(0);
            }
            let h = hit(x, y);
            // dragging a tab: it swaps places with the one under the pointer
            if wp.0 & 0x1 != 0 {
                if let (Some(from), Some(Hit::Tab(to) | Hit::TabX(to))) = (UI.with(|u| u.borrow().tab_drag), h) {
                    if from != to {
                        UI.with(|u| { let mut ui = u.borrow_mut(); move_tab(&mut ui, from, to); ui.tab_drag = Some(to); });
                        redraw();
                    }
                }
            }
            if UI.with(|u| std::mem::replace(&mut u.borrow_mut().hover, h) != h) {
                let mut tme = TRACKMOUSEEVENT { cbSize: size_of::<TRACKMOUSEEVENT>() as u32, dwFlags: TME_LEAVE, hwndTrack: hwnd, dwHoverTime: 0 };
                let _ = TrackMouseEvent(&mut tme);
                // a file's details as a tooltip after the mouse rests on it for a moment, as in Windows
                crate::flyout::tooltip(hwnd, None, false);
                let _ = KillTimer(Some(hwnd), T_TIP);
                if matches!(h, Some(Hit::Row(_))) {
                    SetTimer(Some(hwnd), T_TIP, 600, None);
                }
                redraw();
            }
        }
        WM_MOUSELEAVE => {
            crate::flyout::tooltip(hwnd, None, false);
            let _ = KillTimer(Some(hwnd), T_TIP);
            UI.with(|u| u.borrow_mut().hover = None);
            redraw();
        }
        WM_MOUSEWHEEL => {
            let d = ((wp.0 >> 16) & 0xFFFF) as i16 as f32 / 120.0;
            let mut pt = POINT { x: (lp.0 & 0xFFFF) as i16 as i32, y: ((lp.0 >> 16) & 0xFFFF) as i16 as i32 };
            let _ = ScreenToClient(hwnd, &mut pt);
            let over_nav = (pt.x as f32 / s) < NAVW;
            UI.with(|u| {
                let mut ui = u.borrow_mut();
                if over_nav {
                    ui.nav_scroll -= d * 96.0;
                } else {
                    // glide there like Windows does, instead of jumping three rows at once
                    let goal = (ui.scroll_goal.unwrap_or(ui.scroll) - d * ROW * 3.0).clamp(0.0, ui.scroll_max);
                    ui.scroll_goal = Some(goal);
                }
            });
            SetTimer(Some(hwnd), T_GLIDE, 8, None);
            redraw();
        }
        WM_SETCURSOR if (lp.0 & 0xFFFF) as u32 == HTCLIENT => {
            // the resize arrows over a column divider, as in Explorer
            let mut pt = POINT::default();
            let _ = GetCursorPos(&mut pt);
            let _ = ScreenToClient(hwnd, &mut pt);
            let (x, y) = (pt.x as f32 / s, pt.y as f32 / s);
            let details = UI.with(|u| u.try_borrow().map(|ui| eff_view(&ui) == 0).unwrap_or(false));
            let ex = UI.with(|u| u.try_borrow().map(|ui| extra(&ui)).unwrap_or(0.0));
            if details && (CMD + ex..LIST_TOP + ex).contains(&y) && divider_at(x).is_some() {
                let _ = SetCursor(LoadCursorW(None, IDC_SIZEWE).ok());
                return LRESULT(1);
            }
            return DefWindowProcW(hwnd, msg, wp, lp);
        }
        WM_LBUTTONDOWN if {
            let (x, y) = dips(lp);
            let ex = UI.with(|u| u.try_borrow().map(|ui| extra(&ui)).unwrap_or(0.0));
            UI.with(|u| u.try_borrow().map(|ui| eff_view(&ui) == 0).unwrap_or(false)) && (CMD + ex..LIST_TOP + ex).contains(&y) && divider_at(x).is_some()
        } => {
            let (x, _) = dips(lp);
            let k = divider_at(x);
            UI.with(|u| u.borrow_mut().col_drag = k);
            SetCapture(hwnd);
        }
        WM_DROPFILES => {
            let drop = HDROP(wp.0 as *mut c_void);
            let n = DragQueryFileW(drop, u32::MAX, None);
            let mut files = Vec::new();
            for i in 0..n {
                let mut buf = [0u16; 1024];
                let len = DragQueryFileW(drop, i, Some(&mut buf)) as usize;
                files.push(String::from_utf16_lossy(&buf[..len]));
            }
            let mut pt = POINT::default();
            let _ = DragQueryPoint(drop, &mut pt);
            DragFinish(drop);
            let (x, y) = (pt.x as f32 / s, pt.y as f32 / s);
            // a folder under the pointer takes them; else the folder on screen
            let dest = UI.with(|u| {
                let ui = u.borrow();
                let over = ui.hits.iter().rev().find(|(r, _)| x >= r.left && x < r.right && y >= r.top && y < r.bottom).map(|(_, h)| *h);
                match over {
                    Some(Hit::Row(i)) => ui.entries.get(i).filter(|e| e.dir).map(|e| full(&ui.path, e)),
                    Some(Hit::Place(i)) => ui.nav.get(i).map(|p| p.1.clone()).filter(|p| std::path::Path::new(p).is_dir()),
                    _ => None,
                }.or_else(|| (ui.path != HOME && ui.path != THIS_PC).then(|| ui.path.clone()))
            });
            if let Some(dest) = dest {
                drop_files(hwnd, &files, &dest, GetKeyState(VK_CONTROL.0 as i32) < 0, GetKeyState(VK_SHIFT.0 as i32) < 0);
                UI.with(|u| load(&mut u.borrow_mut()));
                redraw();
            }
            return LRESULT(0);
        }
        WM_LBUTTONUP if UI.with(|u| u.try_borrow().map(|ui| ui.band.is_some()).unwrap_or(false)) => {
            UI.with(|u| u.borrow_mut().band = None);
            let _ = ReleaseCapture();
            redraw();
        }
        WM_LBUTTONUP if UI.with(|u| u.try_borrow().map(|ui| ui.col_drag.is_some()).unwrap_or(false)) => {
            UI.with(|u| u.borrow_mut().col_drag = None);
            let _ = ReleaseCapture();
            redraw();
        }
        WM_LBUTTONDOWN => {
            let (x, y) = dips(lp);
            let h0 = hit(x, y);
            if !matches!(h0, Some(Hit::CrumbBox | Hit::Search)) {
                let _ = SetFocus(Some(hwnd));
            }
            let mut after: Option<Hit> = None;
            UI.with(|u| {
                let mut ui = u.borrow_mut();
                match h0 {
                    Some(Hit::CrumbMenu(i)) => after = Some(Hit::CrumbMenu(i)),
                    Some(Hit::Crumb(i)) => {
                        if let Some((_, p)) = crumbs(&ui.path, drive_label).get(i).cloned() {
                            go(&mut ui, p, true);
                        }
                    }
                    Some(h @ (Hit::CrumbBox | Hit::Search | Hit::Cmd(_) | Hit::Win(_) | Hit::TabX(_))) => after = Some(h),
                    Some(Hit::Tab(k)) => { switch_tab(&mut ui, k); ui.tab_drag = Some(k); }
                    Some(Hit::NewTab) => new_tab(&mut ui),
                    Some(Hit::Row(i)) => {
                        ui.press = Some((x, y));
                        // pressing on an item that is already selected keeps the selection (to drag them all)
                        if ui.sel == Some(i) || ui.more.contains(&i) {
                            if wp.0 & 0xC == 0 {
                                return;
                            }
                        }
                        let (a, m) = click_select(ui.sel, &ui.more, i, wp.0 & 0x8 != 0, wp.0 & 0x4 != 0);
                        ui.sel = a;
                        ui.more = m;
                    }
                    Some(Hit::Back) => {
                        if let Some(p) = ui.back.pop() {
                            let cur = ui.path.clone();
                            ui.fwd.push(cur);
                            go(&mut ui, p, false);
                        }
                    }
                    Some(Hit::Forward) => {
                        if let Some(p) = ui.fwd.pop() {
                            let cur = ui.path.clone();
                            ui.back.push(cur);
                            go(&mut ui, p, false);
                        }
                    }
                    Some(Hit::Up) => {
                        let p = parent(&ui.path);
                        go(&mut ui, p, true);
                    }
                    Some(Hit::Refresh) => load(&mut ui),
                    Some(Hit::Place(i)) => {
                        if let Some(p) = ui.nav.get(i).map(|p| p.1.clone()) {
                            go(&mut ui, p, true);
                        }
                    }
                    Some(Hit::Rec(k)) => {
                        if let Some(p) = RECENT.lock().unwrap().get(k).map(|r| r.1.clone()) {
                            std::thread::spawn(move || {
                                let _ = windows::Win32::System::Com::CoInitializeEx(None, windows::Win32::System::Com::COINIT_APARTMENTTHREADED);
                                ShellExecuteW(None, w!("open"), &HSTRING::from(p), PCWSTR::null(), PCWSTR::null(), SW_SHOWNORMAL);
                            });
                        }
                    }
                    Some(Hit::HomeTab(k)) => {
                        HOME_TAB.store(k, Relaxed);
                        load(&mut ui);
                    }
                    Some(Hit::Twist(i)) => {
                        if let Some(p) = ui.nav.get(i).map(|p| p.1.clone()) {
                            if p == THIS_PC {
                                ui.pc_shut = !ui.pc_shut;
                            } else if let Some(k) = ui.tree_open.iter().position(|x| *x == p) {
                                ui.tree_open.remove(k);
                            } else {
                                ui.tree_open.push(p);
                            }
                        }
                    }
                    Some(Hit::Column(i)) => {
                        ui.sort = if ui.sort.0 == i { (i, !ui.sort.1) } else { (i, true) };
                        let (c, a) = ui.sort;
                        sort(&mut ui.entries, c, a);
                        ui.sel = None;
                    }
                    None => {
                        ui.sel = None;
                        ui.more.clear();
                        // a press on the list's empty space starts a selection rectangle, as in Explorer
                        let (lx, lt, lw, lb) = ui.geom;
                        if x >= lx && x < lx + lw && y >= lt && y < lb {
                            ui.band = Some((x, y + ui.scroll, x, y + ui.scroll));
                            SetCapture(hwnd);
                        }
                    }
                }
            });
            if let Some(h) = after {
                command(hwnd, h, s);
            }
            redraw();
        }
        WM_MBUTTONUP => {
            // middle-click closes a tab, as in Windows' File Explorer
            let (x, y) = dips(lp);
            if let Some(Hit::Tab(k) | Hit::TabX(k)) = hit(x, y) {
                if UI.with(|u| close_tab(&mut u.borrow_mut(), k)) {
                    let _ = PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0));
                }
                redraw();
            }
            return LRESULT(0);
        }
        WM_LBUTTONUP => {
            // a press on an already-selected item that did not turn into a drag selects just that item
            let (x, y) = dips(lp);
            UI.with(|u| u.borrow_mut().tab_drag = None);
            let h = hit(x, y);
            UI.with(|u| {
                let mut ui = u.borrow_mut();
                if ui.press.take().is_some() && wp.0 & 0xC == 0 {
                    if let Some(Hit::Row(i)) = h {
                        if ui.more.contains(&i) || (ui.sel == Some(i) && !ui.more.is_empty()) {
                            ui.sel = Some(i);
                            ui.more.clear();
                        }
                    }
                }
            });
            redraw();
        }
        WM_LBUTTONDBLCLK => {
            let (x, y) = dips(lp);
            if let Some(Hit::Row(i)) = hit(x, y) {
                UI.with(|u| open(&mut u.borrow_mut(), i));
                redraw();
            }
        }
        WM_RBUTTONUP => {
            let (x, y) = dips(lp);
            // what is under the pointer is worked out BEFORE the state is borrowed: doing it inside
            // borrowed the state twice and ended the program - every right-click closed File Explorer
            let under = hit(x, y);
            let (folder, item) = UI.with(|u| {
                let mut ui = u.borrow_mut();
                let item = match under {
                    Some(Hit::Row(i)) => {
                        ui.sel = Some(i);
                        ui.entries.get(i).map(|e| full(&ui.path, e))
                    }
                    _ => None,
                };
                (ui.path.clone(), item)
            });
            redraw();
            // a recent file on Home: Windows' short menu first (Open, Open file location, Remove from Recent)
            if folder == HOME {
                if let Some(path) = item.clone().filter(|p| std::path::Path::new(p).is_file()) {
                    if let Ok(m) = CreatePopupMenu() {
                        let _ = AppendMenuW(m, MF_STRING, 1, w!("Open"));
                        let _ = AppendMenuW(m, MF_STRING, 2, w!("Open file location"));
                        let _ = AppendMenuW(m, MF_STRING, 3, w!("Remove from Recent"));
                        let _ = AppendMenuW(m, MF_SEPARATOR, 0, None);
                        let _ = AppendMenuW(m, MF_STRING, 4, w!("Show more options"));
                        let mut pt = POINT::default();
                        let _ = GetCursorPos(&mut pt);
                        let cmd = crate::menu::track(m, hwnd, pt.x, pt.y, None) as i32;
                        let _ = DestroyMenu(m);
                        match cmd {
                            1 => {
                                let p = path.clone();
                                std::thread::spawn(move || {
                                    let _ = windows::Win32::System::Com::CoInitializeEx(None, windows::Win32::System::Com::COINIT_APARTMENTTHREADED);
                                    ShellExecuteW(None, w!("open"), &HSTRING::from(p), PCWSTR::null(), PCWSTR::null(), SW_SHOWNORMAL);
                                });
                            }
                            2 => {
                                let dir = std::path::Path::new(&path).parent().map(|d| d.display().to_string()).unwrap_or_default();
                                let name = std::path::Path::new(&path).file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
                                UI.with(|u| {
                                    let mut ui = u.borrow_mut();
                                    go(&mut ui, dir, true);
                                    ui.sel = ui.entries.iter().position(|e| e.name == name);
                                });
                            }
                            3 => {
                                remove_recent(&path);
                                *RECENT.lock().unwrap() = recent_files(20);
                                UI.with(|u| load(&mut u.borrow_mut()));
                            }
                            4 => {
                                let mut pt = POINT::default();
                                let _ = GetCursorPos(&mut pt);
                                context_menu(hwnd, &folder, Some(&path), pt);
                                UI.with(|u| load(&mut u.borrow_mut()));
                            }
                            _ => {}
                        }
                        redraw();
                        return LRESULT(0);
                    }
                }
            }
            if (folder != THIS_PC && folder != HOME) || item.is_some() {
                let mut pt = POINT::default();
                let _ = GetCursorPos(&mut pt);
                context_menu(hwnd, &folder, item.as_deref(), pt);
                UI.with(|u| load(&mut u.borrow_mut())); // the menu may have renamed, deleted or created something
                redraw();
            }
        }
        WM_KEYDOWN => {
            UI.with(|u| {
                let mut ui = u.borrow_mut();
                let n = ui.entries.len();
                let ctrl = GetKeyState(VK_CONTROL.0 as i32) < 0;
                match VIRTUAL_KEY(wp.0 as u16) {
                    VIRTUAL_KEY(0x54) if ctrl => new_tab(&mut ui), // Ctrl+T
                    VIRTUAL_KEY(0x5A) if ctrl => {
                        // Ctrl+Z: take back the last rename or new item made in this window
                        if let Some(op) = UNDO.lock().unwrap().pop() {
                            undo(&op);
                        }
                        load(&mut ui);
                    }
                    VIRTUAL_KEY(0x4E) if ctrl && GetKeyState(VK_SHIFT.0 as i32) < 0 => {
                        // Ctrl+Shift+N: new folder, straight into renaming it
                        drop(ui);
                        command(hwnd, Hit::Cmd(0), s);
                        return;
                    }
                    VIRTUAL_KEY(0x57) if ctrl => {
                        // Ctrl+W
                        let k = ui.tab;
                        if close_tab(&mut ui, k) {
                            let _ = PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0));
                        }
                    }
                    VK_DOWN => {
                        ui.sel = Some(ui.sel.map_or(0, |i| (i + 1).min(n.saturating_sub(1))));
                        ui.more.clear();
                    }
                    VK_UP => {
                        ui.sel = Some(ui.sel.map_or(0, |i| i.saturating_sub(1)));
                        ui.more.clear();
                    }
                    VK_RETURN => {
                        if let Some(i) = ui.sel {
                            open(&mut ui, i);
                        }
                    }
                    VK_BACK => {
                        let p = parent(&ui.path);
                        go(&mut ui, p, true);
                    }
                    VK_F2 if ui.sel.is_some() => {
                        drop(ui);
                        command(hwnd, Hit::Cmd(4), s);
                        return;
                    }
                    VK_F5 => load(&mut ui),
                    VIRTUAL_KEY(0x41) if GetKeyState(VK_CONTROL.0 as i32) < 0 => {
                        // Ctrl+A
                        ui.sel = (n > 0).then_some(0);
                        ui.more = (1..n).collect();
                    }
                    VK_DELETE => {
                        let items: Vec<String> = selected(&ui).iter().filter_map(|i| ui.entries.get(*i)).map(|e| full(&ui.path, e)).collect();
                        if !items.is_empty() {
                            let folder = ui.path.clone();
                            drop(ui);
                            shell_verb(hwnd, &folder, &items, b"delete\0");
                            UI.with(|u| load(&mut u.borrow_mut()));
                            let _ = InvalidateRect(Some(hwnd), None, false);
                            return;
                        }
                    }
                    _ => {}
                }
                // keep the selection in view
                if let Some(i) = ui.sel {
                    let mut rc = RECT::default();
                    let _ = GetClientRect(hwnd, &mut rc);
                    let view = rc.bottom as f32 / s - LIST_TOP - extra(&ui) - STATUS;
                    let ((_, y, _, hgt), _) = cell(eff_view(&ui), i, ui.entries.len(), list_width(&ui, rc.right as f32 / s));
                    if y < ui.scroll {
                        ui.scroll = y;
                    } else if y + hgt > ui.scroll + view {
                        ui.scroll = y + hgt - view;
                    }
                }
            });
            redraw();
        }
        WM_SYSKEYDOWN if wp.0 == VK_UP.0 as usize => {
            // Alt+Up: the folder above
            UI.with(|u| { let mut ui = u.borrow_mut(); let p = parent(&ui.path); go(&mut ui, p, true); });
            redraw();
        }
        WM_ERASEBKGND => return LRESULT(1),
        // for the checks: switch the view without opening the menu (wParam 0 details, 1 icons, 2 list)
        WM_LISTED => {
            // a slow folder's items arrived: show them if it is still the folder on screen
            if let Some((p, v)) = LATE.lock().unwrap().take() {
                UI.with(|u| {
                    if let Ok(mut ui) = u.try_borrow_mut() {
                        if ui.path == p {
                            ui.all = v;
                            ui.loading = false;
                            refilter(&mut ui);
                        }
                    }
                });
                redraw();
            }
            return LRESULT(0);
        }
        m if m == WM_APP + 78 => {
            // a thumbnail is ready
            UI.with(|u| { if let Ok(mut ui) = u.try_borrow_mut() { take_done(&mut ui); } });
            redraw();
        }
        m if m == WM_APP + 77 => {
            UI.with(|u| { let mut ui = u.borrow_mut(); ui.view = (wp.0 as u8).min(2); ui.scroll = 0.0; });
            redraw();
        }
        WM_PAINT => paint(hwnd),
        WM_TIMER if wp.0 == T_TIP => {
            let _ = KillTimer(Some(hwnd), T_TIP);
            let tip = UI.with(|u| u.try_borrow().ok().and_then(|ui| match ui.hover {
                Some(Hit::Row(i)) => ui.entries.get(i).map(|e| tip_text(e, ui.path == HOME)),
                _ => None,
            }));
            if let Some(t) = tip.filter(|t| !t.is_empty()) {
                crate::flyout::tooltip(hwnd, Some(t), false);
            }
            return LRESULT(0);
        }
        WM_TIMER if wp.0 == T_GLIDE => {
            let more = UI.with(|u| {
                let mut ui = u.borrow_mut();
                let Some(goal) = ui.scroll_goal else { return false };
                let (next, done) = glide(ui.scroll, goal);
                ui.scroll = next;
                if done {
                    ui.scroll_goal = None;
                }
                !done
            });
            if !more {
                let _ = KillTimer(Some(hwnd), T_GLIDE);
            }
            redraw();
        }
        WM_CLOSE => {
            let _ = ShowWindow(hwnd, SW_HIDE);
            UI.with(|u| {
                let mut ui = u.borrow_mut();
                ui.gfx = None;
                ui.icons.clear();
            });
            // hand the memory back: the window is gone, the app keeps running
            let _ = windows::Win32::System::ProcessStatus::K32EmptyWorkingSet(windows::Win32::System::Threading::GetCurrentProcess());
        }
        _ => return DefWindowProcW(hwnd, msg, wp, lp),
    }
    LRESULT(0)
}

/// Buttons that need the window: text boxes, command bar, window buttons.
unsafe fn command(hwnd: HWND, h: Hit, s: f32) {
    let (folder, items, sel) = UI.with(|u| {
        let ui = u.borrow();
        (ui.path.clone(), selected(&ui).iter().filter_map(|i| ui.entries.get(*i)).map(|e| full(&ui.path, e)).collect::<Vec<String>>(), ui.sel)
    });
    let edit = HWND(EDIT.load(Relaxed) as *mut c_void);
    match h {
        Hit::CrumbBox => {
            // click the empty part of the address bar to type a path
            UI.with(|u| u.borrow_mut().editing = true);
            let mut rc = RECT::default();
            let _ = GetClientRect(hwnd, &mut rc);
            let cwd = rc.right as f32 / s;
            let _ = SetWindowPos(edit, None, (213.0 * s) as i32, (55.0 * s) as i32, ((cwd - 273.0 - 225.0) * s) as i32, (19.0 * s) as i32, SWP_NOZORDER | SWP_SHOWWINDOW);
            let _ = SetWindowTextW(edit, &HSTRING::from(folder.as_str()));
            let _ = SetFocus(Some(edit));
            SendMessageW(edit, EM_SETSEL, Some(WPARAM(0)), Some(LPARAM(-1)));
        }
        Hit::CrumbMenu(i) => {
            // what that chevron lists: the first one lists the top places, the others the folders inside
            // the crumb before them
            let parent = if i == 0 { None } else { crumbs(&folder, drive_label).get(i - 1).map(|c| c.1.clone()) };
            let targets: Vec<(String, String)> = match parent.as_deref() {
                None => {
                    let mut v = vec![(HOME.to_string(), HOME.to_string()), (THIS_PC.to_string(), THIS_PC.to_string())];
                    v.extend(drives().into_iter().map(|d| { let p = d.name[d.name.len() - 3..d.name.len() - 1].to_string() + "\\"; (d.name, p) }));
                    v
                }
                Some(p) if p == THIS_PC => drives().into_iter().map(|d| { let p = d.name[d.name.len() - 3..d.name.len() - 1].to_string() + "\\"; (d.name, p) }).collect(),
                Some(p) => subfolders(p).into_iter().take(40).collect(),
            };
            if targets.is_empty() {
                return;
            }
            let here = crumbs(&folder, drive_label).get(i).map(|c| c.1.clone()).unwrap_or_default();
            let items: Vec<crate::menu::Item> = targets.iter().enumerate().map(|(k, (name, p))| crate::menu::Item::new(k as u32 + 1, 0xE8B7, name).checked(*p == here)).collect();
            let mut pt = POINT::default();
            let _ = GetCursorPos(&mut pt);
            let mut under = POINT { x: 0, y: (80.0 * s) as i32 };
            let _ = ClientToScreen(hwnd, &mut under);
            if let Some(k) = crate::menu::pick(hwnd, items, pt.x - 12, under.y + 2) {
                if let Some((_, p)) = targets.get(k as usize - 1).cloned() {
                    UI.with(|u| go(&mut u.borrow_mut(), p, true));
                }
            }
        }
        Hit::Search => {
            UI.with(|u| u.borrow_mut().searching = true);
            let se = HWND(SEARCH.load(Relaxed) as *mut c_void);
            let _ = ShowWindow(se, SW_SHOW);
            let _ = SetFocus(Some(se));
        }
        Hit::Cmd(0) if folder != THIS_PC && folder != HOME => {
            // like Windows: a menu of what can be made, then the new item's name is ready to type over
            let mut items: Vec<crate::menu::Item> = Vec::new();
            for (k, (label, _, ext, _)) in NEW_KINDS.iter().enumerate() {
                items.push(crate::menu::Item::new(k as u32 + 1, if ext.is_empty() { 0xE8B7 } else if *ext == ".zip" { 0xF012 } else { 0xE8A5 }, label));
                if k == 0 {
                    items.push(crate::menu::Item::sep());
                }
            }
            let (mx, my) = below_button(hwnd, 0);
            let cmd = crate::menu::pick(hwnd, items, mx, my).unwrap_or(0);
            let Some((_, base, ext, bytes)) = (cmd as usize).checked_sub(1).and_then(|k| NEW_KINDS.get(k)) else { return };
            let name = new_name(&folder, base, ext);
            let path = std::path::Path::new(&folder).join(&name);
            if (if ext.is_empty() { std::fs::create_dir(&path) } else { std::fs::write(&path, bytes) }).is_ok() {
                UNDO.lock().unwrap().push(Undo::Created(path.display().to_string()));
            }
            UI.with(|u| {
                let mut ui = u.borrow_mut();
                load(&mut ui);
                ui.sel = ui.entries.iter().position(|e| e.name == name);
                ui.more.clear();
            });
            // like Windows: the new folder's name is ready to be typed over
            command(hwnd, Hit::Cmd(4), s);
        }
        Hit::Cmd(1) if !items.is_empty() => shell_verb(hwnd, &folder, &items, b"cut\0"),
        Hit::Cmd(2) if !items.is_empty() => shell_verb(hwnd, &folder, &items, b"copy\0"),
        Hit::Cmd(3) if folder != THIS_PC && folder != HOME => {
            shell_verb(hwnd, &folder, &[], b"paste\0");
            UI.with(|u| load(&mut u.borrow_mut()));
        }
        Hit::Cmd(4) => {
            // rename in place: the text box sits on the name
            if let (Some(i), Some(e)) = (sel, sel.and_then(|i| UI.with(|u| u.borrow().entries.get(i).cloned()))) {
                let mut rc = RECT::default();
                let _ = GetClientRect(hwnd, &mut rc);
                let (ex, ey, ew) = UI.with(|u| {
                    let ui = u.borrow();
                    let ((cx, cy, cwid, chgt), _) = cell(eff_view(&ui), i, ui.entries.len(), list_width(&ui, rc.right as f32 / s));
                    let (x, y) = (cols()[0].1 + cx, LIST_TOP + extra(&ui) + cy - ui.scroll);
                    match ui.view {
                        1 => (x + 4.0, y + chgt - 28.0, cwid - 8.0),
                        2 => (x + 24.0, y + 2.0, cwid - 30.0),
                        _ => (cols()[0].1 + 24.0, y + 4.0, cols()[1].1 - cols()[0].1 - 32.0),
                    }
                });
                UI.with(|u| u.borrow_mut().renaming = Some(i));
                let _ = SetWindowPos(edit, None, (ex * s) as i32, (ey * s) as i32, (ew * s) as i32, (20.0 * s) as i32, SWP_NOZORDER | SWP_SHOWWINDOW);
                let _ = SetWindowTextW(edit, &HSTRING::from(e.name.as_str()));
                let _ = SetFocus(Some(edit));
                SendMessageW(edit, EM_SETSEL, Some(WPARAM(0)), Some(LPARAM(-1)));
            }
        }
        Hit::Cmd(5) if !items.is_empty() => {
            shell_verb(hwnd, &folder, &items, b"delete\0");
            UI.with(|u| load(&mut u.borrow_mut()));
        }
        Hit::Cmd(6) => {
            {
                let (col, asc) = UI.with(|u| u.borrow().sort);
                let mut items: Vec<crate::menu::Item> = cols().iter().enumerate().filter(|(_, c)| !c.0.is_empty()).map(|(k, (name, _))| crate::menu::Item::new(k as u32 + 1, 0, name).checked(k == col)).collect();
                items.push(crate::menu::Item::sep());
                items.push(crate::menu::Item::new(10, 0, "Ascending").checked(asc));
                items.push(crate::menu::Item::new(11, 0, "Descending").checked(!asc));
                items.push(crate::menu::Item::sep());
                let by = GROUP_BY.load(Relaxed);
                for (k, name) in ["Group by: none", "Group by name", "Group by date modified", "Group by type"].iter().enumerate() {
                    items.push(crate::menu::Item::new(20 + k as u32, 0, name).checked(by == k));
                }
                let (mx, my) = below_button(hwnd, 6);
                let cmd = crate::menu::pick(hwnd, items, mx, my).unwrap_or(0) as i32;
                UI.with(|u| {
                    let mut ui = u.borrow_mut();
                    match cmd {
                        1..=4 => ui.sort.0 = cmd as usize - 1,
                        10 => ui.sort.1 = true,
                        11 => ui.sort.1 = false,
                        20..=23 => GROUP_BY.store(cmd as usize - 20, Relaxed),
                        _ => {}
                    }
                    let (c, a) = ui.sort;
                    sort(&mut ui.entries, c, a);
                });
            }
        }
        Hit::Cmd(8) if !items.is_empty() => shell_verb(hwnd, &folder, &items, b"Windows.ModernShare "),
        Hit::Cmd(30) | Hit::Cmd(31) => {
            let v = if h == Hit::Cmd(30) { 0 } else { 1 };
            UI.with(|u| { let mut ui = u.borrow_mut(); ui.view = v; ui.scroll = 0.0; });
            save_view(v);
        }
        Hit::Cmd(10) => UI.with(|u| {
            let mut ui = u.borrow_mut();
            ui.no_preview = !ui.no_preview;
        }),
        Hit::Cmd(9) => {
            {
                let entries = vec![
                    crate::menu::Item::new(1, 0xE8B3, "Select all"),
                    crate::menu::Item::new(2, 0xE8E6, "Select none"),
                    crate::menu::Item::new(3, 0xE746, "Invert selection"),
                    crate::menu::Item::sep(),
                    crate::menu::Item::new(4, 0xE946, "Properties"),
                ];
                let (mx, my) = below_button(hwnd, 9);
                let cmd = crate::menu::pick(hwnd, entries, mx, my).unwrap_or(0) as i32;
                if cmd == 4 {
                    shell_verb(hwnd, &folder, &items, b"properties ");
                }
                UI.with(|u| {
                    let mut ui = u.borrow_mut();
                    let n = ui.entries.len();
                    let now = selected(&ui);
                    let mut want: Vec<usize> = match cmd {
                        1 => (0..n).collect(),
                        2 => Vec::new(),
                        3 => (0..n).filter(|i| !now.contains(i)).collect(),
                        _ => now,
                    };
                    ui.sel = if want.is_empty() { None } else { Some(want.remove(0)) };
                    ui.more = want;
                });
            }
        }
        Hit::Cmd(7) => {
            {
                let (hid, ext) = (show_hidden(), !hide_ext());
                let view = UI.with(|u| u.borrow().view);
                let mut items: Vec<crate::menu::Item> = [(11u32, 1u8, 0xE739u32, "Large icons"), (12, 2, 0xE8FD, "List"), (10, 0, 0xE8EF, "Details")]
                    .iter().map(|(id, v, g, label)| crate::menu::Item::new(*id, *g, label).checked(view == *v)).collect();
                items.push(crate::menu::Item::sep());
                items.push(crate::menu::Item::new(1, 0, "File name extensions").checked(ext));
                items.push(crate::menu::Item::new(2, 0, "Hidden items").checked(hid));
                let (mx, my) = below_button(hwnd, 7);
                let cmd = crate::menu::pick(hwnd, items, mx, my).unwrap_or(0) as i32;
                match cmd {
                    1 => crate::qsx::set_reg_dword(ADVANCED, w!("HideFileExt"), ext as u32),
                    2 => crate::qsx::set_reg_dword(ADVANCED, w!("Hidden"), if hid { 2 } else { 1 }),
                    10..=12 => { UI.with(|u| { let mut ui = u.borrow_mut(); ui.view = [0, 1, 2][(cmd - 10) as usize]; ui.scroll = 0.0; }); save_view((cmd - 10) as u8); }
                    _ => {}
                }
                UI.with(|u| load(&mut u.borrow_mut()));
            }
        }
        Hit::Win(0) => {
            let _ = ShowWindow(hwnd, SW_MINIMIZE);
        }
        Hit::Win(1) => {
            let _ = ShowWindow(hwnd, if IsZoomed(hwnd).as_bool() { SW_RESTORE } else { SW_MAXIMIZE });
        }
        Hit::TabX(k) => {
            if UI.with(|u| close_tab(&mut u.borrow_mut(), k)) {
                let _ = PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0));
            }
        }
        Hit::Win(_) => {
            let _ = PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0));
        }
        _ => {}
    }
}

pub unsafe fn show(inst: HINSTANCE, path: Option<String>) {
    let mut h = HWND(WIN.load(Relaxed) as *mut c_void);
    if h.is_invalid() {
        let wc = WNDCLASSW { style: CS_DBLCLKS, lpfnWndProc: Some(proc), hInstance: inst, lpszClassName: w!("shellbits_files"), hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(), ..Default::default() };
        RegisterClassW(&wc);
        let Ok(w_) = CreateWindowExW(WINDOW_EX_STYLE(0), w!("shellbits_files"), w!("File Explorer"), WS_OVERLAPPEDWINDOW, CW_USEDEFAULT, CW_USEDEFAULT, 1120, 700, None, None, Some(inst), None) else { return };
        DragAcceptFiles(w_, true); // files dropped from anywhere land in the folder (see WM_DROPFILES)
        h = w_;
        WIN.store(h.0 as isize, Relaxed);
        let dark = 1u32;
        let _ = DwmSetWindowAttribute(h, DWMWA_USE_IMMERSIVE_DARK_MODE, &dark as *const _ as *const c_void, 4);
        let _ = DwmExtendFrameIntoClientArea(h, &MARGINS { cxLeftWidth: 0, cxRightWidth: 0, cyTopHeight: 1, cyBottomHeight: 0 });
        let _ = SetWindowPos(h, None, 0, 0, 0, 0, SWP_FRAMECHANGED | SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER);
    }
    UI.with(|u| {
        let mut ui = u.borrow_mut();
        ui.places = places();
        if !IsWindowVisible(h).as_bool() || ui.tabs.is_empty() {
            ui.tabs = vec![Default::default()];
            ui.tab = 0;
            ui.back.clear();
            ui.fwd.clear();
        }
        let start = path.or_else(|| (IsWindowVisible(h).as_bool() && !ui.path.is_empty()).then(|| ui.path.clone())).or(Some(HOME.to_string())).or_else(|| known(&FOLDERID_Profile)).unwrap_or_else(|| THIS_PC.into());
        go(&mut ui, start, false);
    });
    crate::flyout::show_painted(h, SW_SHOW); // painted before it appears: never an empty frame
    crate::flyout::force_foreground(h);
    let _ = InvalidateRect(Some(h), None, false);
}

#[cfg(test)]
mod tests {
    #[test]
    fn tab_moves_keep_the_active_tab() {
        // tabs a b c d, move b (1) to 3: a c d b
        assert_eq!([0, 1, 2, 3].map(|i| super::moved_index(i, 1, 3)), [0, 3, 1, 2]);
        // move d (3) to 0: d a b c
        assert_eq!([0, 1, 2, 3].map(|i| super::moved_index(i, 3, 0)), [1, 2, 3, 0]);
    }

    use super::*;

    #[test]
    fn views_lay_items_out() {
        // details: one per row, full width
        let d = Entry { name: "apple".into(), dir: false, size: 1, modified: 1000 * 864_000_000_000, kind: "Text Document".into(), attrs: 0 };
        assert_eq!(group_of(&d, 1, 0).1, "A");
        assert_eq!(group_of(&d, 2, 1000 * 864_000_000_000 + 5).1, "Today");
        assert_eq!(group_of(&d, 2, 1001 * 864_000_000_000 + 5).1, "Yesterday");
        assert_eq!(group_of(&d, 2, 2000 * 864_000_000_000).1, "A long time ago");
        assert_eq!(cell(0, 3, 10, 500.0), ((0.0, 3.0 * ROW, 500.0, ROW), 10.0 * ROW));
        // large icons: 104 wide tiles, as many as fit (4 in 430), 10 items -> 3 rows
        assert_eq!(cell(1, 5, 10, 430.0), ((104.0, 112.0, 104.0, 112.0), 336.0));
        // list: 260 wide names; a narrow pane still shows one column
        assert_eq!(cell(2, 3, 4, 600.0), ((260.0, 24.0, 260.0, 24.0), 48.0));
        assert_eq!(cell(2, 3, 4, 100.0).0, (0.0, 72.0, 260.0, 24.0));
        assert_eq!(cell(1, 0, 0, 430.0).1, 0.0);
    }
    fn e(name: &str, dir: bool, size: u64) -> Entry {
        Entry { name: name.into(), dir, size, modified: size, kind: String::new(), attrs: 0 }
    }
    #[test]
    fn folders_first_then_column() {
        let mut v = vec![e("b.txt", false, 5), e("Zeta", true, 0), e("a.txt", false, 9), e("alpha", true, 0)];
        sort(&mut v, 0, true);
        assert_eq!(v.iter().map(|x| x.name.as_str()).collect::<Vec<_>>(), ["alpha", "Zeta", "a.txt", "b.txt"]);
        sort(&mut v, 3, false);
        assert_eq!(v[2].name, "a.txt"); // biggest file first, folders still on top
    }
    #[test]
    fn sizes_and_parents() {
        assert_eq!(size_text(1), "1 KB");
        assert_eq!(size_text(1536 * 1024), "1,536 KB");
        assert_eq!(parent("C:\\Users\\me"), "C:\\Users");
        assert_eq!(parent("C:\\"), THIS_PC);
    }
    #[test]
    fn breadcrumbs_and_new_folder_names() {
        let c = crumbs("C:\\Users\\me", |r| format!("Disk ({})", &r[..2]));
        assert_eq!(c.iter().map(|x| x.0.as_str()).collect::<Vec<_>>(), ["This PC", "Disk (C:)", "Users", "me"]);
        assert_eq!(c[3].1, "C:\\Users\\me");
        assert_eq!(c[1].1, "C:\\");
        let dir = std::env::temp_dir().join("shellbits-newfolder-test");
        let _ = std::fs::create_dir_all(dir.join("New folder"));
        assert_eq!(new_name(&dir.display().to_string(), "New folder", ""), "New folder (2)");
        assert_eq!(new_name(&dir.display().to_string(), "New Text Document", ".txt"), "New Text Document.txt");
        assert_eq!(NEW_KINDS[3].3.len(), 22);
        let _ = std::fs::remove_dir_all(dir);
    }
    #[test]
    fn closing_tabs() {
        assert_eq!(after_close(1, 0, 0), None);
        assert_eq!(after_close(3, 1, 1), Some(1)); // the next tab slides in
        assert_eq!(after_close(3, 2, 2), Some(1));
        assert_eq!(after_close(3, 2, 0), Some(1));
        assert_eq!(after_close(3, 0, 2), Some(0));
    }
    #[test]
    fn click_selection_rules() {
        assert_eq!(click_select(None, &[], 3, false, false), (Some(3), vec![]));
        assert_eq!(click_select(Some(3), &[], 5, true, false), (Some(3), vec![5]));
        assert_eq!(click_select(Some(3), &[5], 5, true, false), (Some(3), vec![]));
        assert_eq!(click_select(Some(2), &[], 5, false, true), (Some(2), vec![3, 4, 5]));
        assert_eq!(click_select(Some(5), &[], 2, false, true), (Some(5), vec![2, 3, 4]));
        assert_eq!(click_select(Some(3), &[5], 3, true, false), (Some(5), vec![]));
        assert_eq!(click_select(Some(3), &[4, 5], 9, false, false), (Some(9), vec![]));
    }
    #[test]
    fn lists_a_real_folder() {
        let dir = std::env::temp_dir().join("shellbits-files-test");
        let _ = std::fs::create_dir_all(dir.join("sub"));
        std::fs::write(dir.join("note.txt"), b"hello").unwrap();
        let v = list(&dir.display().to_string());
        assert!(v.iter().any(|x| x.name == "sub" && x.dir));
        assert!(v.iter().any(|x| x.name == "note.txt" && !x.dir && x.size == 5 && !x.kind.is_empty()));
        let _ = std::fs::remove_dir_all(dir);
    }
}

fn request_file() -> std::path::PathBuf {
    std::env::temp_dir().join("shellbits-open-folder.txt")
}

/// Ask the running Rust UI to open `path` in File Explorer (works from any thread or a second process).
pub fn request(path: &str) {
    let _ = std::fs::write(request_file(), path);
    unsafe {
        if let Ok(f) = FindWindowW(w!("shellbits_flyout"), None) {
            let _ = PostMessageW(Some(f), WM_HOTKEY, WPARAM(crate::FILES_ID as usize), LPARAM(0));
        }
    }
}

/// The folder a `request` asked for, if one is waiting.
pub fn take_request() -> Option<String> {
    let p = request_file();
    let s = std::fs::read_to_string(&p).ok()?;
    let _ = std::fs::remove_file(p);
    let s = s.trim().trim_matches('"').to_string();
    (!s.is_empty()).then_some(s)
}

#[cfg(test)]
mod drive_tests {
    #[test]
    fn drop_moves_on_the_same_drive() {
        assert!(super::drop_is_move(r"C:\a\x.txt", r"C:\b", false, false));
        assert!(!super::drop_is_move(r"C:\a\x.txt", r"D:\b", false, false));
        assert!(!super::drop_is_move(r"C:\a\x.txt", r"C:\b", true, false)); // Ctrl copies
        assert!(super::drop_is_move(r"C:\a\x.txt", r"D:\b", false, true)); // Shift moves
    }

    #[test]
    fn undo_rename_and_new_folder() {
        let root = std::env::temp_dir().join(format!("sb-undo-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let (a, b) = (root.join("a.txt"), root.join("b.txt"));
        std::fs::write(&a, "x").unwrap();
        std::fs::rename(&a, &b).unwrap();
        assert!(super::undo(&super::Undo::Rename(a.display().to_string(), b.display().to_string())));
        assert!(a.exists() && !b.exists());
        let f = root.join("New folder");
        std::fs::create_dir(&f).unwrap();
        std::fs::write(f.join("kept.txt"), "data").unwrap();
        assert!(!super::undo(&super::Undo::Created(f.display().to_string()))); // not empty: kept
        std::fs::remove_file(f.join("kept.txt")).unwrap();
        assert!(super::undo(&super::Undo::Created(f.display().to_string())));
        assert!(!f.exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn column_resize_moves_the_rest() {
        let mut c = [174.0, 432.0, 576.0, 696.0, 776.0];
        super::resize_col(&mut c, 1, 300.0); // Name narrower: the others follow
        assert_eq!(c, [174.0, 300.0, 444.0, 564.0, 644.0]);
        super::resize_col(&mut c, 2, 310.0); // never under 50 wide
        assert_eq!(c[2], 350.0);
    }

    #[test]
    fn subfolders_lists_dirs_only() {
        let root = std::env::temp_dir().join(format!("sb-tree-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("b")).unwrap();
        std::fs::create_dir_all(root.join("A")).unwrap();
        std::fs::write(root.join("file.txt"), "x").unwrap();
        let v = super::subfolders(root.to_str().unwrap());
        assert_eq!(v.iter().map(|x| x.0.as_str()).collect::<Vec<_>>(), ["A", "b"]);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn glide_reaches_goal() {
        let (mut at, mut steps) = (0.0f32, 0);
        loop {
            let (n, done) = super::glide(at, 96.0);
            at = n;
            steps += 1;
            if done { break; }
        }
        assert_eq!(at, 96.0);
        assert!(steps < 20, "{steps}");
    }
    #[test]
    fn this_pc_drive_opens() {
        let d = super::drives();
        assert!(!d.is_empty());
        let p = super::full(super::THIS_PC, &d[0]);
        eprintln!("{} -> {p:?} kind {}", d[0].name, d[0].kind);
        assert!(std::path::Path::new(&p).is_dir(), "{p}");
        assert!(!super::list(&p).is_empty());
    }
}

#[cfg(test)]
mod big_folder_timing {
    #[test]
    #[ignore]
    fn time_system32() {
        let t = std::time::Instant::now();
        let v = super::list(r"C:\Windows\System32");
        eprintln!("System32: {} items in {} ms", v.len(), t.elapsed().as_millis());
        let t = std::time::Instant::now();
        let v = super::list(r"C:\Windows\WinSxS");
        eprintln!("WinSxS: {} items in {} ms", v.len(), t.elapsed().as_millis());
    }
}
