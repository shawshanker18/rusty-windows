//! Task Manager, Processes page: every process grouped under its program (Chrome's 30 processes are
//! one row, expandable), split into Apps (programs with a window) and Background processes, with live
//! CPU and private memory refreshed every second, sortable columns and End task. Windows' own Task
//! Manager costs ~60-90 MB; this one is a window in the apps process.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::ffi::c_void;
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
use windows::Win32::System::Diagnostics::ToolHelp::*;
use windows::Win32::System::ProcessStatus::*;
use windows::Win32::System::SystemInformation::*;
use windows::Win32::System::Threading::*;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::flyout::{rect, rrect};
use crate::quick::rgb;

pub static WIN: AtomicIsize = AtomicIsize::new(0);
const HEAD: f32 = 112.0; // title + toolbar + column headers
const ROW: f32 = 36.0;

// ======================= pure parts =======================

#[derive(Clone, Debug, PartialEq)]
pub struct Proc {
    pub pid: u32,
    pub exe: String,  // file name, e.g. chrome.exe
    pub path: String, // full path when readable
    pub cpu: f32,     // %
    pub mem: u64,     // private bytes
}

/// One row of the list: a program and its processes.
#[derive(Clone, Debug, PartialEq)]
pub struct Group {
    pub key: String, // exe name, lower case
    pub name: String,
    pub path: String,
    pub app: bool,
    pub cpu: f32,
    pub mem: u64,
    pub procs: Vec<Proc>,
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Sort { Name, Cpu, Mem }

/// Group processes by program; `windowed` are pids that own a visible window (their program is an app).
pub fn group(procs: &[Proc], windowed: &HashSet<u32>, names: &HashMap<String, String>, sort: Sort) -> Vec<Group> {
    let mut map: HashMap<String, Group> = HashMap::new();
    for p in procs {
        let key = p.exe.to_lowercase();
        let g = map.entry(key.clone()).or_insert_with(|| Group {
            name: names.get(&key).cloned().unwrap_or_else(|| p.exe.trim_end_matches(".exe").trim_end_matches(".EXE").to_string()),
            key,
            path: String::new(),
            app: false,
            cpu: 0.0,
            mem: 0,
            procs: Vec::new(),
        });
        if g.path.is_empty() {
            g.path = p.path.clone();
        }
        g.app |= windowed.contains(&p.pid);
        g.cpu += p.cpu;
        g.mem += p.mem;
        g.procs.push(p.clone());
    }
    let mut v: Vec<Group> = map.into_values().collect();
    match sort {
        Sort::Name => v.sort_by_key(|g| g.name.to_lowercase()),
        Sort::Cpu => v.sort_by(|a, b| b.cpu.total_cmp(&a.cpu).then(b.mem.cmp(&a.mem))),
        Sort::Mem => v.sort_by(|a, b| b.mem.cmp(&a.mem)),
    }
    for g in &mut v {
        g.procs.sort_by(|a, b| b.mem.cmp(&a.mem));
    }
    v.sort_by_key(|g| !g.app); // Apps first, stable inside each part
    v
}

/// CPU % from the change in a process's CPU time over an interval (both in 100 ns units).
pub fn cpu_pct(delta_cpu: u64, delta_wall: u64, cpus: u32) -> f32 {
    if delta_wall == 0 || cpus == 0 { 0.0 } else { (delta_cpu as f64 / (delta_wall as f64 * cpus as f64) * 100.0).min(100.0) as f32 }
}

/// "123.4 MB" as Task Manager writes memory.
pub fn mem_text(b: u64) -> String {
    let mb = b as f64 / (1024.0 * 1024.0);
    if mb >= 1024.0 * 10.0 { format!("{:.1} GB", mb / 1024.0) } else { format!("{mb:.1} MB") }
}

/// The cell tint Task Manager uses: darker to brighter amber as the share rises (0..1).
pub fn heat(share: f32) -> u32 {
    let s = share.clamp(0.0, 1.0);
    let lerp = |a: u32, b: u32| (a as f32 + (b as f32 - a as f32) * s) as u32;
    lerp(0x2B, 0x6B) << 16 | lerp(0x2B, 0x52) << 8 | lerp(0x2B, 0x14)
}

// ======================= sampling =======================

fn ft(f: FILETIME) -> u64 {
    (f.dwHighDateTime as u64) << 32 | f.dwLowDateTime as u64
}

#[derive(Default)]
struct Sampler {
    prev: HashMap<u32, u64>, // pid -> CPU time
    prev_wall: u64,
    prev_sys: (u64, u64),    // (idle, kernel+user) for the total
    names: HashMap<String, String>,
}

impl Sampler {
    /// All processes with CPU % since the last call, the total CPU % and memory load %.
    unsafe fn sample(&mut self) -> (Vec<Proc>, f32, u32) {
        let mut out = Vec::new();
        let mut si = SYSTEM_INFO::default();
        GetSystemInfo(&mut si);
        let cpus = si.dwNumberOfProcessors.max(1);
        let wall = ft(GetSystemTimeAsFileTime());
        let dwall = wall.saturating_sub(self.prev_wall);
        let mut now = HashMap::new();
        if let Ok(snap) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) {
            let mut e = PROCESSENTRY32W { dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32, ..Default::default() };
            let mut ok = Process32FirstW(snap, &mut e).is_ok();
            while ok {
                let pid = e.th32ProcessID;
                let n = e.szExeFile.iter().position(|&c| c == 0).unwrap_or(260);
                let exe = String::from_utf16_lossy(&e.szExeFile[..n]);
                if pid != 0 {
                    let (mut cpu_t, mut mem, mut path) = (None, 0u64, String::new());
                    if let Ok(h) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) {
                        let (mut c, mut x, mut k, mut u) = Default::default();
                        if GetProcessTimes(h, &mut c, &mut x, &mut k, &mut u).is_ok() {
                            cpu_t = Some(ft(k) + ft(u));
                        }
                        let mut pmc = PROCESS_MEMORY_COUNTERS_EX::default();
                        if GetProcessMemoryInfo(h, &mut pmc as *mut _ as *mut PROCESS_MEMORY_COUNTERS, std::mem::size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32).is_ok() {
                            mem = pmc.PrivateUsage as u64;
                        }
                        let mut buf = [0u16; 1024];
                        let mut len = buf.len() as u32;
                        if QueryFullProcessImageNameW(h, PROCESS_NAME_WIN32, windows::core::PWSTR(buf.as_mut_ptr()), &mut len).is_ok() {
                            path = String::from_utf16_lossy(&buf[..len as usize]);
                        }
                        let _ = CloseHandle(h);
                    }
                    let cpu = match (cpu_t, self.prev.get(&pid)) {
                        (Some(t), Some(&p)) => cpu_pct(t.saturating_sub(p), dwall, cpus),
                        _ => 0.0,
                    };
                    if let Some(t) = cpu_t {
                        now.insert(pid, t);
                    }
                    let key = exe.to_lowercase();
                    if !self.names.contains_key(&key) && !path.is_empty() {
                        self.names.insert(key, description(&path).unwrap_or_else(|| exe.trim_end_matches(".exe").to_string()));
                    }
                    out.push(Proc { pid, exe, path, cpu, mem });
                }
                ok = Process32NextW(snap, &mut e).is_ok();
            }
            let _ = CloseHandle(snap);
        }
        self.prev = now;
        self.prev_wall = wall;
        // the whole machine, like the column header's figure
        let (mut i, mut k, mut u) = Default::default();
        let mut total = 0.0;
        if GetSystemTimes(Some(&mut i), Some(&mut k), Some(&mut u)).is_ok() {
            let (idle, busy) = (ft(i), ft(k) + ft(u));
            let (di, db) = (idle.saturating_sub(self.prev_sys.0), busy.saturating_sub(self.prev_sys.1));
            if db > 0 && self.prev_sys.1 > 0 {
                total = ((db - di.min(db)) as f64 / db as f64 * 100.0) as f32;
            }
            self.prev_sys = (idle, busy);
        }
        let mut ms = MEMORYSTATUSEX { dwLength: std::mem::size_of::<MEMORYSTATUSEX>() as u32, ..Default::default() };
        let _ = GlobalMemoryStatusEx(&mut ms);
        (out, total, ms.dwMemoryLoad)
    }
}

