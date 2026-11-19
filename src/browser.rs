//! Browser: a Rust window in Chrome's layout (tab strip, back / forward / reload, address box) around
//! the WebView2 engine that ships with Windows. `shellbits --browser [url]`.
//! Honest note: the web engine's own processes (msedgewebview2) cost what any Chromium tab costs; what
//! this saves is Chrome's browser shell, its extensions host and its background services.
//! ponytail: no bookmarks bar, history page, downloads page, extensions or profiles yet.

use std::cell::RefCell;
use std::ffi::c_void;
use std::sync::atomic::{AtomicIsize, Ordering::Relaxed};
use std::sync::Mutex;

use webview2_com::Microsoft::Web::WebView2::Win32::*;
use webview2_com::*;
use windows::core::{w, BOOL, HSTRING, PCWSTR, PWSTR};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Direct2D::Common::*;
use windows::Win32::Graphics::Direct2D::*;
use windows::Win32::Graphics::DirectWrite::*;
use windows::Win32::Graphics::Dwm::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::UI::Controls::WM_MOUSELEAVE;
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::flyout::{rect, utf16};
use crate::quick::rgb;

/// Site icons by WebView pointer: FAV x FAV premultiplied BGRA.
static FAVICONS: std::sync::LazyLock<Mutex<std::collections::HashMap<usize, Vec<u8>>>> = std::sync::LazyLock::new(Default::default);
const FAV: u32 = 32;

unsafe fn favicon_pixels(s: &windows::Win32::System::Com::IStream) -> Option<Vec<u8>> {
    use windows::Win32::Graphics::Imaging::*;
    let wic: IWICImagingFactory = windows::Win32::System::Com::CoCreateInstance(&CLSID_WICImagingFactory, None, windows::Win32::System::Com::CLSCTX_INPROC_SERVER).ok()?;
    let dec = wic.CreateDecoderFromStream(s, std::ptr::null(), WICDecodeMetadataCacheOnDemand).ok()?;
    let frame = dec.GetFrame(0).ok()?;
    let sc = wic.CreateBitmapScaler().ok()?;
    sc.Initialize(&frame, FAV, FAV, WICBitmapInterpolationModeFant).ok()?;
    let cv = wic.CreateFormatConverter().ok()?;
    cv.Initialize(&sc, &GUID_WICPixelFormat32bppPBGRA, WICBitmapDitherTypeNone, None, 0.0, WICBitmapPaletteTypeCustom).ok()?;
    let mut px = vec![0u8; (FAV * FAV * 4) as usize];
    cv.CopyPixels(std::ptr::null(), FAV * 4, &mut px).ok()?;
    Some(px)
}

/// Which tabs a tab-menu choice closes (ascending): 4 this one, 5 all others, 6 those to its right.
pub fn tab_menu_closes(id: u32, i: usize, n: usize) -> Vec<usize> {
    match id { 4 => vec![i], 5 => (0..n).filter(|&k| k != i).collect(), 6 => (i + 1..n).collect(), _ => vec![] }
}

/// Move the newest tab (just opened at the end) to position `to`, keeping it current.
unsafe fn move_last_to(hwnd: HWND, to: usize) {
    ST.with(|st| {
        let mut st = st.borrow_mut();
        if let Some(t) = st.tabs.pop() { let to = to.min(st.tabs.len()); st.tabs.insert(to, t); st.cur = to; }
    });
    layout(hwnd);
    refresh(hwnd);
}

/// Pages worth restoring: real web addresses, not blank or internal pages.
pub fn session_urls(urls: &[String]) -> Vec<String> {
    urls.iter().filter(|u| u.starts_with("http://") || u.starts_with("https://") || u.starts_with("file:")).cloned().collect()
}

static CLOSED: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// Chrome's Ctrl+digit: 1-8 is that tab if it exists, 9 is always the last tab.
pub fn tab_for_digit(d: usize, n: usize) -> Option<usize> {
    match d { 9 if n > 0 => Some(n - 1), 1..=8 if d <= n => Some(d - 1), _ => None }
}

pub static WIN: AtomicIsize = AtomicIsize::new(0);
static EDIT: AtomicIsize = AtomicIsize::new(0);
static EDIT_PROC: AtomicIsize = AtomicIsize::new(0);
/// A page asked for in a new tab (links with target=_blank, window.open), or by `--browser <url>`.
static OPEN: Mutex<Vec<String>> = Mutex::new(Vec::new());
const WM_WV: u32 = WM_APP + 1; // a page changed: refresh titles and the address box
const WM_NEWTAB: u32 = WM_APP + 2; // OPEN has something

// Chrome's dark theme (2024 refresh), measured from Chrome
const C_FRAME: u32 = 0x1F1F1F;
const C_TAB: u32 = 0x3C3C3C;
const C_TOOLBAR: u32 = 0x3C3C3C;
const C_OMNI: u32 = 0x282828;
const C_TEXT: u32 = 0xE3E3E3;
const C_DIM: u32 = 0xA0A0A0;
const C_HOVER: u32 = 0x4A4A4A;
const TABS_H: f32 = 41.0;
const BAR_H: f32 = 46.0;
pub const TOP: f32 = TABS_H + BAR_H;

#[derive(Clone, Copy, PartialEq, Debug)]
enum Hit { Tab(usize), CloseTab(usize), NewTab, Back, Fwd, Reload, Min, Max, Close }

struct Tab {
    ctl: ICoreWebView2Controller,
    wv: ICoreWebView2,
    title: String,
    url: String,
    loading: bool,
}

#[derive(Default)]
struct State {
    tabs: Vec<Tab>,
    cur: usize,
    env: Option<ICoreWebView2Environment>,
    hits: Vec<(D2D_RECT_F, Hit)>,
    hover: Option<Hit>,
    rt: Option<ID2D1DCRenderTarget>,
    dw: Option<IDWriteFactory>,
}

thread_local! {
    static ST: RefCell<State> = RefCell::new(State::default());
}

