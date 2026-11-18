//! Widgets board (`--widgets`, Win+W in shell mode): a panel down the left of the screen, like
//! Windows' own, with cards for the time, this PC (processor, memory, battery, disk), the month,
//! and headlines from BBC News' public RSS feed (labelled as such; a click opens the story).
//! It closes when it loses the focus, as Windows' does.
//! ponytail: no weather card (it needs your location; Windows asks for that, we don't guess it);
//! cards are fixed, not pinnable or movable.

use std::cell::RefCell;

use windows::core::w;
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Dwm::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::SystemInformation::*;
use windows::Win32::System::Power::{GetSystemPowerStatus, SYSTEM_POWER_STATUS};
use windows::Win32::System::Threading::GetSystemTimes;
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::WindowsAndMessaging::*;

const FEED: &str = "https://feeds.bbci.co.uk/news/rss.xml";
const WM_NEWS: u32 = WM_APP + 1;

#[derive(Default)]
struct St {
    news: Vec<(String, String)>, // title, link
    news_state: u8,              // 0 loading, 1 loaded, 2 could not load
    cpu: f32,
    last: Option<(u64, u64)>, // idle, total (100 ns)
    hits: Vec<(RECT, String)>,
}
thread_local! { static ST: RefCell<St> = RefCell::new(St::default()); }

/// Headlines from an RSS feed: (title, link) for each <item>, CDATA and entities undone.
pub fn parse_rss(xml: &str, max: usize) -> Vec<(String, String)> {
    let tag = |s: &str, t: &str| -> Option<String> {
        let a = s.find(&format!("<{t}>"))? + t.len() + 2;
        let b = a + s[a..].find(&format!("</{t}>"))?;
        let v = s[a..b].trim();
        let v = v.strip_prefix("<![CDATA[").and_then(|v| v.strip_suffix("]]>")).unwrap_or(v);
        Some(v.replace("&amp;", "&").replace("&quot;", "\"").replace("&#39;", "'").replace("&apos;", "'").replace("&lt;", "<").replace("&gt;", ">"))
    };
    xml.split("<item>").skip(1).filter_map(|it| Some((tag(it, "title")?, tag(it, "link")?))).filter(|(_, l)| l.starts_with("https://")).take(max).collect()
}

/// Processor use (0..1) between two GetSystemTimes readings (idle, kernel+user).
pub fn cpu_use(prev: (u64, u64), now: (u64, u64)) -> f32 {
    let (di, dt) = (now.0.saturating_sub(prev.0), now.1.saturating_sub(prev.1));
    if dt == 0 { 0.0 } else { (1.0 - di as f32 / dt as f32).clamp(0.0, 1.0) }
}

/// The month as rows of 7 day numbers (0 = blank), weeks starting on Sunday like Windows' en-US calendar.
pub fn month_grid(first_weekday: u16, days: u16) -> Vec<[u16; 7]> {
    let mut rows = Vec::new();
    let mut row = [0u16; 7];
    let mut col = first_weekday as usize % 7;
    for d in 1..=days {
        row[col] = d;
        col += 1;
        if col == 7 { rows.push(row); row = [0; 7]; col = 0; }
    }
    if col > 0 { rows.push(row); }
    rows
}

fn ft(f: FILETIME) -> u64 { (f.dwHighDateTime as u64) << 32 | f.dwLowDateTime as u64 }

unsafe fn sample_cpu() {
    let (mut i, mut k, mut u) = (FILETIME::default(), FILETIME::default(), FILETIME::default());
    if GetSystemTimes(Some(&mut i), Some(&mut k), Some(&mut u)).is_ok() {
        let now = (ft(i), ft(k) + ft(u));
        ST.with(|s| { let mut s = s.borrow_mut(); if let Some(p) = s.last { s.cpu = cpu_use(p, now); } s.last = Some(now); });
    }
}

fn fetch_news(hwnd: isize) {
    std::thread::spawn(move || {
        use std::os::windows::process::CommandExt;
        let out = std::process::Command::new("curl.exe").args(["-s", "-m", "15", FEED]).creation_flags(0x0800_0000).output();
        let list = out.ok().filter(|o| o.status.success()).map(|o| parse_rss(&String::from_utf8_lossy(&o.stdout), 6)).unwrap_or_default();
        let ok = !list.is_empty();
        let _ = PENDING.lock().map(|mut p| *p = Some(list));
        unsafe { let _ = PostMessageW(Some(HWND(hwnd as *mut _)), WM_NEWS, WPARAM(ok as usize), LPARAM(0)); }
    });
}
static PENDING: std::sync::Mutex<Option<Vec<(String, String)>>> = std::sync::Mutex::new(None);