/// A program's own description ("Google Chrome") from its version resource.
unsafe fn description(path: &str) -> Option<String> {
    use windows::Win32::Storage::FileSystem::*;
    let p = HSTRING::from(path);
    let size = GetFileVersionInfoSizeW(&p, None);
    if size == 0 { return None; }
    let mut data = vec![0u8; size as usize];
    GetFileVersionInfoW(&p, None, size, data.as_mut_ptr() as *mut c_void).ok()?;
    let (mut ptr, mut len) = (std::ptr::null_mut(), 0u32);
    if !VerQueryValueW(data.as_ptr() as *const c_void, w!("\\VarFileInfo\\Translation"), &mut ptr, &mut len).as_bool() || len < 4 { return None; }
    let tr = std::slice::from_raw_parts(ptr as *const u16, 2);
    let key = format!("\\StringFileInfo\\{:04x}{:04x}\\FileDescription", tr[0], tr[1]);
    if !VerQueryValueW(data.as_ptr() as *const c_void, &HSTRING::from(key), &mut ptr, &mut len).as_bool() || len == 0 { return None; }
    let s = String::from_utf16_lossy(std::slice::from_raw_parts(ptr as *const u16, len as usize)).trim_end_matches('\0').trim().to_string();
    (!s.is_empty()).then_some(s)
}