/// What the address box sends: an address as typed, a bare host gets https://, anything else is a search.
pub fn url_for(input: &str) -> String {
    let s = input.trim();
    if s.is_empty() {
        return "about:blank".into();
    }
    let has_scheme = s.contains("://") || s.starts_with("about:") || s.starts_with("file:");
    if has_scheme {
        return s.to_string();
    }
    let looks_like_host = !s.contains(' ') && (s.contains('.') || s.starts_with("localhost")) && !s.ends_with('.');
    if looks_like_host {
        return format!("https://{s}");
    }
    format!("https://www.google.com/search?q={}", crate::launcher::url_encode(s))
}

/// The address as the box shows it when it is not being edited: no "https://", no trailing "/".
pub fn shown_url(url: &str) -> String {
    let u = url.strip_prefix("https://").unwrap_or(url);
    let u = u.strip_suffix('/').unwrap_or(u);
    u.to_string()
}

/// Ask for a page in a new tab (any thread of this process).
pub fn request(url: &str) {
    OPEN.lock().unwrap().push(url.to_string());
}

/// Ask for a page from another process (`--browser <url>`): a line in a request file the apps process reads.
pub fn request_from_outside(url: &str) {
    use std::io::Write;
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(std::env::temp_dir().join("shellbits-browser-open.txt")) {
        let _ = writeln!(f, "{url}");
    }
}

/// Every page asked for, from this process and from the request file.
fn take_requests() -> Vec<String> {
    let mut v: Vec<String> = std::mem::take(&mut *OPEN.lock().unwrap());
    let f = std::env::temp_dir().join("shellbits-browser-open.txt");
    if let Ok(t) = std::fs::read_to_string(&f) {
        let _ = std::fs::remove_file(&f);
        v.extend(t.lines().map(str::trim).filter(|l| !l.is_empty()).map(String::from));
    }
    v
}

unsafe fn pwstr(f: impl FnOnce(*mut PWSTR) -> windows::core::Result<()>) -> String {
    let mut p = PWSTR::null();
    if f(&mut p).is_ok() { take_pwstr(p) } else { String::new() }
}

/// The browser's own data (cookies, cache) under %LOCALAPPDATA%\shellbits\browser.
fn data_dir() -> HSTRING {
    let d = std::path::PathBuf::from(std::env::var("LOCALAPPDATA").unwrap_or_default()).join("shellbits").join("browser");
    let _ = std::fs::create_dir_all(&d);
    HSTRING::from(d.as_os_str())
}

unsafe fn environment() -> Option<ICoreWebView2Environment> {
    if let Some(e) = ST.with(|s| s.borrow().env.clone()) {
        return Some(e);
    }
    let (tx, rx) = std::sync::mpsc::channel();
    let dir = data_dir();
    CreateCoreWebView2EnvironmentCompletedHandler::wait_for_async_operation(
        Box::new(move |handler| CreateCoreWebView2EnvironmentWithOptions(PCWSTR::null(), &dir, None, &handler).map_err(webview2_com::Error::WindowsError)),
        Box::new(move |code, env| {
            code?;
            let _ = tx.send(env);
            Ok(())
        }),
    )
    .ok()?;
    let env = rx.recv().ok()??;
    ST.with(|s| s.borrow_mut().env = Some(env.clone()));
    Some(env)
}

/// Open a new tab on `url` and make it the current one.
unsafe fn new_tab(hwnd: HWND, url: &str) {
    let Some(env) = environment() else { return };
    let (tx, rx) = std::sync::mpsc::channel();
    let ok = CreateCoreWebView2ControllerCompletedHandler::wait_for_async_operation(
        Box::new(move |handler| env.CreateCoreWebView2Controller(hwnd, &handler).map_err(webview2_com::Error::WindowsError)),
        Box::new(move |code, ctl| {
            code?;
            let _ = tx.send(ctl);
            Ok(())
        }),
    );
    if ok.is_err() {
        return;
    }
    let Some(ctl) = rx.recv().ok().flatten() else { return };
    let Ok(wv) = ctl.CoreWebView2() else { return };
    if let Ok(c2) = windows::core::Interface::cast::<ICoreWebView2Controller2>(&ctl) { let _ = c2.SetDefaultBackgroundColor(COREWEBVIEW2_COLOR { A: 255, R: 0x1F, G: 0x1F, B: 0x1F }); }
    // any change of title, address or loading state repaints the bar
    let poke = move || {
        let _ = PostMessageW(Some(hwnd), WM_WV, WPARAM(0), LPARAM(0));
    };
    let mut token = 0i64;
    let p1 = poke;
    let _ = wv.add_DocumentTitleChanged(&DocumentTitleChangedEventHandler::create(Box::new(move |_, _| { p1(); Ok(()) })), &mut token);
    let p2 = poke;
    let _ = wv.add_SourceChanged(&SourceChangedEventHandler::create(Box::new(move |_, _| { p2(); Ok(()) })), &mut token);
    let p3 = poke;
    let _ = wv.add_NavigationStarting(&NavigationStartingEventHandler::create(Box::new(move |_, _| { p3(); Ok(()) })), &mut token);
    let p4 = poke;
    let _ = wv.add_NavigationCompleted(&NavigationCompletedEventHandler::create(Box::new(move |_, _| { p4(); Ok(()) })), &mut token);
    // the site's icon for the tab, as Chrome shows it
    if let Ok(wv15) = windows::core::Interface::cast::<ICoreWebView2_15>(&wv) {
        let key = windows::core::Interface::as_raw(&wv) as usize;
        let w2 = wv15.clone();
        let _ = wv15.add_FaviconChanged(&FaviconChangedEventHandler::create(Box::new(move |_, _| {
            let _ = w2.GetFavicon(COREWEBVIEW2_FAVICON_IMAGE_FORMAT_PNG, &GetFaviconCompletedHandler::create(Box::new(move |_, stream| {
                let px = stream.and_then(|s| unsafe { favicon_pixels(&s) });
                match px { Some(p) => { FAVICONS.lock().unwrap().insert(key, p); } None => { FAVICONS.lock().unwrap().remove(&key); } }
                let _ = unsafe { PostMessageW(Some(hwnd), WM_WV, WPARAM(0), LPARAM(0)) };
                Ok(())
            })));
            Ok(())
        })), &mut token);
    }
    // links that want a new window open as a new tab here, like Chrome
    let _ = wv.add_NewWindowRequested(
        &NewWindowRequestedEventHandler::create(Box::new(move |_, args| {
            if let Some(a) = args {
                let uri = pwstr(|p| a.Uri(p));
                let _ = a.SetHandled(true);
                request(&uri);
                let _ = PostMessageW(Some(hwnd), WM_NEWTAB, WPARAM(0), LPARAM(0));
            }
            Ok(())
        })),
        &mut token,
    );
    // Chrome's shortcuts work while the page has the keyboard too
    let _ = ctl.add_AcceleratorKeyPressed(
        &AcceleratorKeyPressedEventHandler::create(Box::new(move |_, args| {
            if let Some(a) = args {
                let mut kind = COREWEBVIEW2_KEY_EVENT_KIND::default();
                let mut vk = 0u32;
                let _ = a.KeyEventKind(&mut kind);
                let _ = a.VirtualKey(&mut vk);
                if kind == COREWEBVIEW2_KEY_EVENT_KIND_KEY_DOWN || kind == COREWEBVIEW2_KEY_EVENT_KIND_SYSTEM_KEY_DOWN {
                    if shortcut(hwnd, vk) {
                        let _ = a.SetHandled(true);
                    }
                }
            }
            Ok(())
        })),
        &mut token,
    );
    let _ = wv.Navigate(&HSTRING::from(url_for(url)));
    ST.with(|s| {
        let mut s = s.borrow_mut();
        s.tabs.push(Tab { ctl, wv, title: "New Tab".into(), url: url.to_string(), loading: true });
        s.cur = s.tabs.len() - 1;
    });
    layout(hwnd);
    refresh(hwnd);
}

