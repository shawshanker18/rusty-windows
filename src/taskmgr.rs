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
use windows::Win32::UI::Controls::EM_SETCUEBANNER;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::flyout::{rect, rrect};
use crate::quick::rgb;

pub static WIN: AtomicIsize = AtomicIsize::new(0);
const HEAD: f32 = 103.0; // page title + toolbar + column headers (measured: rows start 103 below the title bar)
const ROW: f32 = 28.0; // measured: Windows 11's rows are 28 apart

// ======================= pure parts =======================

#[derive(Clone, Debug, PartialEq)]
pub struct Proc {
    pub pid: u32,
    pub exe: String,  // file name, e.g. chrome.exe
    pub path: String, // full path when readable
    pub cpu: f32,     // %
    pub mem: u64,     // private bytes
    pub disk: f32,    // MB/s read + written since the last sample
    pub threads: u32,
    pub cpu_time: u64, // CPU time used since it started (100 ns)
    pub io_total: u64, // bytes read + written since it started
    pub session: u32,  // the sign-in session it runs in (Users page)
    pub parent: u32,   // the process that started it
    pub started: u64,  // when it started (100 ns since 1601; 0 unknown)
}

/// Processes that start everything (the shell, the service host...): a program they start is its own
/// app, not part of theirs.
const LAUNCHERS: [&str; 16] = ["explorer.exe", "svchost.exe", "services.exe", "wininit.exe", "winlogon.exe", "smss.exe", "csrss.exe", "sihost.exe",
    "userinit.exe", "taskhostw.exe", "runtimebroker.exe", "dllhost.exe", "shellbits.exe", "system", "registry", "startmenuexperiencehost.exe"];