/// Pids that own a visible, unowned window with a title (what Task Manager calls apps).
unsafe fn windowed() -> HashSet<u32> {
    unsafe extern "system" fn each(h: HWND, lp: LPARAM) -> windows::core::BOOL {
        let set = &mut *(lp.0 as *mut HashSet<u32>);
        if IsWindowVisible(h).as_bool() && GetWindow(h, GW_OWNER).map_or(true, |o| o.is_invalid()) && GetWindowTextLengthW(h) > 0
            && GetWindowLongW(h, GWL_EXSTYLE) as u32 & WS_EX_TOOLWINDOW.0 == 0 {
            let mut pid = 0;
            GetWindowThreadProcessId(h, Some(&mut pid));
            set.insert(pid);
        }
        true.into()
    }
    let mut set = HashSet::new();
    let _ = EnumWindows(Some(each), LPARAM(&mut set as *mut _ as isize));
    set
}

// ======================= state =======================

#[derive(Clone, Copy, PartialEq, Debug)]
enum Act { Row(usize), Chevron(usize), Sort(Sort), End }

/// A visible line: a group, or one process of an open group.
#[derive(Clone)]
enum Line { Head(String), G(usize), P(usize, usize) }

#[derive(Default)]
struct State {
    sampler: Sampler,
    groups: Vec<Group>,
    total_cpu: f32,
    mem_load: u32,
    sort: Option<Sort>,
    open: HashSet<String>,
    sel: Option<(String, Option<u32>)>, // group key, or one of its pids
    scroll: f32,
    hover: Option<Act>,
    hits: Vec<(D2D_RECT_F, Act)>,
    lines: Vec<Line>,
    icons: HashMap<String, Option<ID2D1Bitmap>>,
    rt: Option<ID2D1DCRenderTarget>,
    dw: Option<IDWriteFactory>,
    wic: Option<IWICImagingFactory>,
}

thread_local! {
    static ST: RefCell<State> = RefCell::new(State::default());
}

unsafe fn refresh(st: &mut State) {
    let (procs, total, load) = st.sampler.sample();
    st.groups = group(&procs, &windowed(), &st.sampler.names, st.sort.unwrap_or(Sort::Name));
    st.total_cpu = total;
    st.mem_load = load;
}

fn lines(st: &State) -> Vec<Line> {
    let mut v = Vec::new();
    for (app, head) in [(true, "Apps"), (false, "Background processes")] {
        let ids: Vec<usize> = st.groups.iter().enumerate().filter(|g| g.1.app == app).map(|g| g.0).collect();
        if ids.is_empty() { continue; }
        v.push(Line::Head(format!("{head} ({})", ids.len())));
        for i in ids {
            v.push(Line::G(i));
            if st.open.contains(&st.groups[i].key) && st.groups[i].procs.len() > 1 {
                v.extend((0..st.groups[i].procs.len()).map(|k| Line::P(i, k)));
            }
        }
    }
    v
}