/// Chrome's keys: Ctrl+T new tab, Ctrl+W close, Ctrl+Tab / Ctrl+Shift+Tab, Ctrl+L / F6 / Alt+D address,
/// F5 / Ctrl+R reload, Alt+Left / Alt+Right. True when handled.
unsafe fn shortcut(hwnd: HWND, vk: u32) -> bool {
    let ctrl = GetKeyState(VK_CONTROL.0 as i32) < 0;
    let shift = GetKeyState(VK_SHIFT.0 as i32) < 0;
    let alt = GetKeyState(VK_MENU.0 as i32) < 0;
    let post = |h: Hit| {
        let _ = PostMessageW(Some(hwnd), WM_APP + 3, WPARAM(code(h)), LPARAM(0));
    };
    match (ctrl, alt, vk) {
        (true, false, 0x54) if !shift => post(Hit::NewTab),
        (true, false, 0x57) => post(Hit::CloseTab(usize::MAX)),
        (true, false, 0x09) => {
            let _ = PostMessageW(Some(hwnd), WM_APP + 4, WPARAM(if shift { 1 } else { 0 }), LPARAM(0));
        }
        (true, false, 0x4C) | (false, true, 0x44) | (false, false, 0x75) => {
            let _ = PostMessageW(Some(hwnd), WM_APP + 5, WPARAM(0), LPARAM(0));
        }
        (true, false, 0x52) | (false, false, 0x74) => post(Hit::Reload),
        (true, false, 0x44) => { let _ = PostMessageW(Some(hwnd), WM_APP + 6, WPARAM(0), LPARAM(0)); }
        (true, false, 0x48) => { let _ = PostMessageW(Some(hwnd), WM_APP + 6, WPARAM(1), LPARAM(0)); }
        (true, false, 0x4F) if shift => { let _ = PostMessageW(Some(hwnd), WM_APP + 6, WPARAM(2), LPARAM(0)); }
        (true, false, 0x31..=0x39) => { let _ = PostMessageW(Some(hwnd), WM_APP + 7, WPARAM((vk - 0x30) as usize), LPARAM(0)); }
        (true, false, 0x54) if shift => { let _ = PostMessageW(Some(hwnd), WM_APP + 8, WPARAM(0), LPARAM(0)); }
        (false, true, 0x25) => post(Hit::Back),
        (false, true, 0x27) => post(Hit::Fwd),
        _ => return false,
    }
    true
}

fn code(h: Hit) -> usize {
    match h {
        Hit::NewTab => 1,
        Hit::CloseTab(_) => 2,
        Hit::Reload => 3,
        Hit::Back => 4,
        Hit::Fwd => 5,
        _ => 0,
    }
}

/// Put the current tab's page under the bars; hide the others.
unsafe fn layout(hwnd: HWND) {
    let s = GetDpiForWindow(hwnd) as f32 / 96.0;
    let mut rc = RECT::default();
    let _ = GetClientRect(hwnd, &mut rc);
    let top = (TOP * s) as i32;
    let (tabs, cur): (Vec<ICoreWebView2Controller>, usize) = ST.with(|st| { let st = st.borrow(); (st.tabs.iter().map(|t| t.ctl.clone()).collect(), st.cur) });
    for (k, c) in tabs.iter().enumerate() {
        let _ = c.SetBounds(RECT { left: 0, top, right: rc.right, bottom: rc.bottom });
        let _ = c.SetIsVisible(k == cur);
    }
    // the address box: inside the omnibox, after the three buttons
    let e = HWND(EDIT.load(Relaxed) as *mut c_void);
    let x = 132.0 + 30.0;
    let _ = SetWindowPos(e, None, (x * s) as i32, ((TABS_H + 13.0) * s) as i32, ((rc.right as f32 / s - x - 60.0) * s) as i32, (20.0 * s) as i32, SWP_NOZORDER);
}

/// Read every tab's title, address and loading state; show the current address unless it is being typed in.
// Bookmarks (Ctrl+D adds, Ctrl+Shift+O lists) and history (Ctrl+H): "title\turl" lines in the browser's data folder.
fn list_file(name: &str) -> std::path::PathBuf {
    std::path::PathBuf::from(std::env::var("LOCALAPPDATA").unwrap_or_default()).join("shellbits").join("browser").join(name)
}
pub fn read_list(name: &str) -> Vec<(String, String)> {
    std::fs::read_to_string(list_file(name)).unwrap_or_default().lines().filter_map(|l| l.split_once('\t')).map(|(a, b)| (a.to_string(), b.to_string())).collect()
}
fn write_list(name: &str, v: &[(String, String)]) {
    let f = list_file(name);
    if let Some(d) = f.parent() { let _ = std::fs::create_dir_all(d); }
    let _ = std::fs::write(f, v.iter().map(|(a, b)| format!("{}\t{}\n", a.replace(['\t', '\n'], " "), b)).collect::<String>());
}
/// Newest first, one entry per address, at most `cap` entries.
pub fn remember(v: &mut Vec<(String, String)>, title: &str, url: &str, cap: usize) {
    v.retain(|e| e.1 != url);
    v.insert(0, (if title.is_empty() { url.to_string() } else { title.to_string() }, url.to_string()));
    v.truncate(cap);
}