/// The program a process belongs to, as Windows' Task Manager counts it: the oldest ancestor that is not
/// a launcher (a game Lunar Client started belongs to Lunar Client; an app Explorer started to itself).
pub fn owner_key(pid: u32, by_pid: &HashMap<u32, &Proc>) -> String {
    let mut cur = by_pid[&pid];
    for _ in 0..12 {
        match by_pid.get(&cur.parent) {
            // (a parent that started after its child is a newer process that got a dead one's id)
            Some(up) if up.pid != cur.pid && (up.started == 0 || cur.started == 0 || up.started <= cur.started) && !LAUNCHERS.contains(&up.exe.to_lowercase().as_str()) => cur = up,
            _ => break,
        }
    }
    cur.exe.to_lowercase()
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
    pub disk: f32,
    pub procs: Vec<Proc>,
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Sort { Name, Cpu, Mem }

/// Group processes by program; `windowed` are pids that own a visible window (their program is an app).
pub fn group(procs: &[Proc], windowed: &HashSet<u32>, names: &HashMap<String, String>, sort: Sort) -> Vec<Group> {
    let mut map: HashMap<String, Group> = HashMap::new();
    let by_pid: HashMap<u32, &Proc> = procs.iter().map(|p| (p.pid, p)).collect();
    let exe_of: HashMap<String, String> = procs.iter().map(|p| (p.exe.to_lowercase(), p.exe.clone())).collect();
    for p in procs {
        let key = owner_key(p.pid, &by_pid);
        let shown = exe_of.get(&key).cloned().unwrap_or_else(|| p.exe.clone());
        let g = map.entry(key.clone()).or_insert_with(|| Group {
            name: names.get(&key).cloned().unwrap_or_else(|| shown.trim_end_matches(".exe").trim_end_matches(".EXE").to_string()),
            key,
            path: String::new(),
            app: false,
            cpu: 0.0,
            mem: 0,
            disk: 0.0,
            procs: Vec::new(),
        });
        if g.path.is_empty() || p.exe.to_lowercase() == g.key {
            if !p.path.is_empty() {
                g.path = p.path.clone();
            }
        }
        g.app |= windowed.contains(&p.pid);
        g.cpu += p.cpu;
        g.mem += p.mem;
        g.disk += p.disk;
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

/// The cell tint Windows 11's Task Manager uses: #11243E (measured) at nothing, a brighter blue as the
/// share rises (0..1). ponytail: the top colour is a guess until a busy native capture is measured.
pub fn heat(share: f32) -> u32 {
    let s = share.clamp(0.0, 1.0);
    let lerp = |a: u32, b: u32| (a as f32 + (b as f32 - a as f32) * s) as u32;
    lerp(0x11, 0x1F) << 16 | lerp(0x24, 0x4F) << 8 | lerp(0x3E, 0x8C)
}

// ======================= sampling =======================

fn ft(f: FILETIME) -> u64 {
    (f.dwHighDateTime as u64) << 32 | f.dwLowDateTime as u64
}

#[derive(Default)]
struct Sampler {
    prev: HashMap<u32, u64>, // pid -> CPU time
    prev_io: HashMap<u32, u64>, // pid -> bytes read + written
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
        let mut now_io = HashMap::new();
        if let Ok(snap) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) {
            let mut e = PROCESSENTRY32W { dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32, ..Default::default() };
            let mut ok = Process32FirstW(snap, &mut e).is_ok();
            while ok {
                let pid = e.th32ProcessID;
                let n = e.szExeFile.iter().position(|&c| c == 0).unwrap_or(260);
                let exe = String::from_utf16_lossy(&e.szExeFile[..n]);
                if pid != 0 {
                    let (mut cpu_t, mut mem, mut path, mut io, mut started) = (None, 0u64, String::new(), None, 0u64);
                    if let Ok(h) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) {
                        let (mut c, mut x, mut k, mut u) = Default::default();
                        if GetProcessTimes(h, &mut c, &mut x, &mut k, &mut u).is_ok() {
                            cpu_t = Some(ft(k) + ft(u));
                            started = ft(c);
                        }
                        let mut ioc = IO_COUNTERS::default();
                        if GetProcessIoCounters(h, &mut ioc).is_ok() {
                            io = Some(ioc.ReadTransferCount + ioc.WriteTransferCount);
                        }
                        // Windows' Memory column is the private working set (what is in RAM and only this
                        // process's), not the larger commit charge
                        let mut pmc = PROCESS_MEMORY_COUNTERS_EX2 { cb: std::mem::size_of::<PROCESS_MEMORY_COUNTERS_EX2>() as u32, ..Default::default() };
                        if GetProcessMemoryInfo(h, &mut pmc as *mut _ as *mut PROCESS_MEMORY_COUNTERS, pmc.cb).is_ok() {
                            mem = if pmc.PrivateWorkingSetSize > 0 { pmc.PrivateWorkingSetSize } else { pmc.PrivateUsage } as u64;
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
                    let disk = match (io, self.prev_io.get(&pid)) {
                        (Some(b), Some(&a)) if dwall > 0 => (b.saturating_sub(a) as f64 / (dwall as f64 / 1e7) / 1048576.0) as f32,
                        _ => 0.0,
                    };
                    if let Some(b) = io {
                        now_io.insert(pid, b);
                    }
                    let key = exe.to_lowercase();
                    if !self.names.contains_key(&key) && !path.is_empty() {
                        self.names.insert(key, description(&path).unwrap_or_else(|| exe.trim_end_matches(".exe").to_string()));
                    }
                    let mut session = 0;
                    let _ = windows::Win32::System::RemoteDesktop::ProcessIdToSessionId(pid, &mut session);
                    out.push(Proc { pid, exe, path, cpu, mem, disk, threads: e.cntThreads, cpu_time: cpu_t.unwrap_or(0), io_total: io.unwrap_or(0), session, parent: e.th32ParentProcessID, started });
                }
                ok = Process32NextW(snap, &mut e).is_ok();
            }
            let _ = CloseHandle(snap);
        }
        self.prev = now;
        self.prev_io = now_io;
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
    version_string(path, "FileDescription")
}

/// One string of a program's version resource: "FileDescription", "CompanyName" (the publisher), ...
unsafe fn version_string(path: &str, name: &str) -> Option<String> {
    use windows::Win32::Storage::FileSystem::*;
    let p = HSTRING::from(path);
    let size = GetFileVersionInfoSizeW(&p, None);
    if size == 0 { return None; }
    let mut data = vec![0u8; size as usize];
    GetFileVersionInfoW(&p, None, size, data.as_mut_ptr() as *mut c_void).ok()?;
    let (mut ptr, mut len) = (std::ptr::null_mut(), 0u32);
    if !VerQueryValueW(data.as_ptr() as *const c_void, w!("\\VarFileInfo\\Translation"), &mut ptr, &mut len).as_bool() || len < 4 { return None; }
    let tr = std::slice::from_raw_parts(ptr as *const u16, 2);
    let key = format!("\\StringFileInfo\\{:04x}{:04x}\\{name}", tr[0], tr[1]);
    if !VerQueryValueW(data.as_ptr() as *const c_void, &HSTRING::from(key), &mut ptr, &mut len).as_bool() || len == 0 { return None; }
    let raw = std::slice::from_raw_parts(ptr as *const u16, len as usize);
    let s = String::from_utf16_lossy(&raw[..raw.iter().position(|&c| c == 0).unwrap_or(raw.len())]).trim().to_string();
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

const NAV: f32 = 240.0; // the left menu, open with names (Windows' default); NAV_THIN when folded
const NAV_THIN: f32 = 48.0;
const PAGES: [(&str, &str); 8] = [("\u{E71D}", "Processes"), ("\u{E9D2}", "Performance"), ("\u{E7E8}", "Startup apps"), ("\u{E8FD}", "Details"), ("\u{E912}", "Services"), ("\u{E81C}", "App history"), ("\u{E716}", "Users"), ("\u{E713}", "Settings")];
/// The left menu's order (Windows 11's); Settings sits apart at the bottom.
const ORDER: [u8; 7] = [0, 1, 5, 2, 6, 3, 4];
/// Update speeds (Settings page): name, timer interval in ms (0 = paused).
const SPEEDS: [(&str, u32); 4] = [("Normal", 1000), ("High", 500), ("Low", 4000), ("Paused", 0)]; // Normal first: the default

/// Who is signed in: user name, session id, active (on screen) or disconnected.
unsafe fn users() -> Vec<(String, u32, bool)> {
    use windows::Win32::System::RemoteDesktop::*;
    let mut out = Vec::new();
    let (mut list, mut n) = (std::ptr::null_mut(), 0u32);
    if WTSEnumerateSessionsW(None, 0, 1, &mut list, &mut n).is_ok() {
        for si in std::slice::from_raw_parts(list, n as usize) {
            let (mut buf, mut len) = (windows::core::PWSTR::null(), 0u32);
            if WTSQuerySessionInformationW(None, si.SessionId, WTSUserName, &mut buf, &mut len).is_ok() {
                let name = buf.to_string().unwrap_or_default();
                WTSFreeMemory(buf.0 as *mut c_void);
                if !name.is_empty() {
                    out.push((name, si.SessionId, si.State == WTSActive));
                }
            }
        }
        WTSFreeMemory(list as *mut c_void);
    }
    out
}

/// "75.3 GB" / "766.7 MB": GB from 1 GB up.
pub fn size_text(b: u64) -> String {
    let mb = b as f64 / 1048576.0;
    if mb >= 1024.0 { format!("{:.1} GB", mb / 1024.0) } else { format!("{mb:.1} MB") }
}

/// "1:02:03" from 100 ns units.
pub fn cpu_time_text(t: u64) -> String {
    let s = t / 10_000_000;
    format!("{}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60)
}

/// The machine's figures under the Performance graphs that Windows shows: processor name, base speed,
/// cores, logical processors, handles, threads, committed / cached memory, paged / non-paged pools.
#[derive(Default, Clone)]
struct Machine { cpu_name: String, base_mhz: u32, cores: u32, logical: u32, handles: u32, threads: u32, commit: (u64, u64), cached: u64, paged: u64, nonpaged: u64 }

unsafe fn machine() -> Machine {
    use windows::Win32::System::Registry::*;
    let mut m = Machine::default();
    let key = w!("HARDWARE\\DESCRIPTION\\System\\CentralProcessor\\0");
    let mut buf = [0u16; 128];
    let mut n = (buf.len() * 2) as u32;
    if RegGetValueW(HKEY_LOCAL_MACHINE, key, w!("ProcessorNameString"), RRF_RT_REG_SZ, None, Some(buf.as_mut_ptr() as *mut c_void), Some(&mut n)).is_ok() {
        m.cpu_name = String::from_utf16_lossy(&buf[..(n as usize / 2).saturating_sub(1)]).trim().to_string();
    }
    let (mut mhz, mut n4) = (0u32, 4u32);
    if RegGetValueW(HKEY_LOCAL_MACHINE, key, w!("~MHz"), RRF_RT_REG_DWORD, None, Some(&mut mhz as *mut _ as *mut c_void), Some(&mut n4)).is_ok() {
        m.base_mhz = mhz;
    }
    // cores: one RelationProcessorCore entry each
    let mut len = 0u32;
    let _ = GetLogicalProcessorInformation(None, &mut len);
    let mut v = vec![SYSTEM_LOGICAL_PROCESSOR_INFORMATION::default(); len as usize / std::mem::size_of::<SYSTEM_LOGICAL_PROCESSOR_INFORMATION>() + 1];
    if GetLogicalProcessorInformation(Some(v.as_mut_ptr()), &mut len).is_ok() {
        let used = len as usize / std::mem::size_of::<SYSTEM_LOGICAL_PROCESSOR_INFORMATION>();
        for e in &v[..used] {
            if e.Relationship == RelationProcessorCore {
                m.cores += 1;
                m.logical += e.ProcessorMask.count_ones();
            }
        }
    }
    let mut pi = PERFORMANCE_INFORMATION { cb: std::mem::size_of::<PERFORMANCE_INFORMATION>() as u32, ..Default::default() };
    if GetPerformanceInfo(&mut pi, pi.cb).is_ok() {
        let pg = pi.PageSize as u64;
        m.handles = pi.HandleCount;
        m.threads = pi.ThreadCount;
        m.commit = (pi.CommitTotal as u64 * pg, pi.CommitLimit as u64 * pg);
        m.cached = pi.SystemCache as u64 * pg;
        m.paged = pi.KernelPaged as u64 * pg;
        m.nonpaged = pi.KernelNonpaged as u64 * pg;
    }
    m
}

/// The busiest connected network adapter: its name, bytes in and out so far, and link speed (bits/s).
unsafe fn net_counters() -> Option<(String, u64, u64, u64)> {
    use windows::Win32::NetworkManagement::IpHelper::*;
    let mut t: *mut MIB_IF_TABLE2 = std::ptr::null_mut();
    if GetIfTable2(&mut t).is_err() || t.is_null() {
        return None;
    }
    let rows = std::slice::from_raw_parts((*t).Table.as_ptr(), (*t).NumEntries as usize);
    let best = rows.iter()
        .filter(|r| r.InterfaceAndOperStatusFlags._bitfield & 1 != 0 && r.OperStatus.0 == 1 && r.Type != 24)
        .max_by_key(|r| r.InOctets + r.OutOctets)
        .map(|r| {
            let n = r.Alias.iter().position(|&c| c == 0).unwrap_or(r.Alias.len());
            (String::from_utf16_lossy(&r.Alias[..n]), r.InOctets, r.OutOctets, r.ReceiveLinkSpeed.max(r.TransmitLinkSpeed))
        });
    FreeMibTable(t as *const c_void);
    best
}

/// "8.0 Kbps" / "1.2 Mbps" as Task Manager writes network speeds.
pub fn bits_text(bps: f64) -> String {
    if bps >= 1e6 { format!("{:.1} Mbps", bps / 1e6) } else { format!("{:.1} Kbps", bps / 1e3) }
}

/// One Windows service: name, the name shown, running?, its process id.
#[derive(Clone, Debug)]
pub struct Svc { pub name: String, pub display: String, pub running: bool, pub pid: u32 }

/// Every Win32 service and its state (reading needs no administrator; starting / stopping does).
unsafe fn services() -> Vec<Svc> {
    use windows::Win32::System::Services::*;
    let mut out = Vec::new();
    let Ok(scm) = OpenSCManagerW(PCWSTR::null(), PCWSTR::null(), SC_MANAGER_ENUMERATE_SERVICE) else { return out };
    let (mut need, mut count, mut resume) = (0u32, 0u32, 0u32);
    let _ = EnumServicesStatusExW(scm, SC_ENUM_PROCESS_INFO, SERVICE_WIN32, SERVICE_STATE_ALL, None, &mut need, &mut count, Some(&mut resume), PCWSTR::null());
    let mut buf = vec![0u8; need as usize + 4096];
    resume = 0;
    if EnumServicesStatusExW(scm, SC_ENUM_PROCESS_INFO, SERVICE_WIN32, SERVICE_STATE_ALL, Some(&mut buf), &mut need, &mut count, Some(&mut resume), PCWSTR::null()).is_ok() {
        let list = std::slice::from_raw_parts(buf.as_ptr() as *const ENUM_SERVICE_STATUS_PROCESSW, count as usize);
        for e in list {
            out.push(Svc {
                name: e.lpServiceName.to_string().unwrap_or_default(),
                display: e.lpDisplayName.to_string().unwrap_or_default(),
                running: e.ServiceStatusProcess.dwCurrentState == SERVICE_RUNNING,
                pid: e.ServiceStatusProcess.dwProcessId,
            });
        }
    }
    let _ = CloseServiceHandle(scm);
    out.sort_by_key(|s| s.display.to_lowercase());
    out
}
const HIST: usize = 60;
const WM_TM_PERF: u32 = WM_APP + 1;

#[derive(Clone, Copy, PartialEq, Debug)]
enum Act { Row(usize), Chevron(usize), Sort(Sort), End, Page(u8), Metric(u8), RunTask, Toggle, Fold, Opt(u8) }

/// A visible line: a group, one process of an open group, or (Details) one process.
#[derive(Clone)]
enum Line { Head(String), G(usize), P(usize, usize), D(usize), S(usize), V(usize), A(usize), U(usize), O(u8) }

#[derive(Default)]
struct State {
    sampler: Sampler,
    groups: Vec<Group>,
    procs: Vec<Proc>,
    startup: Vec<crate::qsx::Item>,
    services: Vec<Svc>,
    total_cpu: f32,
    mem_load: u32,
    sort: Option<Sort>,
    page: u8,
    metric: u8,
    filter: String,
    hist: [Vec<f32>; 5], // CPU, memory, disk, GPU, network - newest last
    users: Vec<(String, u32, bool)>,
    publishers: HashMap<String, String>, // startup app exe -> its publisher
    machine: Machine,
    net: (String, f64, f64, u64), // adapter, send / receive bits per second, link speed
    net_prev: Option<(u64, u64, u64)>, // bytes in, out, at (ms)
    speed: u8,   // index into SPEEDS
    on_top: bool,
    open: HashSet<String>,
    sel: Option<(String, Option<u32>)>, // group key (or startup key), or one pid
    scroll: f32,
    hover: Option<Act>,
    hits: Vec<(D2D_RECT_F, Act)>,
    lines: Vec<Line>,
    icons: HashMap<String, Option<ID2D1Bitmap>>,
    search: HWND,
    thin: bool, // left menu folded to icons (the button at its top)
    rt: Option<ID2D1DCRenderTarget>,
    dw: Option<IDWriteFactory>,
    wic: Option<IWICImagingFactory>,
}

thread_local! {
    static ST: RefCell<State> = RefCell::new(State::default());
}

/// Does a program or process match the search text (name, file name or PID)?
pub fn matches(filter: &str, name: &str, exe: &str, pid: u32) -> bool {
    let f = filter.trim().to_lowercase();
    f.is_empty() || name.to_lowercase().contains(&f) || exe.to_lowercase().contains(&f) || pid.to_string() == f
}

/// Saved choices: "page=N" and "sort=name|cpu|mem" lines.
pub fn parse_prefs(t: &str) -> (u8, Option<Sort>) {
    let mut out = (0, None);
    for l in t.lines() {
        match l.split_once('=') {
            Some(("page", v)) => out.0 = v.trim().parse::<u8>().unwrap_or(0).min(7),
            Some(("sort", v)) => out.1 = match v.trim() { "cpu" => Some(Sort::Cpu), "mem" => Some(Sort::Mem), "name" => Some(Sort::Name), _ => None },
            _ => {}
        }
    }
    out
}

fn prefs_file() -> std::path::PathBuf {
    std::path::PathBuf::from(std::env::var("LOCALAPPDATA").unwrap_or_default()).join("shellbits").join("taskmgr.txt")
}

fn save_prefs(st: &State) {
    let sort = match st.sort { Some(Sort::Cpu) => "cpu", Some(Sort::Mem) => "mem", Some(Sort::Name) => "name", None => "" };
    let _ = std::fs::create_dir_all(prefs_file().parent().unwrap());
    let _ = std::fs::write(prefs_file(), format!("page={}\nsort={sort}\nspeed={}\ntop={}\n", st.page, st.speed, st.on_top as u8));
}

unsafe fn refresh(st: &mut State) {
    let (procs, total, load) = st.sampler.sample();
    st.groups = group(&procs, &windowed(), &st.sampler.names, st.sort.unwrap_or(Sort::Name));
    st.procs = procs;
    match st.sort.unwrap_or(Sort::Name) {
        Sort::Name => st.procs.sort_by_key(|p| p.exe.to_lowercase()),
        Sort::Cpu => st.procs.sort_by(|a, b| b.cpu.total_cmp(&a.cpu)),
        Sort::Mem => st.procs.sort_by(|a, b| b.mem.cmp(&a.mem)),
    }
    st.total_cpu = total;
    st.mem_load = load;
    let p = crate::perf::latest();
    if let Some((name, rx, tx, link)) = net_counters() {
        let now = GetTickCount64();
        if let Some((prx, ptx, pt)) = st.net_prev.filter(|(_, _, pt)| now > *pt) {
            let secs = (now - pt) as f64 / 1000.0;
            st.net = (name, tx.saturating_sub(ptx) as f64 * 8.0 / secs, rx.saturating_sub(prx) as f64 * 8.0 / secs, link);
        }
        st.net_prev = Some((rx, tx, now));
    }
    let net_pct = if st.net.3 > 0 { ((st.net.1 + st.net.2) / st.net.3 as f64 * 100.0) as f32 } else { 0.0 };
    for (k, v) in [Some(total), Some(load as f32), p.disk_active, p.gpu, Some(net_pct)].into_iter().enumerate() {
        let h = &mut st.hist[k];
        h.push(v.unwrap_or(0.0));
        if h.len() > HIST { h.remove(0); }
    }
}

fn lines(st: &State) -> Vec<Line> {
    let mut v = Vec::new();
    match st.page {
        3 => v.extend((0..st.procs.len()).filter(|&i| { let p = &st.procs[i]; matches(&st.filter, &p.exe, &p.exe, p.pid) }).map(Line::D)),
        2 => v.extend((0..st.startup.len()).map(Line::S)),
        4 => v.extend((0..st.services.len()).filter(|&i| { let x = &st.services[i]; matches(&st.filter, &x.display, &x.name, x.pid) }).map(Line::V)),
        5 => {
            let mut ids: Vec<usize> = (0..st.groups.len()).collect();
            ids.sort_by_key(|&i| std::cmp::Reverse(st.groups[i].procs.iter().map(|p| p.cpu_time).sum::<u64>()));
            v.extend(ids.into_iter().map(Line::A));
        }
        6 => v.extend((0..st.users.len()).map(Line::U)),
        7 => v.extend((0..2u8).map(Line::O)),
        _ => {
            for (app, head) in [(true, "Apps"), (false, "Background processes")] {
                let ids: Vec<usize> = st.groups.iter().enumerate()
                    .filter(|g| g.1.app == app && g.1.procs.iter().any(|p| matches(&st.filter, &g.1.name, &p.exe, p.pid)))
                    .map(|g| g.0).collect();
                if ids.is_empty() { continue; }
                v.push(Line::Head(format!("{head} ({})", ids.len())));
                for i in ids {
                    v.push(Line::G(i));
                    if (st.open.contains(&st.groups[i].key) || !st.filter.is_empty()) && st.groups[i].procs.len() > 1 {
                        v.extend((0..st.groups[i].procs.len()).map(|k| Line::P(i, k)));
                    }
                }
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
        let props = D2D1_RENDER_TARGET_PROPERTIES { pixelFormat: D2D1_PIXEL_FORMAT { format: DXGI_FORMAT_B8G8R8A8_UNORM, alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED }, r#type: crate::flyout::rt_type(), ..Default::default() };
        st.rt = Some(f.CreateDCRenderTarget(&props)?);
        if let Some(rt) = &st.rt { crate::flyout::crisp_text(rt); }
        st.dw = Some(DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED)?);
        st.icons.clear();
    }
    Ok(())
}

/// Each graph's colour, after Windows' Performance page: CPU blue, memory purple, disk green, GPU blue.
const METRIC: [(&str, u32); 5] = [("CPU", 0x1E90D6), ("Memory", 0xA349C9), ("Disk 0 (C:)", 0x4DA60C), ("GPU 0", 0x2F7DD9), ("Ethernet", 0xA7643B)];

// ======================= drawing =======================

/// Wheel scrolling glides to this offset (files::glide, 8 ms steps).
const T_GLIDE: usize = 7;
thread_local!(static GOAL: std::cell::Cell<Option<f32>> = const { std::cell::Cell::new(None) });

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
    let small_l = font(12.0, DWRITE_FONT_WEIGHT_NORMAL, DWRITE_TEXT_ALIGNMENT_LEADING)?;
    let big_r = font(18.0, DWRITE_FONT_WEIGHT_SEMI_BOLD, DWRITE_TEXT_ALIGNMENT_TRAILING)?;
    let bold = font(14.0, DWRITE_FONT_WEIGHT_SEMI_BOLD, DWRITE_TEXT_ALIGNMENT_LEADING)?;
    let gl = |size: f32| -> windows::core::Result<IDWriteTextFormat> {
        let t = dw.CreateTextFormat(w!("Segoe Fluent Icons"), None, DWRITE_FONT_WEIGHT_NORMAL, DWRITE_FONT_STYLE_NORMAL, DWRITE_FONT_STRETCH_NORMAL, size, w!("en-us"))?;
        t.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_CENTER)?;
        t.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER)?;
        Ok(t)
    };
    let glyphs = gl(12.0)?;
    let mut hits = Vec::new();

    // the left menu (measured from Windows 11's): a fold button, then one 36px item per page, 40 apart,
    // icon at 24, name at 49; open (240 wide, with names) or folded to icons
    let navw = if st.thin { NAV_THIN } else { NAV };
    let hb = rect(6.0, 6.0, 42.0, 42.0);
    if st.hover == Some(Act::Fold) {
        rt.FillRoundedRectangle(&rrect(hb, 4.0), &b(0x2D2D2D)?);
    }
    txt("\u{E700}", &gl(16.0)?, hb, &white);
    hits.push((hb, Act::Fold));
    for (slot, k) in ORDER.iter().map(|&k| k as usize).chain([7]).enumerate() {
        let (g, name) = PAGES[k];
        let top = if k == 7 { h - 46.0 } else { 47.0 + slot as f32 * 40.0 };
        let r = rect(6.0, top, navw - 5.0, top + 36.0);
        let on = st.page as usize == k;
        if on || st.hover == Some(Act::Page(k as u8)) {
            rt.FillRoundedRectangle(&rrect(r, 4.0), &b(if on { 0x2D2D2D } else { 0x292929 })?);
        }
        if on {
            rt.FillRoundedRectangle(&rrect(rect(r.left, r.top + 10.0, r.left + 3.0, r.bottom - 10.0), 1.5), &b(0x4CC2FF)?);
        }
        txt(g, &gl(16.0)?, rect(12.0, top, 36.0, top + 36.0), &white);
        if !st.thin {
            txt(name, &left, rect(49.0, top, navw - 8.0, top + 36.0), &white);
        }
        hits.push((r, Act::Page(k as u8)));
    }
    let x0 = navw + 1.0;
    rt.FillRectangle(&rect(x0, 0.0, w, h), &b(0x191919)?);

    // title row: the page name, then its buttons at the right
    txt(PAGES[st.page as usize].1, &font(14.0, DWRITE_FONT_WEIGHT_SEMI_BOLD, DWRITE_TEXT_ALIGNMENT_LEADING)?, rect(x0 + 16.0, 8.0, x0 + 240.0, 44.0), &white);
    let mut bx = w - 24.0;
    let mut button = |act: Act, g: &str, label: &str, enabled: bool| -> windows::core::Result<()> {
        let bw = 34.0 + label.len() as f32 * 7.2;
        let r = rect(bx - bw, 10.0, bx, 42.0);
        // flat, like Windows 11's command bar: a fill only under the mouse
        if enabled && st.hover == Some(act) {
            rt.FillRoundedRectangle(&rrect(r, 4.0), &b(0x2D2D2D)?);
        }
        let c = b(if enabled { 0xFFFFFF } else { 0x6A6A6A })?;
        txt(g, &glyphs, rect(r.left + 8.0, r.top, r.left + 26.0, r.bottom), &c);
        txt(label, &left, rect(r.left + 30.0, r.top, r.right, r.bottom), &c);
        if enabled { hits.push((r, act)); }
        bx -= bw + 8.0;
        Ok(())
    };
    match st.page {
        0 | 3 => {
            button(Act::End, "\u{E711}", "End task", st.sel.is_some())?;
            button(Act::RunTask, "\u{E7AC}", "Run new task", true)?;
        }
        2 => {
            let on = st.sel.as_ref().and_then(|s| st.startup.iter().find(|i| i.key == s.0)).map(|i| i.on);
            button(Act::Toggle, if on == Some(true) { "\u{E71A}" } else { "\u{E768}" }, if on == Some(true) { "Disable" } else { "Enable" }, on.is_some())?;
        }
        _ => {}
    }

    match st.page {
        1 => draw_perf(st, &rt, &dw, x0, w, h, &mut hits)?,
        _ => {
            // column headers (Processes: with the machine's totals)
            let (cx, mx) = (w - 230.0, w - 24.0);
            let hy = 52.0;
            // Processes: columns packed from the left like Windows 11's (Name 235, Status 120, CPU 72,
            // Memory 74, Disk 73); the other pages keep theirs at the right
            let (c0, c1, m0, m1, d0, d1) = if st.page == 0 { (x0 + 355.0, x0 + 427.0, x0 + 427.0, x0 + 517.0, x0 + 517.0, x0 + 590.0) } else { (cx - 110.0, cx, mx - 180.0, mx, 0.0, 0.0) };
            let name_end = if st.page == 0 { x0 + 227.0 } else if st.page == 2 { cx - 290.0 } else { cx - 270.0 };
            rt.FillRectangle(&rect(x0, HEAD - 1.0, w, HEAD), &b(0x333333)?);
            let nr = rect(x0, hy, if st.page == 0 { x0 + 235.0 } else { cx - 140.0 }, HEAD - 1.0);
            if st.page != 2 {
                if st.hover == Some(Act::Sort(Sort::Name)) { rt.FillRectangle(&nr, &b(0x2A2A2A)?); }
                hits.push((nr, Act::Sort(Sort::Name)));
            }
            if st.page != 7 {
                txt(&format!("Name{}", if st.sort == Some(Sort::Name) { " \u{2191}" } else { "" }), &small_l, rect(x0 + 16.0, hy + 26.0, nr.right, HEAD - 1.0), &soft);
            }
            let mut col = |s: Sort, label: &str, top: String, r: D2D_RECT_F| -> windows::core::Result<()> {
                if st.hover == Some(Act::Sort(s)) { rt.FillRectangle(&r, &b(0x2A2A2A)?); }
                txt(&top, &big_r, rect(r.left, r.top, r.right - 8.0, r.top + 28.0), &white);
                let arrow = if st.sort == Some(s) { " \u{2193}" } else { "" };
                txt(&format!("{label}{arrow}"), &small_r, rect(r.left, r.top + 26.0, r.right - 8.0, r.bottom), &soft);
                hits.push((r, Act::Sort(s)));
                Ok(())
            };
            match st.page {
                4 => {
                    txt("Status", &small_r, rect(mx - 180.0, hy + 26.0, mx - 8.0, HEAD - 1.0), &soft);
                    txt("PID", &small_r, rect(cx - 260.0, hy + 26.0, cx - 160.0, HEAD - 1.0), &soft);
                    txt("Service name", &small_l, rect(cx - 150.0, hy + 26.0, mx - 200.0, HEAD - 1.0), &soft);
                }
                2 => {
                    txt("Publisher", &small_l, rect(cx - 280.0, hy + 26.0, mx - 320.0, HEAD - 1.0), &soft);
                    txt("Status", &small_r, rect(mx - 310.0, hy + 26.0, mx - 200.0, HEAD - 1.0), &soft);
                    txt("Startup impact", &small_r, rect(mx - 180.0, hy + 26.0, mx - 8.0, HEAD - 1.0), &soft);
                }
                5 => {
                    txt("Resource usage of the programs running now, since each one started", &small_l, rect(x0 + 16.0, hy, w - 24.0, hy + 24.0), &soft);
                    txt("CPU time", &small_r, rect(cx - 110.0, hy + 26.0, cx - 8.0, HEAD - 1.0), &soft);
                    txt("Disk (read + written)", &small_r, rect(mx - 180.0, hy + 26.0, mx - 8.0, HEAD - 1.0), &soft);
                }
                6 => {
                    txt("Status", &small_l, rect(cx - 280.0, hy + 26.0, cx - 120.0, HEAD - 1.0), &soft);
                    col(Sort::Cpu, "CPU", format!("{:.0}%", st.total_cpu), rect(cx - 110.0, hy, cx, HEAD - 1.0))?;
                    col(Sort::Mem, "Memory", format!("{}%", st.mem_load), rect(mx - 180.0, hy, mx, HEAD - 1.0))?;
                }
                7 => {
                    txt("Window and update choices", &small_l, rect(x0 + 16.0, hy + 26.0, w - 24.0, HEAD - 1.0), &soft);
                }
                3 => {
                    txt("PID", &small_r, rect(cx - 260.0, hy + 26.0, cx - 160.0, HEAD - 1.0), &soft);
                    col(Sort::Cpu, "CPU", String::new(), rect(c0, hy, c1, HEAD - 1.0))?;
                    col(Sort::Mem, "Memory (private)", String::new(), rect(m0, hy, m1, HEAD - 1.0))?;
                }
                _ => {
                    txt("Status", &small_l, rect(x0 + 241.0, hy + 26.0, c0, HEAD - 1.0), &soft);
                    col(Sort::Cpu, "CPU", format!("{:.0}%", st.total_cpu), rect(c0, hy, c1, HEAD - 1.0))?;
                    col(Sort::Mem, "Memory", format!("{}%", st.mem_load), rect(m0, hy, m1, HEAD - 1.0))?;
                    let disk = crate::perf::latest().disk_active.map_or(String::new(), |v| format!("{v:.0}%"));
                    txt(&disk, &big_r, rect(d0, hy, d1 - 8.0, hy + 28.0), &white);
                    txt("Disk", &small_r, rect(d0, hy + 26.0, d1 - 8.0, HEAD - 1.0), &soft);
                    for x in [c0, m0, d0, d1] {
                        rt.FillRectangle(&rect(x, hy, x + 1.0, HEAD - 1.0), &b(0x2D2D2D)?);
                    }
                }
            }

            // the list
            let all = lines(st);
            let content = all.len() as f32 * ROW;
            st.scroll = st.scroll.clamp(0.0, (content - (h - HEAD)).max(0.0));
            rt.PushAxisAlignedClip(&rect(x0, HEAD, w, h), D2D1_ANTIALIAS_MODE_ALIASED);
            let total_mem: u64 = st.groups.iter().map(|g| g.mem).sum::<u64>().max(1);
            let first = (st.scroll / ROW) as usize;
            for (n, line) in all.iter().enumerate().skip(first) {
                let y = HEAD + n as f32 * ROW - st.scroll;
                if y > h { break; }
                let r = rect(x0, y, w, y + ROW);
                // (key, pid, label, cpu, mem, path, indent, chevron) for a list row
                let row: Option<(String, Option<u32>, String, Option<f32>, Option<u64>, String, f32, bool)> = match line {
                    Line::Head(t) => { txt(t, &bold, rect(x0 + 16.0, y, w, y + ROW), &white); None }
                    Line::G(i) => { let g = &st.groups[*i]; Some((g.key.clone(), None, if g.procs.len() > 1 { format!("{} ({})", g.name, g.procs.len()) } else { g.name.clone() }, Some(g.cpu), Some(g.mem), g.path.clone(), 38.0, g.procs.len() > 1)) }
                    Line::P(i, k) => { let g = &st.groups[*i]; let p = &g.procs[*k]; Some((g.key.clone(), Some(p.pid), format!("{}  ({})", p.exe, p.pid), Some(p.cpu), Some(p.mem), g.path.clone(), 62.0, false)) }
                    Line::D(i) => { let p = &st.procs[*i]; Some((p.exe.to_lowercase(), Some(p.pid), p.exe.clone(), Some(p.cpu), Some(p.mem), p.path.clone(), 28.0, false)) }
                    Line::S(i) => { let it = &st.startup[*i]; let exe = it.key.split('\t').nth(1).unwrap_or("").to_string(); Some((it.key.clone(), None, it.name.clone(), None, None, exe, 28.0, false)) }
                    Line::V(i) => { let x = &st.services[*i]; Some((x.name.clone(), None, x.display.clone(), None, None, String::new(), 28.0, false)) }
                    Line::A(i) => { let g = &st.groups[*i]; Some((g.key.clone(), None, g.name.clone(), None, None, g.path.clone(), 28.0, false)) }
                    Line::U(i) => {
                        let (name, sid, _) = &st.users[*i];
                        let mine: Vec<&Proc> = st.procs.iter().filter(|p| p.session == *sid).collect();
                        Some((format!("user:{sid}"), None, format!("{name} ({})", mine.len()), Some(mine.iter().map(|p| p.cpu).sum()), Some(mine.iter().map(|p| p.mem).sum()), String::new(), 28.0, false))
                    }
                    Line::O(k) => {
                        let (label, value) = match k {
                            0 => ("Real-time update speed", SPEEDS[st.speed as usize].0.to_string()),
                            _ => ("Always on top", if st.on_top { "On".to_string() } else { "Off".to_string() }),
                        };
                        let r2 = rect(x0 + 12.0, y + 2.0, w - 24.0, y + ROW - 2.0);
                        if st.hover == Some(Act::Opt(*k)) { rt.FillRoundedRectangle(&rrect(r2, 4.0), &b(0x2A2A2A)?); }
                        txt(label, &left, rect(x0 + 28.0, y, w - 200.0, y + ROW), &white);
                        txt(&format!("{value}  \u{203A}"), &right, rect(w - 220.0, y, w - 36.0, y + ROW), &soft);
                        hits.push((r2, Act::Opt(*k)));
                        continue;
                    }
                };
                let Some((key, pid, label, cpu, mem, path, indent, chev)) = row else { continue };
                let selected = st.sel.as_ref() == Some(&(key.clone(), pid));
                if selected {
                    rt.FillRectangle(&r, &b(0x2F3B48)?);
                } else if st.hover == Some(Act::Row(n)) {
                    rt.FillRectangle(&r, &b(0x2A2A2A)?);
                }
                if let (Some(cpu), Some(mem)) = (cpu, mem) {
                    let disk = match line { Line::G(i) => st.groups[*i].disk, Line::P(i, k) => st.groups[*i].procs[*k].disk, _ => 0.0 };
                    if st.page == 0 {
                        rt.FillRectangle(&rect(c0, y, c1, y + ROW), &b(heat(cpu / 25.0))?);
                        rt.FillRectangle(&rect(m0, y, m1, y + ROW), &b(heat(mem as f32 / total_mem as f32 * 4.0))?);
                        rt.FillRectangle(&rect(d0, y, d1, y + ROW), &b(heat(disk / 20.0))?);
                        txt(&format!("{disk:.1} MB/s"), &right, rect(d0, y, d1 - 8.0, y + ROW), &white);
                    }
                    txt(&format!("{cpu:.1}%"), &right, rect(c0, y, c1 - 8.0, y + ROW), &white);
                    txt(&mem_text(mem), &right, rect(m0, y, m1 - 8.0, y + ROW), &white);
                }
                if let (3, Some(p)) = (st.page, pid) {
                    txt(&p.to_string(), &right, rect(cx - 260.0, y, cx - 160.0, y + ROW), &soft);
                }
                if let Line::V(i) = line {
                    let x = &st.services[*i];
                    txt(if x.running { "Running" } else { "Stopped" }, &right, rect(mx - 180.0, y, mx - 8.0, y + ROW), &b(if x.running { 0xFFFFFF } else { 0x9A9A9A })?);
                    if x.pid != 0 { txt(&x.pid.to_string(), &right, rect(cx - 260.0, y, cx - 160.0, y + ROW), &soft); }
                    txt(&x.name, &small_l, rect(cx - 150.0, y, mx - 200.0, y + ROW), &soft);
                }
                if let Line::S(i) = line {
                    let it = &st.startup[*i];
                    txt(if it.on { "Enabled" } else { "Disabled" }, &right, rect(mx - 310.0, y, mx - 200.0, y + ROW), &white);
                    txt("Not measured", &right, rect(mx - 180.0, y, mx - 8.0, y + ROW), &soft);
                    let pubr = st.publishers.entry(path.to_lowercase()).or_insert_with(|| version_string(&path, "CompanyName").unwrap_or_default()).clone();
                    txt(&pubr, &small_l, rect(cx - 280.0, y, mx - 320.0, y + ROW), &soft);
                }
                if let Line::A(i) = line {
                    let g = &st.groups[*i];
                    txt(&cpu_time_text(g.procs.iter().map(|p| p.cpu_time).sum()), &right, rect(cx - 110.0, y, cx - 8.0, y + ROW), &white);
                    txt(&size_text(g.procs.iter().map(|p| p.io_total).sum()), &right, rect(mx - 180.0, y, mx - 8.0, y + ROW), &white);
                }
                if let Line::U(i) = line {
                    txt(if st.users[*i].2 { "Active" } else { "Disconnected" }, &small_l, rect(cx - 280.0, y, cx - 120.0, y + ROW), &soft);
                }
                if chev {
                    let cr = rect(x0 + 13.0, y, x0 + 31.0, y + ROW);
                    txt(if st.open.contains(&key) || !st.filter.is_empty() { "\u{E70D}" } else { "\u{E76C}" }, &glyphs, cr, &soft);
                    hits.push((cr, Act::Chevron(n)));
                }
                let ikey = if st.page == 2 { path.to_lowercase() } else { key.clone() };
                if let Some(bmp) = icon(st, &ikey, &path) {
                    crate::flyout::draw_icon(&rt, &bmp, x0 + indent, y + 6.0, 16.0);
                }
                txt(&label, &left, rect(x0 + indent + 22.0, y, name_end, y + ROW), &white);
                hits.push((r, Act::Row(n)));
            }
            rt.PopAxisAlignedClip();
            st.lines = all;
        }
    }
    // chevrons and buttons before rows, so rows do not shadow them
    hits.sort_by_key(|h| matches!(h.1, Act::Row(_)));
    st.hits = hits;
    Ok(())
}

/// Performance: four tiles at the left, the chosen one's graph and figures at the right.
unsafe fn draw_perf(st: &State, rt: &ID2D1DCRenderTarget, dw: &IDWriteFactory, x0: f32, w: f32, h: f32, hits: &mut Vec<(D2D_RECT_F, Act)>) -> windows::core::Result<()> {
    let b = |v: u32| rt.CreateSolidColorBrush(&rgb(v), None);
    let font = |size: f32, weight, align| -> windows::core::Result<IDWriteTextFormat> {
        let t = dw.CreateTextFormat(w!("Segoe UI Variable Text"), None, weight, DWRITE_FONT_STYLE_NORMAL, DWRITE_FONT_STRETCH_NORMAL, size, w!("en-us"))?;
        t.SetTextAlignment(align)?;
        t.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER)?;
        t.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP)?;
        Ok(t)
    };
    let txt = |s: &str, f: &IDWriteTextFormat, r: D2D_RECT_F, br: &ID2D1SolidColorBrush| {
        let u: Vec<u16> = s.encode_utf16().collect();
        rt.DrawText(&u, f, &r, br, D2D1_DRAW_TEXT_OPTIONS_CLIP, DWRITE_MEASURING_MODE_NATURAL);
    };
    let (white, soft) = (b(0xFFFFFF)?, b(0xBDBDBD)?);
    let p = crate::perf::latest();
    let values = [
        format!("{:.0}%", st.total_cpu),
        format!("{:.1}/{:.1} GB ({}%)", p.ram_used_gb, p.ram_total_gb, st.mem_load),
        p.disk_active.map_or("\u{2013}".into(), |v| format!("{v:.0}%")),
        p.gpu.map_or("\u{2013}".into(), |v| format!("{v:.0}%")),
        format!("S: {} R: {}", bits_text(st.net.1), bits_text(st.net.2)),
    ];
    let net_name = if st.net.0.is_empty() { "Network".to_string() } else { st.net.0.clone() };
    // a line graph with its area filled, newest at the right
    let graph = |r: D2D_RECT_F, data: &[f32], colour: u32, grid: bool| -> windows::core::Result<()> {
        rt.FillRectangle(&r, &b(0x161616)?);
        if grid {
            for k in 1..10 {
                let gx = r.left + (r.right - r.left) * k as f32 / 10.0;
                rt.FillRectangle(&rect(gx, r.top, gx + 1.0, r.bottom), &b(0x242424)?);
                let gy = r.top + (r.bottom - r.top) * k as f32 / 10.0;
                rt.FillRectangle(&rect(r.left, gy, r.right, gy + 1.0), &b(0x242424)?);
            }
        }
        let n = data.len();
        if n >= 2 {
            let step = (r.right - r.left) / (HIST - 1) as f32;
            let start = r.right - step * (n - 1) as f32;
            let pt = |i: usize| windows_numerics::Vector2 { X: start + step * i as f32, Y: r.bottom - (r.bottom - r.top) * (data[i] / 100.0).clamp(0.0, 1.0) };
            let fill = b(colour)?;
            fill.SetOpacity(0.25);
            let line = b(colour)?;
            for i in 1..n {
                let (a, c) = (pt(i - 1), pt(i));
                // the area under each segment, then the segment
                let f = rt.GetFactory()?;
                let geo = f.CreatePathGeometry()?;
                let sink = geo.Open()?;
                sink.BeginFigure(a, D2D1_FIGURE_BEGIN_FILLED);
                sink.AddLines(&[c, windows_numerics::Vector2 { X: c.X, Y: r.bottom }, windows_numerics::Vector2 { X: a.X, Y: r.bottom }]);
                sink.EndFigure(D2D1_FIGURE_END_CLOSED);
                sink.Close()?;
                rt.FillGeometry(&geo, &fill, None);
                rt.DrawLine(a, c, &line, 1.5, None);
            }
        }
        rt.DrawRectangle(&r, &b(colour)?, 1.0, None);
        Ok(())
    };
    let name_f = font(14.0, DWRITE_FONT_WEIGHT_SEMI_BOLD, DWRITE_TEXT_ALIGNMENT_LEADING)?;
    let val_f = font(12.0, DWRITE_FONT_WEIGHT_NORMAL, DWRITE_TEXT_ALIGNMENT_LEADING)?;
    for (k, (name, colour)) in METRIC.iter().enumerate() {
        let r = rect(x0 + 12.0, 64.0 + k as f32 * 72.0, x0 + 252.0, 132.0 + k as f32 * 72.0);
        let on = st.metric as usize == k;
        if on || st.hover == Some(Act::Metric(k as u8)) {
            rt.FillRoundedRectangle(&rrect(r, 4.0), &b(if on { 0x2D2D2D } else { 0x262626 })?);
        }
        graph(rect(r.left + 8.0, r.top + 10.0, r.left + 80.0, r.bottom - 10.0), &st.hist[k], *colour, false)?;
        txt(if k == 4 { &net_name } else { name }, &name_f, rect(r.left + 92.0, r.top + 10.0, r.right - 6.0, r.top + 34.0), &white);
        txt(&values[k], &val_f, rect(r.left + 92.0, r.top + 34.0, r.right - 6.0, r.bottom - 10.0), &soft);
        hits.push((r, Act::Metric(k as u8)));
    }
    // the chosen one, large
    let m = st.metric as usize;
    let gx = x0 + 280.0;
    txt(if m == 4 { &net_name } else { METRIC[m].0 }, &font(24.0, DWRITE_FONT_WEIGHT_SEMI_BOLD, DWRITE_TEXT_ALIGNMENT_LEADING)?, rect(gx, 60.0, w - 24.0, 96.0), &white);
    // what it is, at the right of the title (the processor's name, the memory total, the link speed)
    let mc = &st.machine;
    let what = match m { 0 => mc.cpu_name.clone(), 1 => format!("{:.1} GB", p.ram_total_gb), 4 if st.net.3 > 0 => format!("Link speed {}", bits_text(st.net.3 as f64)), _ => String::new() };
    txt(&what, &font(16.0, DWRITE_FONT_WEIGHT_NORMAL, DWRITE_TEXT_ALIGNMENT_TRAILING)?, rect(gx, 64.0, w - 24.0, 92.0), &white);
    txt(if m == 4 { "Throughput over 60 seconds" } else if m == 1 { "Memory usage over 60 seconds" } else { "% Utilization over 60 seconds" }, &val_f, rect(gx, 98.0, w - 24.0, 118.0), &soft);
    let gr = rect(gx, 122.0, w - 24.0, (h - 230.0).max(200.0));
    graph(gr, &st.hist[m], METRIC[m].1, true)?;
    // figures under the graph
    let up = GetTickCount64() / 1000;
    let gb = |b: u64| format!("{:.1} GB", b as f64 / 1073741824.0);
    let facts: Vec<(&str, String)> = match m {
        0 => vec![
            ("Utilization", values[0].clone()), ("Base speed", format!("{:.2} GHz", mc.base_mhz as f64 / 1000.0)), ("Processes", st.procs.len().to_string()), ("Threads", mc.threads.to_string()),
            ("Handles", mc.handles.to_string()), ("Cores", mc.cores.to_string()), ("Logical processors", mc.logical.to_string()), ("Up time", format!("{}:{:02}:{:02}:{:02}", up / 86400, up / 3600 % 24, up / 60 % 60, up % 60)),
        ],
        1 => vec![
            ("In use", format!("{:.1} GB", p.ram_used_gb)), ("Available", format!("{:.1} GB", (p.ram_total_gb - p.ram_used_gb).max(0.0))), ("Committed", format!("{}/{}", gb(mc.commit.0), gb(mc.commit.1))), ("Cached", gb(mc.cached)),
            ("Paged pool", format!("{:.0} MB", mc.paged as f64 / 1048576.0)), ("Non-paged pool", format!("{:.0} MB", mc.nonpaged as f64 / 1048576.0)), ("Load", format!("{}%", st.mem_load)),
        ],
        2 => vec![("Active time", values[2].clone()), ("Free on C:", p.disk_free_gb.map_or("\u{2013}".into(), |v| format!("{v:.0} GB")))],
        3 => vec![("Utilization", values[3].clone()), ("Temperature", p.gpu_temp.map_or("\u{2013}".into(), |t| format!("{t:.0} \u{00B0}C")))],
        _ => vec![("Send", bits_text(st.net.1)), ("Receive", bits_text(st.net.2)), ("Adapter", net_name.clone())],
    };
    for (k, (label, v)) in facts.iter().enumerate() {
        let cw = ((w - 24.0 - gx) / 4.0).min(170.0);
        let (fx, fy) = (gx + (k % 4) as f32 * cw, gr.bottom + (k / 4) as f32 * 56.0);
        txt(label, &val_f, rect(fx, fy + 14.0, fx + cw - 8.0, fy + 32.0), &soft);
        txt(v, &font(18.0, DWRITE_FONT_WEIGHT_NORMAL, DWRITE_TEXT_ALIGNMENT_LEADING)?, rect(fx, fy + 32.0, fx + cw - 8.0, fy + 60.0), &white);
    }
    Ok(())
}

// ======================= input =======================

/// Efficiency mode for one process: idle priority plus execution-speed throttling, as Task Manager does.
unsafe fn efficiency(pid: u32) {
    if pid == GetCurrentProcessId() {
        return;
    }
    if let Ok(h) = OpenProcess(PROCESS_SET_INFORMATION, false, pid) {
        let _ = SetPriorityClass(h, IDLE_PRIORITY_CLASS);
        let st = PROCESS_POWER_THROTTLING_STATE { Version: PROCESS_POWER_THROTTLING_CURRENT_VERSION, ControlMask: PROCESS_POWER_THROTTLING_EXECUTION_SPEED, StateMask: PROCESS_POWER_THROTTLING_EXECUTION_SPEED };
        let _ = SetProcessInformation(h, ProcessPowerThrottling, &st as *const _ as *const c_void, std::mem::size_of::<PROCESS_POWER_THROTTLING_STATE>() as u32);
        let _ = CloseHandle(h);
    }
}

/// Ask, then end the processes. Called with no state borrowed.
unsafe fn confirm_and_end(hwnd: HWND, what: String, pids: Vec<u32>) {
    let text = format!("End {what}?\n\nAny unsaved work in it will be lost.");
    if crate::dialog::ask(Some(hwnd), "Task Manager", &text, &["End task", "Cancel"], 1) != Some(0) {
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

/// What End task would end now: (description, pids, file path).
fn pending(st: &State) -> Option<(String, Vec<u32>, String)> {
    let (key, pid) = st.sel.clone()?;
    if st.page == 3 {
        let p = st.procs.iter().find(|p| Some(p.pid) == pid)?;
        return Some((format!("{} (process {})", p.exe, p.pid), vec![p.pid], p.path.clone()));
    }
    let g = st.groups.iter().find(|g| g.key == key)?;
    Some(match pid {
        Some(p) => (format!("{} (process {p})", g.name), vec![p], g.path.clone()),
        None => (format!("{} ({} processes)", g.name, g.procs.len()), g.procs.iter().map(|p| p.pid).collect(), g.path.clone()),
    })
}

/// Returns true when End task was asked for.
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
                Line::D(i) => st.sel = Some((st.procs[i].exe.to_lowercase(), Some(st.procs[i].pid))),
                Line::S(i) => st.sel = Some((st.startup[i].key.clone(), None)),
                Line::V(i) => st.sel = Some((st.services[i].name.clone(), None)),
                Line::A(i) => st.sel = Some((st.groups[i].key.clone(), None)),
                Line::U(i) => st.sel = Some((format!("user:{}", st.users[i].1), None)),
                Line::Head(_) | Line::O(_) => {}
            }
            false
        }
        Act::Opt(k) => {
            let h = HWND(WIN.load(Relaxed) as *mut c_void);
            if k == 0 {
                st.speed = (st.speed + 1) % SPEEDS.len() as u8;
                apply_speed(h, st.speed);
            } else {
                st.on_top = !st.on_top;
                let _ = SetWindowPos(h, Some(if st.on_top { HWND_TOPMOST } else { HWND_NOTOPMOST }), 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE);
            }
            save_prefs(st);
            false
        }
        Act::Sort(s) => {
            st.sort = Some(s);
            refresh(st);
            save_prefs(st);
            false
        }
        Act::Fold => {
            st.thin = !st.thin;
            false
        }
        Act::Page(p) => {
            st.page = p;
            st.sel = None;
            st.scroll = 0.0;
            if p == 2 {
                st.startup = crate::settings::startup_apps();
            }
            if p == 4 {
                st.services = services();
            }
            if p == 6 {
                st.users = users();
            }
            let _ = ShowWindow(st.search, if p == 0 || p == 3 || p == 4 { SW_SHOW } else { SW_HIDE });
            save_prefs(st);
            false
        }
        Act::Metric(m) => { st.metric = m; false }
        Act::Toggle => {
            if let Some(it) = st.sel.as_ref().and_then(|s| st.startup.iter().find(|i| i.key == s.0)).cloned() {
                crate::settings::set_startup(&it.key, !it.on);
                st.startup = crate::settings::startup_apps();
            }
            false
        }
        Act::RunTask => {
            // the Rust Run box, in the shell process
            if let Ok(h) = FindWindowW(w!("shellbits_winx"), None) {
                let mut pid = 0;
                GetWindowThreadProcessId(h, Some(&mut pid));
                let _ = AllowSetForegroundWindow(pid);
                let _ = PostMessageW(Some(h), crate::winx::WM_RUN_SHOW, WPARAM(0), LPARAM(0));
            }
            false
        }
        Act::End => true,
    }
}