unsafe fn icon(st: &mut State, key: &str, path: &str) -> Option<ID2D1Bitmap> {
    if let Some(b) = st.icons.get(key) {
        return b.clone();
    }
    let b = (|| -> Option<ID2D1Bitmap> {
        if path.is_empty() { return None; }
        if st.wic.is_none() {
            st.wic = CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER).ok();
        }
        let px = crate::launcher::icon_pixels(st.wic.as_ref()?, path, 16).ok()?;
        let props = D2D1_BITMAP_PROPERTIES { pixelFormat: D2D1_PIXEL_FORMAT { format: DXGI_FORMAT_B8G8R8A8_UNORM, alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED }, dpiX: 96.0, dpiY: 96.0 };
        st.rt.as_ref()?.CreateBitmap(D2D_SIZE_U { width: 16, height: 16 }, Some(px.as_ptr() as *const c_void), 64, &props).ok()
    })();
    st.icons.insert(key.to_string(), b.clone());
    b
}

unsafe fn make_rt(st: &mut State) -> windows::core::Result<()> {
    if st.rt.is_none() {
        let f: ID2D1Factory = D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None)?;
        let props = D2D1_RENDER_TARGET_PROPERTIES { pixelFormat: D2D1_PIXEL_FORMAT { format: DXGI_FORMAT_B8G8R8A8_UNORM, alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED }, ..Default::default() };
        st.rt = Some(f.CreateDCRenderTarget(&props)?);
        st.dw = Some(DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED)?);
        st.icons.clear();
    }
    Ok(())
}

// ======================= drawing =======================