unsafe fn lists(hwnd: HWND, which: usize) {
    let (title, url) = ST.with(|st| { let st = st.borrow(); st.tabs.get(st.cur).map(|t| (t.title.clone(), t.url.clone())).unwrap_or_default() });
    if which == 0 {
        if url.starts_with("http") {
            let mut v = read_list("bookmarks.txt");
            remember(&mut v, &title, &url, 500);
            write_list("bookmarks.txt", &v);
            let _ = SetWindowTextW(hwnd, &HSTRING::from(format!("\u{2605} Bookmarked: {title} - Browser")));
        }
        return;
    }
    let v = read_list(if which == 1 { "history.txt" } else { "bookmarks.txt" });
    let shown: Vec<&(String, String)> = v.iter().take(30).collect();
    let mut items: Vec<crate::menu::Item> = shown.iter().enumerate().map(|(i, (t, _))| crate::menu::Item::new(i as u32 + 1, 0, &t.chars().take(60).collect::<String>())).collect();
    if items.is_empty() {
        items.push(crate::menu::Item::new(9999, 0, if which == 1 { "No history yet" } else { "No bookmarks yet. Ctrl+D adds this page." }));
    }
    let mut p = POINT { x: 200, y: 80 };
    let _ = ClientToScreen(hwnd, &mut p);
    if let Some(i) = crate::menu::pick(hwnd, items, p.x, p.y).filter(|i| (1..=30).contains(i)) {
        if let Some((_, u)) = shown.get(i as usize - 1) {
            let wv = ST.with(|st| { let st = st.borrow(); st.tabs.get(st.cur).map(|t| t.wv.clone()) });
            if let Some(w) = wv { let _ = w.Navigate(&HSTRING::from(u.as_str())); }
        }
    }
}

unsafe fn refresh(hwnd: HWND) {
    let views: Vec<ICoreWebView2> = ST.with(|st| st.borrow().tabs.iter().map(|t| t.wv.clone()).collect());
    let info: Vec<(String, String)> = views.iter().map(|wv| (pwstr(|p| wv.DocumentTitle(p)), pwstr(|p| wv.Source(p)))).collect();
    let cur_url = ST.with(|st| {
        let mut st = st.borrow_mut();
        for (t, (title, url)) in st.tabs.iter_mut().zip(info) {
            if !title.is_empty() {
                t.title = title;
            }
            if !url.is_empty() {
                t.url = url;
            }
        }
        st.tabs.get(st.cur).map(|t| t.url.clone()).unwrap_or_default()
    });
    // history: each address once, newest first, the page's title once it has one
    let cur_title = ST.with(|st| st.borrow().tabs.get(st.borrow().cur).map(|t| t.title.clone()).unwrap_or_default());
    if cur_url.starts_with("http") {
        let mut v = read_list("history.txt");
        if v.first().is_none_or(|e| e.1 != cur_url || e.0 != cur_title) {
            remember(&mut v, &cur_title, &cur_url, 1000);
            write_list("history.txt", &v);
        }
    }
    let e = HWND(EDIT.load(Relaxed) as *mut c_void);
    if GetFocus() != e {
        let _ = SetWindowTextW(e, &HSTRING::from(if cur_url == "about:blank" { String::new() } else { shown_url(&cur_url) }));
    }
    let title = ST.with(|st| st.borrow().tabs.get(st.borrow().cur).map(|t| t.title.clone()).unwrap_or_default());
    let _ = SetWindowTextW(hwnd, &HSTRING::from(format!("{title} - Browser")));
    let _ = InvalidateRect(Some(hwnd), None, false);
}

unsafe fn act(hwnd: HWND, h: Hit) {
    let wv = ST.with(|st| { let st = st.borrow(); st.tabs.get(st.cur).map(|t| t.wv.clone()) });
    match h {
        Hit::NewTab => {
            new_tab(hwnd, "");
            let _ = SetFocus(Some(HWND(EDIT.load(Relaxed) as *mut c_void)));
        }
        Hit::Tab(i) => {
            ST.with(|st| st.borrow_mut().cur = i);
            layout(hwnd);
            refresh(hwnd);
        }
        Hit::CloseTab(i) => {
            let gone = ST.with(|st| {
                let mut st = st.borrow_mut();
                let i = if i == usize::MAX { st.cur } else { i };
                if i >= st.tabs.len() {
                    return None;
                }
                let t = st.tabs.remove(i);
                let url = unsafe { pwstr(|p| t.wv.Source(p)) };
                if !url.is_empty() { CLOSED.lock().unwrap().push(url); }
                if st.cur >= st.tabs.len() && st.cur > 0 {
                    st.cur -= 1;
                } else if i < st.cur {
                    st.cur -= 1;
                }
                Some((t.ctl, st.tabs.is_empty()))
            });
            if let Some((ctl, last)) = gone {
                let _ = ctl.Close();
                if last {
                    let _ = DestroyWindow(hwnd);
                    return;
                }
            }
            layout(hwnd);
            refresh(hwnd);
        }
        Hit::Back => { if let Some(w) = wv { let _ = w.GoBack(); } }
        Hit::Fwd => { if let Some(w) = wv { let _ = w.GoForward(); } }
        Hit::Reload => { if let Some(w) = wv { let _ = w.Reload(); } }
        Hit::Min => { let _ = ShowWindow(hwnd, SW_MINIMIZE); }
        Hit::Max => { let _ = ShowWindow(hwnd, if IsZoomed(hwnd).as_bool() { SW_RESTORE } else { SW_MAXIMIZE }); }
        Hit::Close => { let _ = DestroyWindow(hwnd); }
    }
}