/// The process's main window: visible, unowned, titled.
unsafe fn top_window(pid: u32) -> Option<HWND> {
    struct F { pid: u32, out: Option<HWND> }
    unsafe extern "system" fn each(h: HWND, lp: LPARAM) -> windows::core::BOOL {
        let f = &mut *(lp.0 as *mut F);
        let mut p = 0;
        GetWindowThreadProcessId(h, Some(&mut p));
        if p == f.pid && IsWindowVisible(h).as_bool() && GetWindow(h, GW_OWNER).map_or(true, |o| o.is_invalid()) && GetWindowTextLengthW(h) > 0 {
            f.out = Some(h);
            return false.into();
        }
        true.into()
    }
    let mut f = F { pid, out: None };
    let _ = EnumWindows(Some(each), LPARAM(&mut f as *mut F as isize));
    f.out
}

/// Right-click a row: End task / Open file location / Properties. Called with no state borrowed.
unsafe fn row_menu(hwnd: HWND, x: i32, y: i32) {
    let Some((what, pids, path)) = ST.with(|s| pending(&s.borrow())) else { return };
    let m = CreatePopupMenu().unwrap_or_default();
    let (page, grouped) = ST.with(|s| { let st = s.borrow(); (st.page, st.sel.as_ref().is_some_and(|(_, p)| p.is_none())) });
    let win = pids.iter().find_map(|&p| top_window(p));
    if grouped && page == 0 {
        let _ = AppendMenuW(m, MF_STRING, 6, w!("Expand"));
        let _ = AppendMenuW(m, MF_STRING | if win.is_some() { MF_ENABLED } else { MF_GRAYED }, 5, w!("Switch to"));
    }
    let _ = AppendMenuW(m, MF_STRING, 1, w!("End task"));
    let _ = AppendMenuW(m, MF_SEPARATOR, 0, PCWSTR::null());
    let has = if path.is_empty() { MF_GRAYED } else { MF_ENABLED };
    let _ = AppendMenuW(m, MF_STRING | has, 2, w!("Open file location"));
    let _ = AppendMenuW(m, MF_STRING | has, 3, w!("Properties"));
    let _ = AppendMenuW(m, MF_SEPARATOR, 0, PCWSTR::null());
    let _ = AppendMenuW(m, MF_STRING, 4, w!("Efficiency mode"));
    let _ = AppendMenuW(m, MF_SEPARATOR, 0, PCWSTR::null());
    if page == 0 { let _ = AppendMenuW(m, MF_STRING, 7, w!("Go to details")); }
    let _ = AppendMenuW(m, MF_STRING, 8, w!("Search online"));
    let mut pt = POINT { x, y };
    let _ = ClientToScreen(hwnd, &mut pt);
    let pick = crate::menu::track(m, hwnd, pt.x, pt.y, None) as i32;
    let _ = DestroyMenu(m);
    match pick {
        5 => { if let Some(w) = win { if IsIconic(w).as_bool() { let _ = ShowWindow(w, SW_RESTORE); } crate::flyout::force_foreground(w); } }
        6 => {
            ST.with(|s| { let mut st = s.borrow_mut(); if let Some((k, _)) = st.sel.clone() { if !st.open.remove(&k) { st.open.insert(k); } } });
            let _ = InvalidateRect(Some(hwnd), None, false);
        }
        7 => {
            let first = pids.first().copied();
            ST.with(|s| { let mut st = s.borrow_mut(); click(&mut st, Act::Page(3)); if let Some(p) = first { if let Some(e) = st.procs.iter().find(|x| x.pid == p) { st.sel = Some((e.exe.clone(), Some(p))); } } });
            let _ = InvalidateRect(Some(hwnd), None, false);
        }
        8 => {
            let name = std::path::Path::new(&path).file_name().map(|f| f.to_string_lossy().to_string()).unwrap_or_else(|| what.split(" (").next().unwrap_or("").to_string());
            let url = format!("https://www.bing.com/search?q={}", crate::launcher::url_encode(&name));
            let _ = windows::Win32::UI::Shell::ShellExecuteW(None, w!("open"), &windows::core::HSTRING::from(url), PCWSTR::null(), PCWSTR::null(), SW_SHOWNORMAL);
        }
        1 => {
            confirm_and_end(hwnd, what, pids);
            ST.with(|s| { let mut st = s.borrow_mut(); st.sel = None; refresh(&mut st); });
        }
        2 => {
            // the folder in the Rust File Explorer (same apps process)
            if let Some(dir) = std::path::Path::new(&path).parent() {
                crate::files::request(&dir.to_string_lossy());
                if let Ok(h) = FindWindowW(w!("shellbits_apps"), None) {
                    let _ = PostMessageW(Some(h), WM_HOTKEY, WPARAM(crate::FILES_ID as usize), LPARAM(0));
                }
            }
        }
        4 => {
            // Windows' efficiency mode: lowest priority and power throttling (EcoQoS) for these processes
            if crate::dialog::ask(Some(hwnd), "Efficiency mode", &format!("Turn on efficiency mode for {what}?\n\nIt may run slower; it saves power and keeps other apps responsive."), &["Turn on", "Cancel"], 0) == Some(0) {
                for p in &pids {
                    efficiency(*p);
                }
            }
        }
        3 => {
            let _ = windows::Win32::UI::Shell::SHObjectProperties(Some(hwnd), windows::Win32::UI::Shell::SHOP_FILEPATH, &HSTRING::from(path), PCWSTR::null());
        }
        _ => {}
    }
}