unsafe fn draw(st: &mut State, w: f32, h: f32) -> windows::core::Result<()> {
    let rt = st.rt.clone().unwrap();
    let dw = st.dw.clone().unwrap();
    rt.Clear(Some(&rgb(0x202020)));
    let b = |v: u32| rt.CreateSolidColorBrush(&rgb(v), None);
    let font = |size: f32, weight, align| -> windows::core::Result<IDWriteTextFormat> {
        let t = dw.CreateTextFormat(w!("Segoe UI Variable Text"), None, weight, DWRITE_FONT_STYLE_NORMAL, DWRITE_FONT_STRETCH_NORMAL, size, w!("en-us"))?;
        t.SetTextAlignment(align)?;
        t.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER)?;
        t.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP)?;
        let trim = DWRITE_TRIMMING { granularity: DWRITE_TRIMMING_GRANULARITY_CHARACTER, ..Default::default() };
        t.SetTrimming(&trim, None)?;
        Ok(t)
    };
    let txt = |s: &str, f: &IDWriteTextFormat, r: D2D_RECT_F, br: &ID2D1SolidColorBrush| {
        let u: Vec<u16> = s.encode_utf16().collect();
        rt.DrawText(&u, f, &r, br, D2D1_DRAW_TEXT_OPTIONS_CLIP, DWRITE_MEASURING_MODE_NATURAL);
    };
    let (white, soft) = (b(0xFFFFFF)?, b(0xC5C5C5)?);
    let left = font(14.0, DWRITE_FONT_WEIGHT_NORMAL, DWRITE_TEXT_ALIGNMENT_LEADING)?;
    let right = font(14.0, DWRITE_FONT_WEIGHT_NORMAL, DWRITE_TEXT_ALIGNMENT_TRAILING)?;
    let small_r = font(12.0, DWRITE_FONT_WEIGHT_NORMAL, DWRITE_TEXT_ALIGNMENT_TRAILING)?;
    let big_r = font(18.0, DWRITE_FONT_WEIGHT_SEMI_BOLD, DWRITE_TEXT_ALIGNMENT_TRAILING)?;
    let bold = font(14.0, DWRITE_FONT_WEIGHT_SEMI_BOLD, DWRITE_TEXT_ALIGNMENT_LEADING)?;
    let glyphs = dw.CreateTextFormat(w!("Segoe Fluent Icons"), None, DWRITE_FONT_WEIGHT_NORMAL, DWRITE_FONT_STYLE_NORMAL, DWRITE_FONT_STRETCH_NORMAL, 12.0, w!("en-us"))?;
    glyphs.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_CENTER)?;
    glyphs.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER)?;
    let mut hits = Vec::new();

    // title row and the End task button
    txt("Processes", &font(20.0, DWRITE_FONT_WEIGHT_SEMI_BOLD, DWRITE_TEXT_ALIGNMENT_LEADING)?, rect(24.0, 8.0, 400.0, 52.0), &white);
    let er = rect(w - 140.0, 14.0, w - 24.0, 46.0);
    let can = st.sel.is_some();
    rt.FillRoundedRectangle(&rrect(er, 4.0), &b(if !can { 0x2A2A2A } else if st.hover == Some(Act::End) { 0x3A3A3A } else { 0x2D2D2D })?);
    txt("\u{E711}", &glyphs, rect(er.left + 8.0, er.top, er.left + 28.0, er.bottom), &b(if can { 0xFFFFFF } else { 0x6A6A6A })?);
    txt("End task", &left, rect(er.left + 34.0, er.top, er.right, er.bottom), &b(if can { 0xFFFFFF } else { 0x6A6A6A })?);
    if can { hits.push((er, Act::End)); }

    // column headers with the machine's totals, as Task Manager shows them
    let (cx, mx) = (w - 230.0, w - 24.0); // right edges: CPU column, Memory column
    let hy = 60.0;
    rt.FillRectangle(&rect(0.0, HEAD - 1.0, w, HEAD), &b(0x333333)?);
    let nr = rect(16.0, hy, cx - 140.0, HEAD - 1.0);
    if st.hover == Some(Act::Sort(Sort::Name)) { rt.FillRectangle(&nr, &b(0x2A2A2A)?); }
    txt(&format!("Name{}", if st.sort == Some(Sort::Name) { " \u{2191}" } else { "" }), &font(12.0, DWRITE_FONT_WEIGHT_NORMAL, DWRITE_TEXT_ALIGNMENT_LEADING)?, rect(28.0, hy + 26.0, nr.right, HEAD - 1.0), &soft);
    hits.push((nr, Act::Sort(Sort::Name)));
    let mut col = |s: Sort, label: &str, top: String, r: D2D_RECT_F| -> windows::core::Result<()> {
        if st.hover == Some(Act::Sort(s)) { rt.FillRectangle(&r, &b(0x2A2A2A)?); }
        txt(&top, &big_r, rect(r.left, r.top, r.right - 8.0, r.top + 28.0), &white);
        let arrow = if st.sort == Some(s) { if s == Sort::Name { " \u{2191}" } else { " \u{2193}" } } else { "" };
        txt(&format!("{label}{arrow}"), &small_r, rect(r.left, r.top + 26.0, r.right - 8.0, r.bottom), &soft);
        hits.push((r, Act::Sort(s)));
        Ok(())
    };
    col(Sort::Cpu, "CPU", format!("{:.0}%", st.total_cpu), rect(cx - 110.0, hy, cx, HEAD - 1.0))?;
    col(Sort::Mem, "Memory", format!("{}%", st.mem_load), rect(mx - 180.0, hy, mx, HEAD - 1.0))?;

    // the list
    let all = lines(st);
    let content = all.len() as f32 * ROW;
    st.scroll = st.scroll.clamp(0.0, (content - (h - HEAD)).max(0.0));
    rt.PushAxisAlignedClip(&rect(0.0, HEAD, w, h), D2D1_ANTIALIAS_MODE_ALIASED);
    let total_mem: u64 = st.groups.iter().map(|g| g.mem).sum::<u64>().max(1);
    let first = (st.scroll / ROW) as usize;
    for (n, line) in all.iter().enumerate().skip(first) {
        let y = HEAD + n as f32 * ROW - st.scroll;
        if y > h { break; }
        let r = rect(0.0, y, w, y + ROW);
        match line {
            Line::Head(t) => txt(t, &bold, rect(28.0, y + 6.0, w, y + ROW), &white),
            Line::G(i) | Line::P(i, _) => {
                let (gi, pk) = match line { Line::P(i, k) => (*i, Some(*k)), _ => (*i, None) };
                let g = st.groups[gi].clone();
                let (cpu, mem, label, pid) = match pk {
                    Some(k) => { let p = &g.procs[k]; (p.cpu, p.mem, format!("{}  ({})", p.exe, p.pid), Some(p.pid)) }
                    None => (g.cpu, g.mem, if g.procs.len() > 1 { format!("{} ({})", g.name, g.procs.len()) } else { g.name.clone() }, None),
                };
                let selected = st.sel.as_ref() == Some(&(g.key.clone(), pid));
                if selected {
                    rt.FillRectangle(&r, &b(0x2F3B48)?);
                } else if st.hover == Some(Act::Row(n)) {
                    rt.FillRectangle(&r, &b(0x2A2A2A)?);
                }
                // CPU and memory cells tinted by their share, like Task Manager's heat map
                rt.FillRectangle(&rect(cx - 110.0, y, cx, y + ROW - 1.0), &b(heat(cpu / 25.0))?);
                rt.FillRectangle(&rect(mx - 180.0, y, mx, y + ROW - 1.0), &b(heat(mem as f32 / total_mem as f32 * 4.0))?);
                let indent = if pk.is_some() { 56.0 } else { 28.0 };
                if pk.is_none() && g.procs.len() > 1 {
                    let cr = rect(8.0, y, 26.0, y + ROW);
                    txt(if st.open.contains(&g.key) { "\u{E70D}" } else { "\u{E76C}" }, &glyphs, cr, &soft);
                    hits.push((cr, Act::Chevron(n)));
                }
                let key = g.key.clone();
                if let Some(bmp) = icon(st, &key, &g.path) {
                    rt.DrawBitmap(&bmp, Some(&rect(indent, y + 10.0, indent + 16.0, y + 26.0)), 1.0, D2D1_BITMAP_INTERPOLATION_MODE_LINEAR, None);
                }
                txt(&label, &left, rect(indent + 26.0, y, cx - 150.0, y + ROW), &white);
                txt(&format!("{cpu:.1}%"), &right, rect(cx - 110.0, y, cx - 8.0, y + ROW), &white);
                txt(&mem_text(mem), &right, rect(mx - 180.0, y, mx - 8.0, y + ROW), &white);
                hits.push((r, Act::Row(n)));
            }
        }
    }
    rt.PopAxisAlignedClip();
    // chevrons were pushed before their rows: rows must not shadow them, so chevrons go first
    hits.sort_by_key(|h| !matches!(h.1, Act::Chevron(_) | Act::End | Act::Sort(_)));
    st.hits = hits;
    st.lines = all;
    Ok(())
}