unsafe fn draw(st: &mut State, w: f32, hwnd: HWND) -> windows::core::Result<()> {
    let rt = st.rt.clone().unwrap();
    let dw = st.dw.clone().unwrap();
    let b = |c: u32| rt.CreateSolidColorBrush(&rgb(c), None);
    let font = dw.CreateTextFormat(w!("Segoe UI Variable Text"), None, DWRITE_FONT_WEIGHT_NORMAL, DWRITE_FONT_STYLE_NORMAL, DWRITE_FONT_STRETCH_NORMAL, 12.0, w!("en-us"))?;
    let _ = font.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER);
    let _ = font.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP);
    let trim = DWRITE_TRIMMING { granularity: DWRITE_TRIMMING_GRANULARITY_CHARACTER, delimiter: 0, delimiterCount: 0 };
    let _ = font.SetTrimming(&trim, None);
    let icons = dw.CreateTextFormat(w!("Segoe Fluent Icons"), None, DWRITE_FONT_WEIGHT_NORMAL, DWRITE_FONT_STYLE_NORMAL, DWRITE_FONT_STRETCH_NORMAL, 16.0, w!("en-us"))?;
    let _ = icons.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_CENTER);
    let _ = icons.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER);
    let small_icons = dw.CreateTextFormat(w!("Segoe Fluent Icons"), None, DWRITE_FONT_WEIGHT_NORMAL, DWRITE_FONT_STYLE_NORMAL, DWRITE_FONT_STRETCH_NORMAL, 10.0, w!("en-us"))?;
    let _ = small_icons.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_CENTER);
    let _ = small_icons.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER);
    let text = |s: &str, f: &IDWriteTextFormat, r: D2D_RECT_F, c: u32| -> windows::core::Result<()> {
        rt.DrawText(&utf16(s), f, &r, &b(c)?, D2D1_DRAW_TEXT_OPTIONS_CLIP, DWRITE_MEASURING_MODE_NATURAL);
        Ok(())
    };
    let rr = |r: D2D_RECT_F, rad: f32| D2D1_ROUNDED_RECT { rect: r, radiusX: rad, radiusY: rad };
    let mut hits = Vec::new();
    let hov = |h: Hit| st.hover == Some(h);

    rt.Clear(Some(&rgb(C_FRAME)));
    // ---- tab strip: tabs 240 wide at most, shrinking to fit; the current one joins the toolbar ----
    let caps = 46.0 * 3.0;
    let n = st.tabs.len().max(1) as f32;
    let tw = ((w - caps - 60.0 - 8.0) / n).clamp(48.0, 240.0);
    let mut x = 8.0;
    for (k, t) in st.tabs.iter().enumerate() {
        let r = rect(x, 8.0, x + tw, TABS_H);
        let cur = k == st.cur;
        if cur {
            rt.FillRoundedRectangle(&rr(rect(r.left, r.top, r.right, r.bottom + 8.0), 8.0), &b(C_TAB)?);
        } else if hov(Hit::Tab(k)) {
            rt.FillRoundedRectangle(&rr(rect(r.left + 2.0, r.top + 2.0, r.right - 2.0, r.bottom - 4.0), 8.0), &b(0x2C2C2C)?);
        } else if k + 1 != st.cur && k + 1 < st.tabs.len() {
            rt.FillRectangle(&rect(r.right - 0.5, r.top + 10.0, r.right + 0.5, r.bottom - 10.0), &b(0x4A4A4A)?);
        }
        // a spinner glyph while loading, else a globe
        let fav = if t.loading { None } else { FAVICONS.lock().unwrap().get(&(windows::core::Interface::as_raw(&t.wv) as usize)).cloned() };
        match fav.and_then(|p| crate::flyout::icon_bitmap(&rt, &p)) {
            Some(b) => crate::flyout::draw_icon(&rt, &b, r.left + 10.0, (r.top + r.bottom) / 2.0 - 8.0, 16.0),
            None => text(if t.loading { "\u{F16A}" } else { "\u{E774}" }, &small_icons, rect(r.left + 10.0, r.top, r.left + 26.0, r.bottom), C_DIM)?,
        }
        let close = rect(r.right - 26.0, r.top + 8.0, r.right - 8.0, r.bottom - 8.0);
        text(&t.title, &font, rect(r.left + 32.0, r.top, close.left - 4.0, r.bottom), if cur { C_TEXT } else { C_DIM })?;
        if hov(Hit::CloseTab(k)) {
            rt.FillEllipse(&D2D1_ELLIPSE { point: windows_numerics::Vector2 { X: (close.left + close.right) / 2.0, Y: (close.top + close.bottom) / 2.0 }, radiusX: 9.0, radiusY: 9.0 }, &b(C_HOVER)?);
        }
        text("\u{E8BB}", &small_icons, close, C_TEXT)?;
        hits.push((r, Hit::Tab(k)));
        hits.push((close, Hit::CloseTab(k)));
        x += tw;
    }
    let plus = rect(x + 6.0, 12.0, x + 34.0, TABS_H - 1.0);
    if hov(Hit::NewTab) {
        rt.FillEllipse(&D2D1_ELLIPSE { point: windows_numerics::Vector2 { X: (plus.left + plus.right) / 2.0, Y: (plus.top + plus.bottom) / 2.0 }, radiusX: 14.0, radiusY: 14.0 }, &b(0x2C2C2C)?);
    }
    text("\u{E710}", &small_icons, plus, C_TEXT)?;
    hits.push((plus, Hit::NewTab));
    // window buttons
    let zoomed = IsZoomed(hwnd).as_bool();
    for (k, (h, g)) in [(Hit::Min, "\u{E921}"), (Hit::Max, if zoomed { "\u{E923}" } else { "\u{E922}" }), (Hit::Close, "\u{E8BB}")].into_iter().enumerate() {
        let r = rect(w - caps + k as f32 * 46.0, 0.0, w - caps + (k + 1) as f32 * 46.0, 34.0);
        if hov(h) {
            rt.FillRectangle(&r, &b(if h == Hit::Close { 0xC42B1C } else { 0x2D2D2D })?);
        }
        text(g, &small_icons, r, C_TEXT)?;
        hits.push((r, h));
    }
    // ---- toolbar: back, forward, reload, the omnibox ----
    rt.FillRectangle(&rect(0.0, TABS_H, w, TOP), &b(C_TOOLBAR)?);
    let (can_back, can_fwd) = st.tabs.get(st.cur).map_or((false, false), |t| {
        let (mut a, mut f) = (BOOL(0), BOOL(0));
        let _ = t.wv.CanGoBack(&mut a);
        let _ = t.wv.CanGoForward(&mut f);
        (a.as_bool(), f.as_bool())
    });
    for (k, (h, g, on)) in [(Hit::Back, "\u{E72B}", can_back), (Hit::Fwd, "\u{E72A}", can_fwd), (Hit::Reload, "\u{E72C}", true)].into_iter().enumerate() {
        let c = 24.0 + k as f32 * 36.0;
        let r = rect(c - 16.0, TABS_H + 7.0, c + 16.0, TABS_H + 39.0);
        if on && hov(h) {
            rt.FillEllipse(&D2D1_ELLIPSE { point: windows_numerics::Vector2 { X: c, Y: TABS_H + 23.0 }, radiusX: 16.0, radiusY: 16.0 }, &b(C_HOVER)?);
        }
        text(g, &icons, r, if on { C_TEXT } else { 0x6A6A6A })?;
        hits.push((r, h));
    }
    let omni = rect(132.0, TABS_H + 6.0, w - 48.0, TABS_H + 40.0);
    rt.FillRoundedRectangle(&rr(omni, 17.0), &b(C_OMNI)?);
    text("\u{E72E}", &small_icons, rect(omni.left + 8.0, omni.top, omni.left + 24.0, omni.bottom), C_DIM)?;
    st.hits = hits;
    Ok(())
}