/// Refresh as often as the chosen update speed says (Paused: not at all).
unsafe fn apply_speed(h: HWND, speed: u8) {
    let _ = KillTimer(Some(h), 1);
    let ms = SPEEDS[speed as usize % SPEEDS.len()].1;
    if ms > 0 {
        SetTimer(Some(h), 1, ms, None);
    }
}

/// Right-click a service: Start / Stop / Restart. Changing a service needs an administrator, so Windows
/// asks (its prompt) and sc.exe does it.
unsafe fn service_menu(hwnd: HWND, x: i32, y: i32) {
    let Some(svc) = ST.with(|s| { let st = s.borrow(); st.sel.as_ref().and_then(|k| st.services.iter().find(|v| v.name == k.0)).cloned() }) else { return };
    let items = vec![
        crate::menu::Item { enabled: !svc.running, ..crate::menu::Item::new(1, 0xE768, "Start") },
        crate::menu::Item { enabled: svc.running, ..crate::menu::Item::new(2, 0xE71A, "Stop") },
        crate::menu::Item { enabled: svc.running, ..crate::menu::Item::new(3, 0xE72C, "Restart") },
        crate::menu::Item::sep(),
        crate::menu::Item::new(4, 0, "Startup type: Automatic"),
        crate::menu::Item::new(5, 0, "Startup type: Manual"),
        crate::menu::Item::new(6, 0, "Startup type: Disabled"),
    ];
    let mut pt = POINT { x, y };
    let _ = ClientToScreen(hwnd, &mut pt);
    let args = match crate::menu::pick(hwnd, items, pt.x, pt.y) {
        Some(1) => format!("/c sc start \"{}\"", svc.name),
        Some(2) => format!("/c sc stop \"{}\"", svc.name),
        Some(3) => format!("/c sc stop \"{0}\" & timeout /t 2 >nul & sc start \"{0}\"", svc.name),
        // the Services console's startup type, through Windows' own sc.exe (asks for approval: UAC)
        Some(4) => format!("/c sc config \"{}\" start= auto", svc.name),
        Some(5) => format!("/c sc config \"{}\" start= demand", svc.name),
        Some(6) => format!("/c sc config \"{}\" start= disabled", svc.name),
        _ => return,
    };
    windows::Win32::UI::Shell::ShellExecuteW(Some(hwnd), w!("runas"), w!("cmd.exe"), &HSTRING::from(args), PCWSTR::null(), SW_HIDE);
    std::thread::sleep(std::time::Duration::from_millis(1500));
    ST.with(|s| s.borrow_mut().services = services());
}