// ======================= input =======================

/// Ask, then end the processes. Called with no state borrowed.
unsafe fn confirm_and_end(hwnd: HWND, what: String, pids: Vec<u32>) {
    let text = format!("End {what}?\n\nAny unsaved work in it will be lost.");
    if MessageBoxW(Some(hwnd), &HSTRING::from(text), w!("Task Manager"), MB_OKCANCEL | MB_ICONWARNING | MB_DEFBUTTON2) != IDOK {
        return;
    }
    let own = GetCurrentProcessId();
    for p in pids.into_iter().filter(|&p| p != own) {
        if let Ok(h) = OpenProcess(PROCESS_TERMINATE, false, p) {
            let _ = TerminateProcess(h, 1);
            let _ = CloseHandle(h);
        }
    }
}

fn pending_end(st: &State) -> Option<(String, Vec<u32>)> {
    let (key, pid) = st.sel.clone()?;
    let g = st.groups.iter().find(|g| g.key == key)?;
    Some(match pid {
        Some(p) => (format!("{} (process {p})", g.name), vec![p]),
        None => (format!("{} ({} processes)", g.name, g.procs.len()), g.procs.iter().map(|p| p.pid).collect()),
    })
}

unsafe fn click(st: &mut State, a: Act) -> bool {
    match a {
        Act::Row(n) | Act::Chevron(n) => {
            let Some(line) = st.lines.get(n).cloned() else { return false };
            match line {
                Line::G(i) => {
                    let key = st.groups[i].key.clone();
                    if matches!(a, Act::Chevron(_)) {
                        if !st.open.remove(&key) { st.open.insert(key); }
                    } else {
                        st.sel = Some((key, None));
                    }
                }
                Line::P(i, k) => st.sel = Some((st.groups[i].key.clone(), Some(st.groups[i].procs[k].pid))),
                Line::Head(_) => {}
            }
            false
        }
        Act::Sort(s) => {
            st.sort = Some(s);
            let sort = s;
            let mut g = std::mem::take(&mut st.groups);
            let procs: Vec<Proc> = g.drain(..).flat_map(|g| g.procs).collect();
            st.groups = group(&procs, &windowed(), &st.sampler.names, sort);
            false
        }
        Act::End => true,
    }
}