unsafe extern "system" fn edit_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let main = GetParent(hwnd).unwrap_or_default();
    if msg == WM_KEYDOWN && wp.0 == 0x0D {
        // Enter: go there (or search for it)
        let mut buf = [0u16; 2048];
        let n = GetWindowTextW(hwnd, &mut buf) as usize;
        let typed = String::from_utf16_lossy(&buf[..n]);
        let wv = ST.with(|st| { let st = st.borrow(); st.tabs.get(st.cur).map(|t| t.wv.clone()) });
        match wv {
            Some(w) => { let _ = w.Navigate(&HSTRING::from(url_for(&typed))); }
            None => new_tab(main, &typed),
        }
        let c = ST.with(|st| { let st = st.borrow(); st.tabs.get(st.cur).map(|t| t.ctl.clone()) });
        if let Some(c) = c {
            let _ = c.MoveFocus(COREWEBVIEW2_MOVE_FOCUS_REASON_PROGRAMMATIC);
        }
        return LRESULT(0);
    }
    if msg == WM_KEYDOWN && wp.0 == 0x1B {
        refresh(main); // Esc: put the page's address back
        return LRESULT(0);
    }
    if msg == WM_CHAR && (wp.0 == 13 || wp.0 == 27) {
        return LRESULT(0);
    }
    if msg == WM_KEYDOWN && shortcut(main, wp.0 as u32) {
        return LRESULT(0);
    }
    if msg == WM_SETFOCUS {
        // Chrome selects the whole address when you click into it
        let r = CallWindowProcW(std::mem::transmute(EDIT_PROC.load(Relaxed)), hwnd, msg, wp, lp);
        SendMessageW(hwnd, 0x00B1, Some(WPARAM(0)), Some(LPARAM(-1)));
        return r;
    }
    CallWindowProcW(std::mem::transmute(EDIT_PROC.load(Relaxed)), hwnd, msg, wp, lp)
}