fn perf_ping() {
    unsafe {
        let _ = PostMessageW(Some(HWND(WIN.load(Relaxed) as *mut c_void)), WM_TM_PERF, WPARAM(0), LPARAM(0));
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
            if let Some((what, pids, _)) = ST.with(|s| pending(&s.borrow())) {
                confirm_and_end(hwnd, what, pids);
                ST.with(|s| { let mut st = s.borrow_mut(); st.sel = None; refresh(&mut st); });
            }
        }
    };
    let hit_at = |x: f32, y: f32| ST.with(|s| s.borrow().hits.iter().find(|(r, _)| x >= r.left && x < r.right && y >= r.top && y < r.bottom).map(|h| h.1));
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
        WM_SIZE => {
            let s = ST.with(|s| s.borrow().search);
            let _ = SetWindowPos(s, None, (w / 2.0 - 140.0).max(NAV + 220.0) as i32, 14, 280, 24, SWP_NOZORDER | SWP_NOACTIVATE);
            repaint();
            LRESULT(0)
        }
        WM_TM_PERF => LRESULT(0), // the sampler has new figures; the 1 s timer repaints
        WM_TIMER if wp.0 == T_GLIDE => {
            let before = ST.with(|s| s.borrow().scroll);
            let stop = match GOAL.with(|g| g.get()) {
                Some(goal) => {
                    let (next, done) = crate::files::glide(before, goal);
                    ST.with(|s| s.borrow_mut().scroll = next);
                    repaint(); // draw clamps at the list ends
                    done || ST.with(|s| s.borrow().scroll) == before
                }
                None => true,
            };
            if stop {
                GOAL.with(|g| g.set(None));
                let _ = KillTimer(Some(hwnd), T_GLIDE);
            }
            LRESULT(0)
        }
        WM_TIMER => {
            ST.with(|s| refresh(&mut s.borrow_mut()));
            repaint();
            LRESULT(0)
        }
        WM_COMMAND if (wp.0 >> 16) as u32 == EN_CHANGE => {
            let s = ST.with(|s| s.borrow().search);
            let mut buf = [0u16; 128];
            let n = GetWindowTextW(s, &mut buf) as usize;
            ST.with(|st| { let mut st = st.borrow_mut(); st.filter = String::from_utf16_lossy(&buf[..n]); st.scroll = 0.0; });
            repaint();
            LRESULT(0)
        }
        WM_CTLCOLOREDIT => {
            let dc = HDC(wp.0 as *mut c_void);
            SetTextColor(dc, COLORREF(0xFFFFFF));
            SetBkColor(dc, COLORREF(0x2D2D2D));
            static BRUSH: AtomicIsize = AtomicIsize::new(0);
            if BRUSH.load(Relaxed) == 0 {
                BRUSH.store(CreateSolidBrush(COLORREF(0x2D2D2D)).0 as isize, Relaxed);
            }
            LRESULT(BRUSH.load(Relaxed))
        }
        WM_MOUSEWHEEL => {
            let d = ((wp.0 >> 16) & 0xFFFF) as i16 as f32;
            let now = ST.with(|s| s.borrow().scroll);
            GOAL.with(|g| g.set(Some(g.get().unwrap_or(now) - d / 120.0 * ROW * 3.0)));
            SetTimer(Some(hwnd), T_GLIDE, 8, None);
            LRESULT(0)
        }
        WM_MOUSEMOVE => {
            let (x, y) = pt();
            let hv = hit_at(x, y);
            let ch = ST.with(|s| { let mut st = s.borrow_mut(); let c = hv != st.hover; st.hover = hv; c });
            if ch { repaint(); }
            LRESULT(0)
        }
        WM_LBUTTONUP | WM_LBUTTONDBLCLK => {
            let (x, y) = pt();
            let a = match (hit_at(x, y), msg) { (Some(Act::Row(n)), WM_LBUTTONDBLCLK) => Some(Act::Chevron(n)), (a, _) => a };
            let want = a.is_some_and(|a| ST.with(|s| click(&mut s.borrow_mut(), a)));
            end(want);
            repaint();
            LRESULT(0)
        }
        WM_RBUTTONUP => {
            let (x, y) = pt();
            if let Some(Act::Row(n)) = hit_at(x, y) {
                let page = ST.with(|s| { let mut st = s.borrow_mut(); click(&mut st, Act::Row(n)); st.page });
                repaint();
                if page == 0 || page == 3 {
                    row_menu(hwnd, x as i32, y as i32);
                    repaint();
                } else if page == 4 {
                    service_menu(hwnd, x as i32, y as i32);
                    repaint();
                }
            }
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
                    let sel = st.sel.clone();
                    let cur = rows.iter().position(|&n| match &st.lines[n] {
                        Line::G(i) => sel == Some((st.groups[*i].key.clone(), None)),
                        Line::P(i, p) => sel == Some((st.groups[*i].key.clone(), Some(st.groups[*i].procs[*p].pid))),
                        Line::D(i) => sel.as_ref().and_then(|s| s.1) == Some(st.procs[*i].pid),
                        Line::S(i) => sel.as_ref().map(|s| &s.0) == Some(&st.startup[*i].key),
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
            } else if GetKeyState(VK_CONTROL.0 as i32) < 0 && k == VK_TAB {
                // Ctrl+Tab / Ctrl+Shift+Tab: next / previous page, as in Windows' Task Manager
                let back = GetKeyState(VK_SHIFT.0 as i32) < 0;
                ST.with(|s| { let mut st = s.borrow_mut(); let n = 8u8; let p = if back { (st.page + n - 1) % n } else { (st.page + 1) % n }; click(&mut st, Act::Page(p)); });
            } else if k == VK_F5 {
                ST.with(|s| refresh(&mut s.borrow_mut()));
            } else if k == VK_RETURN || (k == VK_RIGHT) || (k == VK_LEFT) {
                // Enter: switch to the app; Right / Left: open / fold the group
                let sel = ST.with(|s| s.borrow().sel.clone());
                if let Some((key, None)) = sel {
                    if k == VK_RETURN {
                        let pids: Vec<u32> = ST.with(|s| s.borrow().groups.iter().find(|g| g.key == key).map(|g| g.procs.iter().map(|p| p.pid).collect()).unwrap_or_default());
                        if let Some(w) = pids.iter().find_map(|&p| top_window(p)) { if IsIconic(w).as_bool() { let _ = ShowWindow(w, SW_RESTORE); } crate::flyout::force_foreground(w); }
                    } else {
                        ST.with(|s| { let mut st = s.borrow_mut(); if k == VK_RIGHT { st.open.insert(key); } else { st.open.remove(&key); } });
                    }
                }
            } else if GetKeyState(VK_CONTROL.0 as i32) < 0 && k == VK_F {
                let s = ST.with(|s| s.borrow().search);
                let _ = SetFocus(Some(s));
            }
            repaint();
            LRESULT(0)
        }
        WM_CLOSE => { let _ = DestroyWindow(hwnd); LRESULT(0) }
        WM_DESTROY => {
            crate::perf::stop();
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
        let Ok(w_) = CreateWindowExW(WINDOW_EX_STYLE(0), w!("shellbits_taskmgr"), w!("Task Manager"), WS_OVERLAPPEDWINDOW | WS_CLIPCHILDREN, CW_USEDEFAULT, CW_USEDEFAULT, 1060, 720, None, None, Some(inst), None) else { return };
        h = w_;
        let dark = 1u32;
        let _ = DwmSetWindowAttribute(h, DWMWA_USE_IMMERSIVE_DARK_MODE, &dark as *const _ as *const c_void, 4);
        WIN.store(h.0 as isize, Relaxed);
        // the search box ("Type a name, publisher, or PID to search")
        let search = CreateWindowExW(WINDOW_EX_STYLE(0), w!("EDIT"), w!(""), WS_CHILD | WS_VISIBLE | WINDOW_STYLE(ES_AUTOHSCROLL as u32), 0, 0, 10, 10, Some(h), None, Some(inst), None).unwrap_or_default();
        SendMessageW(search, WM_SETFONT, Some(WPARAM(GetStockObject(DEFAULT_GUI_FONT).0 as usize)), Some(LPARAM(1)));
        SendMessageW(search, EM_SETCUEBANNER, Some(WPARAM(1)), Some(LPARAM(w!("Type a name or PID to search").as_ptr() as isize)));
        let (page, sort) = parse_prefs(&std::fs::read_to_string(prefs_file()).unwrap_or_default());
        ST.with(|s| {
            let mut st = s.borrow_mut();
            st.search = search;
            st.sort = sort;
            refresh(&mut st);
        });
        let _ = page; // Windows starts at its default start page, Processes
        ST.with(|s| { click(&mut s.borrow_mut(), Act::Page(0)); });
        crate::perf::start(perf_ping); // disk / GPU / temperature figures for the Performance page
        let prefs = std::fs::read_to_string(prefs_file()).unwrap_or_default();
        let opt = |k: &str| prefs.lines().find_map(|l| l.strip_prefix(k)).and_then(|v| v.trim().parse::<u8>().ok());
        let (speed, top) = (opt("speed=").unwrap_or(0).min(3), opt("top=") == Some(1));
        ST.with(|s| { let mut st = s.borrow_mut(); st.speed = speed; st.on_top = top; st.machine = machine(); });
        apply_speed(h, speed);
        if top {
            let _ = SetWindowPos(h, Some(HWND_TOPMOST), 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE);
        }
        let mut rc = RECT::default();
        let _ = GetClientRect(h, &mut rc);
        SendMessageW(h, WM_SIZE, None, Some(LPARAM(((rc.bottom as isize) << 16) | rc.right as isize)));
    }
    crate::flyout::show_painted(h, if IsIconic(h).as_bool() { SW_RESTORE } else { SW_SHOW });
    crate::flyout::force_foreground(h);
}