unsafe extern "system" fn proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if ST.with(|s| s.try_borrow_mut().is_err()) {
        return DefWindowProcW(hwnd, msg, wp, lp);
    }
    let mut rc = RECT::default();
    let _ = GetClientRect(hwnd, &mut rc);
    let (w, h) = (rc.right as f32, rc.bottom as f32);
    let pt = || ((lp.0 & 0xFFFF) as i16 as f32, ((lp.0 >> 16) & 0xFFFF) as i16 as f32);
    let repaint = || { let _ = InvalidateRect(Some(hwnd), None, false); };
    let end = |want: bool| {
        if want {
            if let Some((what, pids)) = ST.with(|s| pending_end(&s.borrow())) {
                confirm_and_end(hwnd, what, pids);
                ST.with(|s| { let mut st = s.borrow_mut(); st.sel = None; refresh(&mut st); });
            }
        }
    };
    match msg {
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let dc = BeginPaint(hwnd, &mut ps);
            ST.with(|s| {
                let mut st = s.borrow_mut();
                if make_rt(&mut st).is_ok() {
                    let rt = st.rt.clone().unwrap();
                    if rt.BindDC(dc, &rc).is_ok() {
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
        WM_SIZE => { repaint(); LRESULT(0) }
        WM_TIMER => {
            ST.with(|s| refresh(&mut s.borrow_mut()));
            repaint();
            LRESULT(0)
        }
        WM_MOUSEWHEEL => {
            let d = ((wp.0 >> 16) & 0xFFFF) as i16 as f32;
            ST.with(|s| s.borrow_mut().scroll -= d / 120.0 * ROW * 3.0);
            repaint();
            LRESULT(0)
        }
        WM_MOUSEMOVE => {
            let (x, y) = pt();
            let ch = ST.with(|s| {
                let mut st = s.borrow_mut();
                let hv = st.hits.iter().find(|(r, _)| x >= r.left && x < r.right && y >= r.top && y < r.bottom).map(|h| h.1);
                let c = hv != st.hover;
                st.hover = hv;
                c
            });
            if ch { repaint(); }
            LRESULT(0)
        }
        WM_LBUTTONUP | WM_LBUTTONDBLCLK => {
            let (x, y) = pt();
            let want = ST.with(|s| {
                let mut st = s.borrow_mut();
                let a = st.hits.iter().find(|(r, _)| x >= r.left && x < r.right && y >= r.top && y < r.bottom).map(|h| h.1);
                // double-click on a group opens it, like the chevron
                let a = match (a, msg) { (Some(Act::Row(n)), WM_LBUTTONDBLCLK) => Some(Act::Chevron(n)), (a, _) => a };
                a.is_some_and(|a| click(&mut st, a))
            });
            end(want);
            repaint();
            LRESULT(0)
        }
        WM_KEYDOWN => {
            let k = VIRTUAL_KEY(wp.0 as u16);
            if k == VK_DELETE {
                end(true);
            } else if k == VK_UP || k == VK_DOWN {
                ST.with(|s| {
                    let mut st = s.borrow_mut();
                    let rows: Vec<usize> = st.lines.iter().enumerate().filter(|l| !matches!(l.1, Line::Head(_))).map(|l| l.0).collect();
                    let cur = rows.iter().position(|&n| match &st.lines[n] {
                        Line::G(i) => st.sel == Some((st.groups[*i].key.clone(), None)),
                        Line::P(i, p) => st.sel == Some((st.groups[*i].key.clone(), Some(st.groups[*i].procs[*p].pid))),
                        _ => false,
                    });
                    let next = match (cur, k == VK_DOWN) { (None, _) => 0, (Some(c), true) => (c + 1).min(rows.len().saturating_sub(1)), (Some(c), false) => c.saturating_sub(1) };
                    if let Some(&n) = rows.get(next) {
                        click(&mut st, Act::Row(n));
                        let y = n as f32 * ROW;
                        if y < st.scroll { st.scroll = y; }
                        if y + ROW > st.scroll + (h - HEAD) { st.scroll = y + ROW - (h - HEAD); }
                    }
                });
            }
            repaint();
            LRESULT(0)
        }
        WM_CLOSE => { let _ = DestroyWindow(hwnd); LRESULT(0) }
        WM_DESTROY => {
            ST.with(|s| *s.borrow_mut() = State::default());
            WIN.store(0, Relaxed);
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wp, lp),
    }
}

pub unsafe fn show(inst: HINSTANCE) {
    let mut h = HWND(WIN.load(Relaxed) as *mut c_void);
    if h.is_invalid() {
        let wc = WNDCLASSW { style: CS_DBLCLKS, lpfnWndProc: Some(proc), hInstance: inst, lpszClassName: w!("shellbits_taskmgr"), hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(), ..Default::default() };
        RegisterClassW(&wc);
        let Ok(w_) = CreateWindowExW(WINDOW_EX_STYLE(0), w!("shellbits_taskmgr"), w!("Task Manager"), WS_OVERLAPPEDWINDOW, CW_USEDEFAULT, CW_USEDEFAULT, 1000, 720, None, None, Some(inst), None) else { return };
        h = w_;
        let dark = 1u32;
        let _ = DwmSetWindowAttribute(h, DWMWA_USE_IMMERSIVE_DARK_MODE, &dark as *const _ as *const c_void, 4);
        WIN.store(h.0 as isize, Relaxed);
        ST.with(|s| { let mut st = s.borrow_mut(); refresh(&mut st); });
        SetTimer(Some(h), 1, 1000, None); // Task Manager's normal update speed
    }
    let _ = ShowWindow(h, if IsIconic(h).as_bool() { SW_RESTORE } else { SW_SHOW });
    crate::flyout::force_foreground(h);
}

/// `--snapshot-taskmgr out.bmp [sort: name|cpu|mem]`: two samples a second apart, rendered off-screen.
pub unsafe fn snapshot(out: &str, sort: &str) -> windows::core::Result<()> {
    let (w, h) = (1000i32, 720i32);
    let bi = BITMAPINFO { bmiHeader: BITMAPINFOHEADER { biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32, biWidth: w, biHeight: -h, biPlanes: 1, biBitCount: 32, ..Default::default() }, ..Default::default() };
    let mut bits = std::ptr::null_mut();
    let dib = CreateDIBSection(None, &bi, DIB_RGB_COLORS, &mut bits, None, 0)?;
    let dc = CreateCompatibleDC(None);
    let old = SelectObject(dc, dib.into());
    ST.with(|s| -> windows::core::Result<()> {
        let mut st = s.borrow_mut();
        st.sort = match sort { "cpu" => Some(Sort::Cpu), "mem" => Some(Sort::Mem), _ => None };
        refresh(&mut st);
        std::thread::sleep(std::time::Duration::from_millis(1000));
        refresh(&mut st);
        if let Some(g) = st.groups.iter().find(|g| g.procs.len() > 1).map(|g| g.key.clone()) {
            st.open.insert(g.clone()); // one group open, to show the process rows
            st.sel = Some((g, None));
        }
        make_rt(&mut st)?;
        let rt = st.rt.clone().unwrap();
        rt.BindDC(dc, &RECT { left: 0, top: 0, right: w, bottom: h })?;
        rt.BeginDraw();
        draw(&mut st, w as f32, h as f32)?;
        rt.EndDraw(None, None)
    })?;
    let _ = GdiFlush();
    crate::photos::write_bmp(out, w, h, std::slice::from_raw_parts(bits as *const u8, (w * h * 4) as usize));
    SelectObject(dc, old);
    let _ = DeleteDC(dc);
    let _ = DeleteObject(dib.into());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    fn p(pid: u32, exe: &str, cpu: f32, mem: u64) -> Proc { Proc { pid, exe: exe.into(), path: String::new(), cpu, mem } }

    #[test]
    fn groups_by_program() {
        let procs = vec![p(1, "chrome.exe", 1.0, 100), p(2, "chrome.exe", 2.0, 300), p(3, "svchost.exe", 0.5, 50), p(4, "Code.exe", 0.0, 900)];
        let win: HashSet<u32> = [2].into_iter().collect();
        let names: HashMap<String, String> = [("chrome.exe".to_string(), "Google Chrome".to_string())].into_iter().collect();
        let g = group(&procs, &win, &names, Sort::Mem);
        assert_eq!(g[0].name, "Google Chrome"); // the only app comes first
        assert!(g[0].app && (g[0].cpu - 3.0).abs() < 1e-6 && g[0].mem == 400 && g[0].procs[0].pid == 2);
        assert_eq!(g[1].name, "Code"); // background, biggest memory first
        assert_eq!(g[2].name, "svchost");
        assert_eq!(cpu_pct(10_000_000, 10_000_000, 4), 25.0);
        assert_eq!(cpu_pct(5, 0, 4), 0.0);
        assert_eq!(mem_text(150 * 1024 * 1024), "150.0 MB");
        assert_eq!(heat(0.0), 0x2B2B2B);
    }
}