unsafe fn paint(hwnd: HWND) {
    let mut ps = PAINTSTRUCT::default();
    let hdc = BeginPaint(hwnd, &mut ps);
    let mut rc = RECT::default();
    let _ = GetClientRect(hwnd, &mut rc);
    let s = GetDpiForWindow(hwnd) as f32 / 96.0;
    let px = |v: f32| (v * s) as i32;
    let dc = CreateCompatibleDC(Some(hdc));
    let bmp = CreateCompatibleBitmap(hdc, rc.right, rc.bottom);
    let old = SelectObject(dc, bmp.into());
    let fill = |r: RECT, c: u32| { let b = CreateSolidBrush(COLORREF(c)); FillRect(dc, &r, b); let _ = DeleteObject(b.into()); };
    fill(rc, 0x1F1F1F);
    SetBkMode(dc, TRANSPARENT);
    let font = |size: f32, weight: i32| CreateFontW(-px(size), 0, 0, 0, weight, 0, 0, 0, DEFAULT_CHARSET, OUT_DEFAULT_PRECIS, CLIP_DEFAULT_PRECIS, CLEARTYPE_QUALITY, 0, w!("Segoe UI"));
    let text = |t: &str, f: HFONT, r: RECT, c: u32, flags: DRAW_TEXT_FORMAT| {
        let o = SelectObject(dc, f.into());
        SetTextColor(dc, COLORREF(c));
        let mut v: Vec<u16> = t.encode_utf16().collect();
        let mut r = r;
        DrawTextW(dc, &mut v, &mut r, flags | DT_NOPREFIX);
        SelectObject(dc, o);
    };
    let (big, title, body, small) = (font(40.0, 300), font(15.0, 600), font(14.0, 400), font(12.0, 400));
    let card = |x: f32, y: f32, w: f32, h: f32| {
        let r = RECT { left: px(x), top: px(y), right: px(x + w), bottom: px(y + h) };
        let b = CreateSolidBrush(COLORREF(0x2C2C2C));
        let pen = CreatePen(PS_SOLID, 1, COLORREF(0x3A3A3A));
        let (ob, op) = (SelectObject(dc, b.into()), SelectObject(dc, pen.into()));
        let _ = RoundRect(dc, r.left, r.top, r.right, r.bottom, px(16.0), px(16.0));
        SelectObject(dc, ob); SelectObject(dc, op);
        let _ = DeleteObject(b.into()); let _ = DeleteObject(pen.into());
        r
    };
    let w = rc.right as f32 / s;
    let half = (w - 48.0) / 2.0;
    let t = GetLocalTime();
    const DAYS: [&str; 7] = ["Sunday", "Monday", "Tuesday", "Wednesday", "Thursday", "Friday", "Saturday"];
    const MONTHS: [&str; 12] = ["January", "February", "March", "April", "May", "June", "July", "August", "September", "October", "November", "December"];
    let hh = if t.wHour % 12 == 0 { 12 } else { t.wHour % 12 };
    text(&format!("{}, {} {}", DAYS[t.wDayOfWeek as usize % 7], MONTHS[(t.wMonth as usize + 11) % 12], t.wDay), title, RECT { left: px(16.0), top: px(14.0), right: px(w - 16.0), bottom: px(40.0) }, 0xFFFFFF, DT_SINGLELINE | DT_VCENTER);

    // time
    let r = card(16.0, 48.0, half, 150.0);
    text("Clock", small, RECT { left: r.left + px(14.0), top: r.top + px(10.0), ..r }, 0xBDBDBD, DT_SINGLELINE);
    text(&format!("{}:{:02} {}", hh, t.wMinute, if t.wHour < 12 { "AM" } else { "PM" }), big, r, 0xFFFFFF, DT_SINGLELINE | DT_VCENTER | DT_CENTER);

    // this PC
    let r = card(32.0 + half, 48.0, half, 150.0);
    text("This PC", small, RECT { left: r.left + px(14.0), top: r.top + px(10.0), ..r }, 0xBDBDBD, DT_SINGLELINE);
    let mut mem = MEMORYSTATUSEX { dwLength: size_of::<MEMORYSTATUSEX>() as u32, ..Default::default() };
    let _ = GlobalMemoryStatusEx(&mut mem);
    let mut pw = SYSTEM_POWER_STATUS::default();
    let battery = if GetSystemPowerStatus(&mut pw).is_ok() && pw.BatteryLifePercent <= 100 { format!("{}%{}", pw.BatteryLifePercent, if pw.ACLineStatus == 1 { ", plugged in" } else { "" }) } else { "No battery".into() };
    let (mut free, mut total) = (0u64, 0u64);
    let _ = windows::Win32::Storage::FileSystem::GetDiskFreeSpaceExW(w!("C:\\"), None, Some(&mut total), Some(&mut free));
    let cpu = ST.with(|s| s.borrow().cpu);
    let lines = [
        ("Processor", format!("{:.0}%", cpu * 100.0)),
        ("Memory", format!("{}% of {:.0} GB", mem.dwMemoryLoad, mem.ullTotalPhys as f64 / 1073741824.0)),
        ("Battery", battery),
        ("Disk C:", format!("{:.0} GB free of {:.0} GB", free as f64 / 1e9, total as f64 / 1e9)),
    ];
    for (k, (name, val)) in lines.iter().enumerate() {
        let y = r.top + px(36.0 + k as f32 * 26.0);
        text(name, body, RECT { left: r.left + px(14.0), top: y, right: r.right, bottom: y + px(24.0) }, 0xBDBDBD, DT_SINGLELINE | DT_VCENTER);
        text(val, body, RECT { left: r.left + px(110.0), top: y, right: r.right - px(10.0), bottom: y + px(24.0) }, 0xFFFFFF, DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS);
    }

    // calendar
    let r = card(16.0, 214.0, half, 230.0);
    text(&format!("{} {}", MONTHS[(t.wMonth as usize + 11) % 12], t.wYear), small, RECT { left: r.left + px(14.0), top: r.top + px(10.0), ..r }, 0xBDBDBD, DT_SINGLELINE);
    let first = { let mut st = SYSTEMTIME { wYear: t.wYear, wMonth: t.wMonth, wDay: 1, ..Default::default() }; let mut f = FILETIME::default(); let _ = windows::Win32::System::Time::SystemTimeToFileTime(&st, &mut f); let _ = windows::Win32::System::Time::FileTimeToSystemTime(&f, &mut st); st.wDayOfWeek };
    let days = match t.wMonth { 2 => if (t.wYear % 4 == 0 && t.wYear % 100 != 0) || t.wYear % 400 == 0 { 29 } else { 28 }, 4 | 6 | 9 | 11 => 30, _ => 31 };
    let cw = (half - 28.0) / 7.0;
    for (c, d) in ["S", "M", "T", "W", "T", "F", "S"].iter().enumerate() {
        let x = r.left + px(14.0 + c as f32 * cw);
        text(d, small, RECT { left: x, top: r.top + px(34.0), right: x + px(cw), bottom: r.top + px(54.0) }, 0x9A9A9A, DT_SINGLELINE | DT_CENTER);
    }
    for (row, week) in month_grid(first, days).iter().enumerate() {
        for (c, d) in week.iter().enumerate().filter(|(_, d)| **d > 0) {
            let x = r.left + px(14.0 + c as f32 * cw);
            let y = r.top + px(58.0 + row as f32 * 27.0);
            let cell = RECT { left: x, top: y, right: x + px(cw), bottom: y + px(24.0) };
            if *d == t.wDay {
                let b = CreateSolidBrush(COLORREF(0xFFC24C)); // accent (BGR)
                let o = SelectObject(dc, b.into());
                let n = SelectObject(dc, GetStockObject(NULL_PEN));
                let cx = (cell.left + cell.right) / 2;
                let _ = Ellipse(dc, cx - px(12.0), cell.top, cx + px(12.0), cell.top + px(24.0));
                SelectObject(dc, o); SelectObject(dc, n);
                let _ = DeleteObject(b.into());
            }
            text(&d.to_string(), body, cell, if *d == t.wDay { 0x000000 } else { 0xFFFFFF }, DT_SINGLELINE | DT_CENTER | DT_VCENTER);
        }
    }

    // news
    let r = card(32.0 + half, 214.0, half, 230.0);
    text("BBC News \u{2022} top stories", small, RECT { left: r.left + px(14.0), top: r.top + px(10.0), ..r }, 0xBDBDBD, DT_SINGLELINE);
    let mut hits = Vec::new();
    ST.with(|st| {
        let st = st.borrow();
        match st.news_state {
            0 => text("Loading\u{2026}", body, RECT { left: r.left + px(14.0), top: r.top + px(40.0), ..r }, 0xBDBDBD, DT_SINGLELINE),
            2 => text("Headlines couldn't be loaded.", body, RECT { left: r.left + px(14.0), top: r.top + px(40.0), ..r }, 0xBDBDBD, DT_SINGLELINE),
            _ => for (k, (title_, link)) in st.news.iter().take(6).enumerate() {
                let y = r.top + px(34.0 + k as f32 * 31.0);
                let line = RECT { left: r.left + px(14.0), top: y, right: r.right - px(12.0), bottom: y + px(28.0) };
                text(title_, body, line, 0xFFFFFF, DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS);
                hits.push((line, link.clone()));
            },
        }
    });
    ST.with(|st| st.borrow_mut().hits = hits);
    text("Weather needs your location, which this board doesn't ask for.", small, RECT { left: px(16.0), top: px(456.0), right: px(w - 16.0), bottom: px(480.0) }, 0x8A8A8A, DT_SINGLELINE);

    for f in [big, title, body, small] { let _ = DeleteObject(f.into()); }
    let _ = BitBlt(hdc, 0, 0, rc.right, rc.bottom, Some(dc), 0, 0, SRCCOPY);
    SelectObject(dc, old);
    let _ = DeleteObject(bmp.into());
    let _ = DeleteDC(dc);
    let _ = EndPaint(hwnd, &ps);
}