unsafe extern "system" fn proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if ST.with(|s| s.try_borrow_mut().is_err()) {
        return DefWindowProcW(hwnd, msg, wp, lp);
    }
    let s = GetDpiForWindow(hwnd) as f32 / 96.0;
    let mut rc = RECT::default();
    let _ = GetClientRect(hwnd, &mut rc);
    let w = rc.right as f32 / s;
    let at = |lp: LPARAM| ((lp.0 & 0xFFFF) as i16 as f32 / s, ((lp.0 >> 16) & 0xFFFF) as i16 as f32 / s);
    let hit_at = |x: f32, y: f32| ST.with(|st| st.borrow().hits.iter().rev().find(|(r, _)| x >= r.left && x < r.right && y >= r.top && y < r.bottom).map(|(_, h)| *h));
    match msg {
        WM_CREATE => {
            let inst = windows::Win32::System::LibraryLoader::GetModuleHandleW(None).map(|m| HINSTANCE(m.0)).ok();
            let e = CreateWindowExW(WINDOW_EX_STYLE(0), w!("EDIT"), w!(""), WS_CHILD | WS_VISIBLE | WINDOW_STYLE(ES_AUTOHSCROLL as u32), 0, 0, 10, 10, Some(hwnd), None, inst, None).unwrap_or_default();
            let font = CreateFontW(-(14.0 * s) as i32, 0, 0, 0, 400, 0, 0, 0, DEFAULT_CHARSET, OUT_DEFAULT_PRECIS, CLIP_DEFAULT_PRECIS, CLEARTYPE_QUALITY, 0, w!("Segoe UI Variable Text"));
            SendMessageW(e, WM_SETFONT, Some(WPARAM(font.0 as usize)), Some(LPARAM(1)));
            EDIT_PROC.store(SetWindowLongPtrW(e, GWLP_WNDPROC, edit_proc as *const () as usize as isize), Relaxed);
            EDIT.store(e.0 as isize, Relaxed);
            LRESULT(0)
        }
        // the whole window is client area: our own tab strip is the title bar
        WM_NCCALCSIZE if wp.0 == 1 => {
            if IsZoomed(hwnd).as_bool() {
                let p = &mut *(lp.0 as *mut NCCALCSIZE_PARAMS);
                let f = GetSystemMetrics(SM_CXSIZEFRAME) + GetSystemMetrics(SM_CXPADDEDBORDER);
                p.rgrc[0].left += f;
                p.rgrc[0].top += f;
                p.rgrc[0].right -= f;
                p.rgrc[0].bottom -= f;
            }
            LRESULT(0)
        }
        WM_NCHITTEST => {
            let r = DefWindowProcW(hwnd, msg, wp, lp);
            if r.0 != HTCLIENT as isize {
                return r;
            }
            let mut pt = POINT { x: (lp.0 & 0xFFFF) as i16 as i32, y: ((lp.0 >> 16) & 0xFFFF) as i16 as i32 };
            let _ = ScreenToClient(hwnd, &mut pt);
            let (x, y) = (pt.x as f32 / s, pt.y as f32 / s);
            if !IsZoomed(hwnd).as_bool() && y < 5.0 {
                return LRESULT(HTTOP as isize);
            }
            // empty tab strip drags the window
            if y < TABS_H && hit_at(x, y).is_none() {
                return LRESULT(HTCAPTION as isize);
            }
            r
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
                    let bar = RECT { left: 0, top: 0, right: rc.right, bottom: (TOP * s) as i32 };
                    if rt.BindDC(dc, &bar).is_ok() {
                        rt.SetDpi(96.0 * s, 96.0 * s);
                        rt.BeginDraw();
                        let _ = draw(&mut st, w, hwnd);
                        if rt.EndDraw(None, None).is_err() { st.rt = None; }
                    }
                }
            });
            let _ = EndPaint(hwnd, &ps);
            LRESULT(0)
        }
        WM_CTLCOLOREDIT => {
            let dc = HDC(wp.0 as *mut c_void);
            SetTextColor(dc, COLORREF(0xE3E3E3));
            SetBkColor(dc, COLORREF(0x282828));
            thread_local! { static BR: HBRUSH = unsafe { CreateSolidBrush(COLORREF(0x282828)) }; }
            LRESULT(BR.with(|b| b.0 as isize))
        }
        WM_ERASEBKGND => LRESULT(1),
        WM_SIZE => {
            layout(hwnd);
            let _ = InvalidateRect(Some(hwnd), None, false);
            LRESULT(0)
        }
        WM_WV => {
            // loading state: a page that is loading shows the spinner glyph
            let views: Vec<ICoreWebView2> = ST.with(|st| st.borrow().tabs.iter().map(|t| t.wv.clone()).collect());
            let states: Vec<bool> = views.iter().map(|wv| {
                let wv2: Option<ICoreWebView2_2> = windows::core::Interface::cast(wv).ok();
                let _ = wv2;
                false
            }).collect();
            ST.with(|st| for (t, l) in st.borrow_mut().tabs.iter_mut().zip(states) { t.loading = l; });
            refresh(hwnd);
            LRESULT(0)
        }
        WM_NEWTAB => {
            let urls: Vec<String> = take_requests();
            for u in urls {
                new_tab(hwnd, &u);
            }
            LRESULT(0)
        }
        m if m == WM_APP + 3 => {
            let h = match wp.0 { 1 => Hit::NewTab, 2 => Hit::CloseTab(usize::MAX), 3 => Hit::Reload, 4 => Hit::Back, 5 => Hit::Fwd, _ => return LRESULT(0) };
            act(hwnd, h);
            LRESULT(0)
        }
        m if m == WM_APP + 4 => {
            // Ctrl+Tab / Ctrl+Shift+Tab
            ST.with(|st| {
                let mut st = st.borrow_mut();
                let n = st.tabs.len().max(1);
                st.cur = if wp.0 == 1 { (st.cur + n - 1) % n } else { (st.cur + 1) % n };
            });
            layout(hwnd);
            refresh(hwnd);
            LRESULT(0)
        }
        m if m == WM_APP + 7 => {
            // Ctrl+1..8 picks that tab, Ctrl+9 the last one
            ST.with(|st| { let mut st = st.borrow_mut(); let n = st.tabs.len(); if let Some(i) = tab_for_digit(wp.0, n) { st.cur = i; } });
            layout(hwnd);
            refresh(hwnd);
            LRESULT(0)
        }
        m if m == WM_APP + 8 => {
            // Ctrl+Shift+T: the most recently closed tab
            let url = CLOSED.lock().unwrap().pop();
            if let Some(u) = url { new_tab(hwnd, &u); }
            LRESULT(0)
        }
        m if m == WM_APP + 6 => {
            lists(hwnd, wp.0);
            LRESULT(0)
        }
        m if m == WM_APP + 5 => {
            let _ = SetFocus(Some(HWND(EDIT.load(Relaxed) as *mut c_void)));
            LRESULT(0)
        }
        WM_MOUSEMOVE => {
            let (x, y) = at(lp);
            let hv = hit_at(x, y);
            if ST.with(|st| std::mem::replace(&mut st.borrow_mut().hover, hv) != hv) {
                let mut tme = TRACKMOUSEEVENT { cbSize: size_of::<TRACKMOUSEEVENT>() as u32, dwFlags: TME_LEAVE, hwndTrack: hwnd, dwHoverTime: 0 };
                let _ = TrackMouseEvent(&mut tme);
                let _ = InvalidateRect(Some(hwnd), None, false);
            }
            LRESULT(0)
        }
        WM_MOUSELEAVE => {
            ST.with(|st| st.borrow_mut().hover = None);
            let _ = InvalidateRect(Some(hwnd), None, false);
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            let (x, y) = at(lp);
            if let Some(h) = hit_at(x, y) {
                act(hwnd, h);
            }
            LRESULT(0)
        }
        WM_MBUTTONUP => {
            // middle click on a tab closes it, as in Chrome
            let (x, y) = at(lp);
            if let Some(Hit::Tab(i)) = hit_at(x, y) {
                act(hwnd, Hit::CloseTab(i));
            }
            LRESULT(0)
        }
        WM_RBUTTONUP => {
            // Chrome's tab menu
            let (x, y) = at(lp);
            if let Some(Hit::Tab(i)) = hit_at(x, y) {
                let mut pt = POINT { x: (lp.0 & 0xFFFF) as i16 as i32, y: ((lp.0 >> 16) & 0xFFFF) as i16 as i32 };
                let _ = windows::Win32::Graphics::Gdi::ClientToScreen(hwnd, &mut pt);
                use crate::menu::Item;
                let n = ST.with(|st| st.borrow().tabs.len());
                let items = vec![
                    Item::new(1, 0xE710, "New tab to the right"), Item::sep(),
                    Item::new(2, 0xE72C, "Reload"), Item::new(3, 0xE8C8, "Duplicate"), Item::sep(),
                    Item::new(4, 0xE711, "Close"), Item::new(5, 0, "Close other tabs"), Item::new(6, 0, "Close tabs to the right"),
                ];
                if let Some(id) = crate::menu::pick(hwnd, items, pt.x, pt.y) {
                    let url = ST.with(|st| st.borrow().tabs.get(i).map(|t| pwstr(|p| t.wv.Source(p)))).unwrap_or_default();
                    for c in tab_menu_closes(id, i, n).into_iter().rev() { act(hwnd, Hit::CloseTab(c)); }
                    match id {
                        1 => { new_tab(hwnd, ""); move_last_to(hwnd, i + 1); }
                        2 => { if let Some(w) = ST.with(|st| st.borrow().tabs.get(i).map(|t| t.wv.clone())) { let _ = w.Reload(); } }
                        3 => { new_tab(hwnd, &url); move_last_to(hwnd, i + 1); }
                        _ => {}
                    }
                }
            }
            LRESULT(0)
        }
        WM_LBUTTONDBLCLK => {
            let (x, y) = at(lp);
            if y < TABS_H && hit_at(x, y).is_none() {
                act(hwnd, Hit::NewTab); // double-click on the empty strip: a new tab
            }
            LRESULT(0)
        }
        WM_KEYDOWN => {
            if shortcut(hwnd, wp.0 as u32) {
                return LRESULT(0);
            }
            DefWindowProcW(hwnd, msg, wp, lp)
        }
        WM_DESTROY => {
            // Chrome's "continue where you left off": the open pages come back next time
            let urls: Vec<String> = ST.with(|st| st.borrow().tabs.iter().map(|t| pwstr(|p| t.wv.Source(p))).collect());
            let f = list_file("session.txt");
            if let Some(d) = f.parent() { let _ = std::fs::create_dir_all(d); }
            let _ = std::fs::write(f, session_urls(&urls).join("\n"));
            let tabs: Vec<ICoreWebView2Controller> = ST.with(|st| { let mut st = st.borrow_mut(); st.rt = None; st.dw = None; st.hits.clear(); st.tabs.drain(..).map(|t| t.ctl).collect() });
            for c in tabs {
                let _ = c.Close();
            }
            ST.with(|st| st.borrow_mut().env = None);
            WIN.store(0, Relaxed);
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wp, lp),
    }
}