/// `--snapshot-taskmgr out.bmp [name|cpu|mem] [page 0-3]`: samples a few seconds, rendered off-screen.
pub unsafe fn snapshot(out: &str, sort: &str, page: &str) -> windows::core::Result<()> {
    let (w, h) = (1060i32, 720i32);
    let bi = BITMAPINFO { bmiHeader: BITMAPINFOHEADER { biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32, biWidth: w, biHeight: -h, biPlanes: 1, biBitCount: 32, ..Default::default() }, ..Default::default() };
    let mut bits = std::ptr::null_mut();
    let dib = CreateDIBSection(None, &bi, DIB_RGB_COLORS, &mut bits, None, 0)?;
    let dc = CreateCompatibleDC(None);
    let old = SelectObject(dc, dib.into());
    let page: u8 = page.parse().unwrap_or(0);
    if page == 1 {
        crate::perf::start(|| {});
    }
    ST.with(|s| -> windows::core::Result<()> {
        let mut st = s.borrow_mut();
        st.sort = match sort { "cpu" => Some(Sort::Cpu), "mem" => Some(Sort::Mem), _ => None };
        for _ in 0..if page == 1 { 8 } else { 2 } {
            refresh(&mut st);
            std::thread::sleep(std::time::Duration::from_millis(1000));
        }
        refresh(&mut st);
        st.page = page;
        if page == 2 {
            st.startup = crate::settings::startup_apps();
        }
        if page == 4 {
            st.services = services();
        }
        if page == 6 {
            st.users = users();
        }
        st.machine = machine();
        if page == 0 {
            if let Some(g) = st.groups.iter().find(|g| g.procs.len() > 1).map(|g| g.key.clone()) {
                st.open.insert(g.clone()); // one group open, to show the process rows
                st.sel = Some((g, None));
            }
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
    #[test]
    fn children_count_with_the_app_that_started_them() {
        let mut v = vec![p(10, "explorer.exe", 0.0, 1), p(20, "Lunar Client.exe", 0.2, 1), p(30, "javaw.exe", 37.5, 1), p(40, "notepad.exe", 1.0, 1)];
        v[1].parent = 10; // Explorer started Lunar Client
        v[2].parent = 20; // Lunar Client started the game
        v[3].parent = 10;
        let g = group(&v, &HashSet::new(), &HashMap::new(), Sort::Cpu);
        let lunar = g.iter().find(|g| g.key == "lunar client.exe").unwrap();
        assert_eq!(lunar.procs.len(), 2);
        assert!((lunar.cpu - 37.7).abs() < 0.01);
        assert!(g.iter().any(|g| g.key == "notepad.exe")); // Explorer's children stay their own
        assert!(!g.iter().any(|g| g.key == "javaw.exe"));
    }
    #[test]
    fn new_page_texts() {
        assert_eq!(super::cpu_time_text(3_723 * 10_000_000), "1:02:03");
        assert_eq!(super::size_text(1536 * 1048576), "1.5 GB");
        assert_eq!(super::size_text(5 * 1048576), "5.0 MB");
        assert_eq!(super::bits_text(8_000.0), "8.0 Kbps");
        assert_eq!(super::bits_text(2_500_000.0), "2.5 Mbps");
    }
    fn p(pid: u32, exe: &str, cpu: f32, mem: u64) -> Proc { Proc { pid, exe: exe.into(), path: String::new(), cpu, mem, disk: 0.0, threads: 1, cpu_time: 0, io_total: 0, session: 1, parent: 0, started: 0 } }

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
        assert_eq!(heat(0.0), 0x11243E); // measured from Windows 11 at 0%
    }

    #[test]
    fn search_and_prefs() {
        assert!(matches("chr", "Google Chrome", "chrome.exe", 5));
        assert!(matches("1234", "x", "x.exe", 1234));
        assert!(!matches("zzz", "Google Chrome", "chrome.exe", 5));
        assert!(matches("", "a", "a", 1));
        assert_eq!(parse_prefs("page=2\nsort=mem\n"), (2, Some(Sort::Mem)));
        assert_eq!(parse_prefs("page=9"), (7, None)); // 7 pages since App history, Users and Settings
    }
}