unsafe extern "system" fn proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_PAINT => { paint(hwnd); LRESULT(0) }
        WM_ERASEBKGND => LRESULT(1),
        WM_TIMER => { sample_cpu(); let _ = InvalidateRect(Some(hwnd), None, false); LRESULT(0) }
        WM_NEWS => {
            let list = PENDING.lock().ok().and_then(|mut p| p.take()).unwrap_or_default();
            ST.with(|s| { let mut s = s.borrow_mut(); s.news_state = if list.is_empty() { 2 } else { 1 }; s.news = list; });
            let _ = InvalidateRect(Some(hwnd), None, false);
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            let (x, y) = ((lp.0 & 0xFFFF) as i16 as i32, ((lp.0 >> 16) & 0xFFFF) as i16 as i32);
            let link = ST.with(|s| s.borrow().hits.iter().find(|(r, _)| x >= r.left && x < r.right && y >= r.top && y < r.bottom).map(|h| h.1.clone()));
            if let Some(l) = link.filter(|l| l.starts_with("https://")) {
                windows::Win32::UI::Shell::ShellExecuteW(None, w!("open"), &windows::core::HSTRING::from(l), None, None, SW_SHOWNORMAL);
            }
            LRESULT(0)
        }
        WM_KEYDOWN if wp.0 == 0x1B => { let _ = DestroyWindow(hwnd); LRESULT(0) }
        WM_ACTIVATE if (wp.0 & 0xFFFF) == 0 => { let _ = DestroyWindow(hwnd); LRESULT(0) } // clicked away: closes, like Windows'
        WM_DESTROY => { PostQuitMessage(0); LRESULT(0) }
        _ => DefWindowProcW(hwnd, msg, wp, lp),
    }
}