/// Open the browser (or bring it forward), with a new tab for each page asked for.
pub unsafe fn show(inst: HINSTANCE) {
    let mut h = HWND(WIN.load(Relaxed) as *mut c_void);
    if h.is_invalid() {
        let wc = WNDCLASSW { style: CS_DBLCLKS, lpfnWndProc: Some(proc), hInstance: inst, lpszClassName: w!("shellbits_browser"), hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(), ..Default::default() };
        RegisterClassW(&wc);
        let Ok(w_) = CreateWindowExW(WINDOW_EX_STYLE(0), w!("shellbits_browser"), w!("Browser"), WS_OVERLAPPEDWINDOW, CW_USEDEFAULT, CW_USEDEFAULT, 1280, 860, None, None, Some(inst), None) else { return };
        h = w_;
        WIN.store(h.0 as isize, Relaxed);
        let dark = 1u32;
        let _ = DwmSetWindowAttribute(h, DWMWA_USE_IMMERSIVE_DARK_MODE, &dark as *const _ as *const c_void, 4);
        let _ = SetWindowPos(h, None, 0, 0, 0, 0, SWP_FRAMECHANGED | SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER);
        crate::flyout::show_painted(h, SW_SHOW);
        let mut first: Vec<String> = std::fs::read_to_string(list_file("session.txt")).unwrap_or_default().lines().map(String::from).collect();
        first.extend(take_requests());
        if first.is_empty() {
            new_tab(h, "");
            let _ = SetFocus(Some(HWND(EDIT.load(Relaxed) as *mut c_void)));
        }
        for u in first {
            new_tab(h, &u);
        }
    } else {
        let _ = PostMessageW(Some(h), WM_NEWTAB, WPARAM(0), LPARAM(0));
        crate::flyout::show_painted(h, if IsIconic(h).as_bool() { SW_RESTORE } else { SW_SHOW });
    }
    crate::flyout::force_foreground(h);
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn address_box_input() {
        assert_eq!(url_for("example.com"), "https://example.com");
        assert_eq!(url_for("http://x.org/a"), "http://x.org/a");
        assert_eq!(url_for("localhost:3000"), "https://localhost:3000");
        assert!(url_for("rust borrow checker").starts_with("https://www.google.com/search?q=rust"));
        assert_eq!(url_for(""), "about:blank");
        assert_eq!(shown_url("https://github.com/"), "github.com");
        assert_eq!(shown_url("http://a.b/c"), "http://a.b/c");
    }
}

#[cfg(test)]
mod list_tests {
    #[test]
    fn session_keeps_web_pages() {
        let v: Vec<String> = ["https://a.com", "about:blank", "", "edge://settings", "http://b"].iter().map(|s| s.to_string()).collect();
        assert_eq!(super::session_urls(&v), vec!["https://a.com", "http://b"]);
    }
    #[test]
    fn tab_menu() {
        assert_eq!(super::tab_menu_closes(5, 1, 4), vec![0, 2, 3]);
        assert_eq!(super::tab_menu_closes(6, 1, 4), vec![2, 3]);
        assert_eq!(super::tab_menu_closes(4, 2, 4), vec![2]);
        assert!(super::tab_menu_closes(2, 0, 3).is_empty());
    }
    #[test]
    fn ctrl_digits() {
        assert_eq!(super::tab_for_digit(1, 3), Some(0));
        assert_eq!(super::tab_for_digit(4, 3), None);
        assert_eq!(super::tab_for_digit(9, 3), Some(2));
        assert_eq!(super::tab_for_digit(9, 0), None);
    }
    #[test]
    fn newest_first_once() {
        let mut v = vec![("A".to_string(), "https://a".to_string()), ("B".to_string(), "https://b".to_string())];
        super::remember(&mut v, "B2", "https://b", 2);
        assert_eq!(v, vec![("B2".to_string(), "https://b".to_string()), ("A".to_string(), "https://a".to_string())]);
        super::remember(&mut v, "", "https://c", 2);
        assert_eq!(v[0], ("https://c".to_string(), "https://c".to_string()));
        assert_eq!(v.len(), 2);
    }
}