pub fn run() {
    unsafe {
        let inst = windows::Win32::System::LibraryLoader::GetModuleHandleW(None).unwrap_or_default();
        let wc = WNDCLASSW { lpfnWndProc: Some(proc), hInstance: inst.into(), lpszClassName: w!("shellbits_widgets"), hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(), ..Default::default() };
        RegisterClassW(&wc);
        let mut work = RECT::default();
        let _ = SystemParametersInfoW(SPI_GETWORKAREA, 0, Some(&mut work as *mut _ as *mut _), SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0));
        let s = windows::Win32::UI::HiDpi::GetDpiForSystem() as f32 / 96.0;
        let (w, h) = ((720.0 * s) as i32, (496.0 * s) as i32);
        let Ok(hwnd) = CreateWindowExW(WS_EX_TOOLWINDOW | WS_EX_TOPMOST, w!("shellbits_widgets"), w!("Widgets"), WS_POPUP | WS_VISIBLE, work.left + (12.0 * s) as i32, work.top + (12.0 * s) as i32, w, h, None, None, Some(inst.into()), None) else { return };
        let (dark, round) = (1u32, 2u32);
        let _ = DwmSetWindowAttribute(hwnd, DWMWA_USE_IMMERSIVE_DARK_MODE, &dark as *const _ as *const _, 4);
        let _ = DwmSetWindowAttribute(hwnd, DWMWA_WINDOW_CORNER_PREFERENCE, &round as *const _ as *const _, 4);
        let _ = SetForegroundWindow(hwnd);
        sample_cpu();
        SetTimer(Some(hwnd), 1, 1000, None);
        fetch_news(hwnd.0 as isize);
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
    fn rss_items() {
        let x = "<rss><channel><title>BBC</title><item><title><![CDATA[Big &amp; news]]></title><link>https://bbc.co.uk/a</link></item><item><title>Two</title><link>http://x</link></item></channel></rss>";
        assert_eq!(super::parse_rss(x, 6), vec![("Big & news".to_string(), "https://bbc.co.uk/a".to_string())]);
    }
    #[test]
    fn cpu_and_calendar() {
        assert_eq!(super::cpu_use((100, 1000), (150, 1100)), 0.5);
        let g = super::month_grid(0, 30); // November 2026 starts on a Sunday
        assert_eq!(g.len(), 5);
        assert_eq!(g[0], [1, 2, 3, 4, 5, 6, 7]);
        assert_eq!(super::month_grid(3, 31)[0], [0, 0, 0, 1, 2, 3, 4]);
    }
}
