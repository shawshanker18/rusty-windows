//! Admin tools (Phase 6) in one dark Windows 11 list window: Event Viewer, Device Manager, Disk Management
//! and Registry Editor. Each is a table of rows read from Windows itself; double-click (or Enter) goes into
//! a row where that means something (a registry key, an event's full text), Backspace goes back, F5 reloads.
//! Read-only on purpose: changing devices, disks or the registry stays with Windows' own tools.
//!
//! `shellbits --tool events|devices|disks|registry` (its own process: a slow query never touches the shell).

use std::cell::RefCell;

use windows::core::{w, HSTRING};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Direct2D::Common::*;
use windows::Win32::Graphics::Direct2D::*;
use windows::Win32::Graphics::DirectWrite::*;
use windows::Win32::Graphics::Dwm::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::flyout::{rect, utf16};
use crate::quick::rgb;

const HEAD: f32 = 88.0; // title + path + column header
const ROW: f32 = 30.0;

#[derive(Default)]
struct St {
    tool: String,
    title: String,
    path: Vec<String>, // where we are (registry keys, or the event opened)
    cols: Vec<(String, f32)>,
    rows: Vec<Vec<String>>,
    sel: usize,
    scroll: f32,
    rt: Option<ID2D1DCRenderTarget>,
    dw: Option<IDWriteFactory>,
}

thread_local!(static ST: RefCell<St> = RefCell::new(St::default()));

// ======================= data =======================

fn run(cmd: &str, args: &[&str]) -> String {
    use std::os::windows::process::CommandExt;
    std::process::Command::new(cmd).args(args).creation_flags(0x0800_0000).output().map(|o| String::from_utf8_lossy(&o.stdout).into_owned()).unwrap_or_default()
}

/// The text between `<tag ...>` and `</tag>`, or an attribute `name='...'` inside the first `<tag`.
fn xml_text(s: &str, tag: &str) -> String {
    let Some(a) = s.find(&format!("<{tag}")) else { return String::new() };
    let Some(b) = s[a..].find('>') else { return String::new() };
    let start = a + b + 1;
    s[start..].find(&format!("</{tag}>")).map(|e| s[start..start + e].to_string()).unwrap_or_default()
}
fn xml_attr(s: &str, tag: &str, attr: &str) -> String {
    let Some(a) = s.find(&format!("<{tag}")) else { return String::new() };
    let rest = &s[a..];
    let end = rest.find('>').unwrap_or(rest.len());
    let head = &rest[..end];
    for q in ['\'', '"'] {
        if let Some(p) = head.find(&format!("{attr}={q}")) {
            let v = &head[p + attr.len() + 2..];
            return v[..v.find(q).unwrap_or(v.len())].to_string();
        }
    }
    String::new()
}

/// Event Viewer: the newest 150 events of the System and Application logs, newest first.
pub fn parse_events(xml: &str, log: &str) -> Vec<Vec<String>> {
    xml.split("<Event ").skip(1).map(|e| {
        let level = match xml_text(e, "Level").as_str() { "1" => "Critical", "2" => "Error", "3" => "Warning", "4" | "0" => "Information", _ => "Verbose" };
        let when = xml_attr(e, "TimeCreated", "SystemTime").replace('T', " ");
        let when = when.get(..19).unwrap_or(&when).to_string();
        vec![level.to_string(), when, xml_attr(e, "Provider", "Name"), xml_text(e, "EventID"), log.to_string()]
    }).collect()
}

fn events() -> Vec<Vec<String>> {
    let mut v = Vec::new();
    for log in ["System", "Application"] {
        v.extend(parse_events(&run("wevtutil", &["qe", log, "/c:150", "/rd:true", "/f:xml"]), log));
    }
    v.sort_by(|a, b| b[1].cmp(&a[1]));
    v
}

/// Device Manager: pnputil's device list -> (class, name, status, instance id), by class.
pub fn parse_devices(text: &str) -> Vec<Vec<String>> {
    let mut out = Vec::new();
    let (mut id, mut name, mut class, mut status) = (String::new(), String::new(), String::new(), String::new());
    let mut flush = |id: &mut String, name: &mut String, class: &mut String, status: &mut String| {
        if !id.is_empty() {
            out.push(vec![std::mem::take(class), std::mem::take(name), std::mem::take(status), std::mem::take(id)]);
        }
    };
    for line in text.lines() {
        let Some((k, v)) = line.split_once(':') else { continue };
        let v = v.trim().to_string();
        match k.trim() {
            "Instance ID" => { flush(&mut id, &mut name, &mut class, &mut status); id = v; }
            "Device Description" => name = v,
            "Class Name" => class = v,
            "Status" => status = v,
            _ => {}
        }
    }
    flush(&mut id, &mut name, &mut class, &mut status);
    out.sort_by(|a, b| a[0].to_lowercase().cmp(&b[0].to_lowercase()).then(a[1].cmp(&b[1])));
    out
}

fn devices() -> Vec<Vec<String>> {
    parse_devices(&run("pnputil", &["/enum-devices"]))
}

fn disks() -> Vec<Vec<String>> {
    use windows::Win32::Storage::FileSystem::*;
    let gb = |b: u64| format!("{:.1} GB", b as f64 / 1_073_741_824.0);
    let mut v = Vec::new();
    for l in b'A'..=b'Z' {
        let root = format!("{}:\\", l as char);
        let r = HSTRING::from(root.as_str());
        let kind = unsafe { GetDriveTypeW(&r) };
        if kind < 2 {
            continue;
        }
        let (mut label, mut fs) = ([0u16; 64], [0u16; 32]);
        let _ = unsafe { GetVolumeInformationW(&r, Some(&mut label), None, None, None, Some(&mut fs)) };
        let (mut free, mut total) = (0u64, 0u64);
        let _ = unsafe { GetDiskFreeSpaceExW(&r, None, Some(&mut total), Some(&mut free)) };
        let s = |b: &[u16]| String::from_utf16_lossy(&b[..b.iter().position(|c| *c == 0).unwrap_or(b.len())]);
        let kind = match kind { 2 => "Removable", 3 => "Fixed", 4 => "Network", 5 => "CD/DVD", 6 => "RAM disk", _ => "" };
        let pct = if total > 0 { format!("{:.0} %", free as f64 * 100.0 / total as f64) } else { String::new() };
        v.push(vec![root, s(&label), kind.into(), s(&fs), gb(total), gb(free), pct]);
    }
    v
}

/// Registry Editor: the subkeys of `path` (rows ending in \) then its values.
fn registry(path: &[String]) -> Vec<Vec<String>> {
    use windows::Win32::System::Registry::*;
    if path.is_empty() {
        return ["HKEY_CLASSES_ROOT", "HKEY_CURRENT_USER", "HKEY_LOCAL_MACHINE", "HKEY_USERS", "HKEY_CURRENT_CONFIG"].iter().map(|k| vec![format!("{k}\\"), "Key".into(), String::new()]).collect();
    }
    let root = match path[0].as_str() { "HKEY_CLASSES_ROOT" => HKEY_CLASSES_ROOT, "HKEY_CURRENT_USER" => HKEY_CURRENT_USER, "HKEY_LOCAL_MACHINE" => HKEY_LOCAL_MACHINE, "HKEY_USERS" => HKEY_USERS, _ => HKEY_CURRENT_CONFIG };
    let sub = HSTRING::from(path[1..].join("\\"));
    let mut k = HKEY::default();
    let mut out = Vec::new();
    unsafe {
        if RegOpenKeyExW(root, &sub, None, KEY_READ, &mut k).is_err() {
            return vec![vec!["(cannot open: access denied)".into(), String::new(), String::new()]];
        }
        let mut keys = Vec::new();
        for i in 0.. {
            let mut name = [0u16; 256];
            let mut n = name.len() as u32;
            if RegEnumKeyExW(k, i, Some(windows::core::PWSTR(name.as_mut_ptr())), &mut n, None, None, None, None).is_err() {
                break;
            }
            keys.push(vec![format!("{}\\", String::from_utf16_lossy(&name[..n as usize])), "Key".into(), String::new()]);
        }
        keys.sort_by(|a, b| a[0].to_lowercase().cmp(&b[0].to_lowercase()));
        out.extend(keys);
        for i in 0.. {
            let mut name = [0u16; 512];
            let mut n = name.len() as u32;
            let mut kind = REG_VALUE_TYPE::default();
            let mut data = vec![0u8; 4096];
            let mut dn = data.len() as u32;
            if RegEnumValueW(k, i, Some(windows::core::PWSTR(name.as_mut_ptr())), &mut n, None, Some(&mut kind.0 as *mut _ as *mut u32), Some(data.as_mut_ptr()), Some(&mut dn)).is_err() {
                break;
            }
            data.truncate(dn as usize);
            let nm = String::from_utf16_lossy(&name[..n as usize]);
            let (t, v) = match kind {
                REG_SZ | REG_EXPAND_SZ => ("REG_SZ", String::from_utf16_lossy(&data.chunks(2).map(|c| u16::from_le_bytes([c[0], *c.get(1).unwrap_or(&0)])).take_while(|c| *c != 0).collect::<Vec<_>>())),
                REG_DWORD if data.len() >= 4 => { let d = u32::from_le_bytes([data[0], data[1], data[2], data[3]]); ("REG_DWORD", format!("0x{d:08x} ({d})")) }
                REG_QWORD if data.len() >= 8 => ("REG_QWORD", format!("{}", u64::from_le_bytes(data[..8].try_into().unwrap()))),
                REG_MULTI_SZ => ("REG_MULTI_SZ", String::from_utf16_lossy(&data.chunks(2).map(|c| u16::from_le_bytes([c[0], *c.get(1).unwrap_or(&0)])).map(|c| if c == 0 { b' ' as u16 } else { c }).collect::<Vec<_>>()).trim().to_string()),
                _ => ("REG_BINARY", data.iter().take(32).map(|b| format!("{b:02x}")).collect::<Vec<_>>().join(" ")),
            };
            out.push(vec![if nm.is_empty() { "(Default)".into() } else { nm }, t.into(), v]);
        }
        let _ = RegCloseKey(k);
    }
    out
}

/// Control Panel home: the classic applets, opened by Windows' own control.exe (canonical names).
const APPLETS: [(&str, &str, &str); 16] = [
    ("System and Security", "Security and Maintenance", "Microsoft.ActionCenter"),
    ("System and Security", "Windows Defender Firewall", "Microsoft.WindowsFirewall"),
    ("System and Security", "Power Options", "Microsoft.PowerOptions"),
    ("System and Security", "Backup and Restore (Windows 7)", "Microsoft.BackupAndRestore"),
    ("System and Security", "Administrative Tools", "Microsoft.AdministrativeTools"),
    ("Network and Internet", "Network and Sharing Center", "Microsoft.NetworkAndSharingCenter"),
    ("Network and Internet", "Internet Options", "Microsoft.InternetOptions"),
    ("Hardware and Sound", "Devices and Printers", "Microsoft.DevicesAndPrinters"),
    ("Hardware and Sound", "Sound", "Microsoft.Sound"),
    ("Hardware and Sound", "Mouse", "Microsoft.Mouse"),
    ("Programs", "Programs and Features", "Microsoft.ProgramsAndFeatures"),
    ("Programs", "Default Programs", "Microsoft.DefaultPrograms"),
    ("User Accounts", "User Accounts", "Microsoft.UserAccounts"),
    ("User Accounts", "Credential Manager", "Microsoft.CredentialManager"),
    ("Clock and Region", "Region", "Microsoft.RegionAndLanguage"),
    ("Ease of Access", "Ease of Access Center", "Microsoft.EaseOfAccessCenter"),
];

/// Character Map: the characters of the common symbol blocks; Enter / double-click copies one.
const BLOCKS: [(&str, u32, u32); 9] = [
    ("Latin-1 Supplement", 0xA1, 0xFF), ("General Punctuation", 0x2010, 0x205E), ("Currency Symbols", 0x20A0, 0x20C0),
    ("Letterlike Symbols", 0x2100, 0x214F), ("Arrows", 0x2190, 0x21FF), ("Mathematical Operators", 0x2200, 0x22FF),
    ("Box Drawing", 0x2500, 0x257F), ("Geometric Shapes", 0x25A0, 0x25FF), ("Dingbats", 0x2700, 0x27BF),
];

fn charmap() -> Vec<Vec<String>> {
    BLOCKS.iter().flat_map(|(name, a, b)| (*a..=*b).filter_map(move |c| char::from_u32(c).map(|ch| vec![ch.to_string(), format!("U+{c:04X}"), name.to_string()]))).collect()
}

// ---- Sound Recorder: Windows' MCI waveaudio device records the default microphone to WAV ----
fn rec_dir() -> std::path::PathBuf {
    std::path::PathBuf::from(std::env::var("USERPROFILE").unwrap_or_default()).join("Documents").join("Sound recordings")
}
fn mci(cmd: &str) -> bool {
    let c = HSTRING::from(cmd);
    unsafe { windows::Win32::Media::Multimedia::mciSendStringW(&c, None, None) == 0 }
}
static REC_START: std::sync::Mutex<Option<std::time::Instant>> = std::sync::Mutex::new(None);

/// R: start recording, or stop and save it as "Recording N.wav".
fn toggle_record() -> Option<String> {
    let mut at = REC_START.lock().unwrap();
    if at.take().is_some() {
        let _ = std::fs::create_dir_all(rec_dir());
        let n = (1..).find(|n| !rec_dir().join(format!("Recording ({n}).wav")).exists()).unwrap_or(1);
        let path = rec_dir().join(format!("Recording ({n}).wav"));
        mci("stop rec");
        let ok = mci(&format!("save rec \"{}\"", path.display()));
        mci("close rec");
        return Some(if ok { format!("Saved {}", path.display()) } else { "Could not save the recording".into() });
    }
    mci("close rec");
    if mci("open new type waveaudio alias rec") && mci("set rec bitspersample 16 samplespersec 44100 channels 1") && mci("record rec") {
        *at = Some(std::time::Instant::now());
        None
    } else {
        mci("close rec");
        Some("No microphone could be opened".into())
    }
}

fn recordings() -> Vec<Vec<String>> {
    let mut v: Vec<(std::time::SystemTime, Vec<String>)> = std::fs::read_dir(rec_dir()).into_iter().flatten().flatten()
        .filter(|e| e.path().extension().is_some_and(|x| x.eq_ignore_ascii_case("wav") || x.eq_ignore_ascii_case("m4a")))
        .filter_map(|e| {
            let m = e.metadata().ok()?;
            let secs = m.len().saturating_sub(44) / 88_200; // 16-bit mono 44.1 kHz
            let when = m.modified().ok()?;
            let ago = when.duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
            Some((when, vec![e.file_name().to_string_lossy().into(), format!("{}:{:02}", secs / 60, secs % 60), crate::launcher::ago(ago, false), e.path().to_string_lossy().into()]))
        }).collect();
    v.sort_by(|a, b| b.0.cmp(&a.0));
    v.into_iter().map(|x| x.1).collect()
}

fn load(st: &mut St) {
    let (title, cols, rows): (&str, Vec<(&str, f32)>, Vec<Vec<String>>) = match st.tool.as_str() {
        "events" => ("Event Viewer", vec![("Level", 110.0), ("Date and time", 180.0), ("Source", 300.0), ("Event ID", 90.0), ("Log", 120.0)], events()),
        "devices" => ("Device Manager", vec![("Class", 170.0), ("Device", 420.0), ("Status", 120.0), ("Instance ID", 600.0)], devices()),
        "control" => ("Control Panel", vec![("Category", 220.0), ("Item", 360.0), ("Opens", 400.0)], APPLETS.iter().map(|(c, n, k)| vec![c.to_string(), n.to_string(), format!("control /name {k}")]).collect()),
        "recorder" => ("Sound Recorder", vec![("Recording", 360.0), ("Length", 100.0), ("Date", 220.0), ("File", 480.0)], recordings()),
        "charmap" => ("Character Map", vec![("Character", 120.0), ("Code", 120.0), ("Block", 300.0)], charmap()),
        "disks" => ("Disk Management", vec![("Volume", 80.0), ("Label", 200.0), ("Type", 110.0), ("File system", 110.0), ("Capacity", 120.0), ("Free", 120.0), ("% Free", 80.0)], disks()),
        _ => ("Registry Editor", vec![("Name", 360.0), ("Type", 130.0), ("Data", 700.0)], registry(&st.path)),
    };
    st.title = title.into();
    st.cols = cols.into_iter().map(|(a, b)| (a.to_string(), b)).collect();
    st.rows = rows;
    st.sel = 0;
    st.scroll = 0.0;
}

// ======================= window =======================

unsafe fn draw(st: &St, w: f32, h: f32) -> windows::core::Result<()> {
    let rt = st.rt.clone().unwrap();
    let dw = st.dw.clone().unwrap();
    let b = |c: u32| rt.CreateSolidColorBrush(&rgb(c), None);
    let f = |size: f32, bold: bool| -> windows::core::Result<IDWriteTextFormat> {
        let t = dw.CreateTextFormat(w!("Segoe UI Variable Text"), None, if bold { DWRITE_FONT_WEIGHT_SEMI_BOLD } else { DWRITE_FONT_WEIGHT_NORMAL }, DWRITE_FONT_STYLE_NORMAL, DWRITE_FONT_STRETCH_NORMAL, size, w!("en-us"))?;
        t.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP)?;
        t.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER)?;
        let trim = DWRITE_TRIMMING { granularity: DWRITE_TRIMMING_GRANULARITY_CHARACTER, ..Default::default() };
        t.SetTrimming(&trim, &dw.CreateEllipsisTrimmingSign(&t)?)?;
        Ok(t)
    };
    let (title, body, head) = (f(20.0, true)?, f(13.0, false)?, f(12.0, true)?);
    rt.Clear(Some(&rgb(0x202020)));
    rt.DrawText(&utf16(&st.title), &title, &rect(20.0, 6.0, w - 20.0, 40.0), &b(0xFFFFFF)?, D2D1_DRAW_TEXT_OPTIONS_NONE, DWRITE_MEASURING_MODE_NATURAL);
    let where_ = if st.tool == "recorder" {
        match *REC_START.lock().unwrap() {
            Some(t0) => { let s = t0.elapsed().as_secs(); format!("● Recording  {}:{:02}   ·   R stops and saves", s / 60, s % 60) }
            None => "R record   ·   Enter play   ·   Delete remove   ·   F5 refresh".into(),
        }
    } else if st.tool == "registry" { format!("Computer\\{}", st.path.join("\\")) } else { format!("{} items  ·  F5 refresh", st.rows.len()) };
    rt.DrawText(&utf16(&where_), &body, &rect(20.0, 40.0, w - 20.0, 60.0), &b(0xA0A0A0)?, D2D1_DRAW_TEXT_OPTIONS_NONE, DWRITE_MEASURING_MODE_NATURAL);
    rt.FillRectangle(&rect(0.0, HEAD - 1.0, w, HEAD), &b(0x333333)?);
    let mut x = 20.0;
    for (c, cw) in &st.cols {
        rt.DrawText(&utf16(c), &head, &rect(x, 62.0, x + cw - 10.0, HEAD - 2.0), &b(0xCFCFCF)?, D2D1_DRAW_TEXT_OPTIONS_NONE, DWRITE_MEASURING_MODE_NATURAL);
        x += cw;
    }
    rt.PushAxisAlignedClip(&rect(0.0, HEAD, w, h), D2D1_ANTIALIAS_MODE_ALIASED);
    let first = (st.scroll / ROW) as usize;
    for (i, row) in st.rows.iter().enumerate().skip(first).take(((h - HEAD) / ROW) as usize + 2) {
        let y = HEAD + i as f32 * ROW - st.scroll;
        if i == st.sel {
            rt.FillRoundedRectangle(&D2D1_ROUNDED_RECT { rect: rect(6.0, y + 2.0, w - 6.0, y + ROW - 2.0), radiusX: 4.0, radiusY: 4.0 }, &b(0x2D2D2D)?);
            rt.FillRoundedRectangle(&D2D1_ROUNDED_RECT { rect: rect(6.0, y + 8.0, 9.0, y + ROW - 8.0), radiusX: 1.5, radiusY: 1.5 }, &b(0x4CC2FF)?);
        }
        let mut x = 20.0;
        for ((_, cw), cell) in st.cols.iter().zip(row) {
            let col = match cell.as_str() { "Error" | "Critical" => 0xFF99A4, "Warning" => 0xFCE100, _ => 0xFFFFFF };
            rt.DrawText(&utf16(cell), &body, &rect(x, y, x + cw - 10.0, y + ROW), &b(col)?, D2D1_DRAW_TEXT_OPTIONS_CLIP, DWRITE_MEASURING_MODE_NATURAL);
            x += cw;
        }
    }
    rt.PopAxisAlignedClip();
    Ok(())
}

unsafe fn open_row(hwnd: HWND) {
    let show = ST.with(|s| {
        let mut st = s.borrow_mut();
        let Some(row) = st.rows.get(st.sel).cloned() else { return None };
        match st.tool.as_str() {
            "registry" if row[0].ends_with('\\') => { st.path.push(row[0].trim_end_matches('\\').to_string()); load(&mut st); None }
            "registry" => Some((row[0].clone(), format!("{}\n\n{}", row[1], row[2]))),
            "control" => {
                let name = APPLETS.iter().find(|a| a.1 == row[1]).map(|a| a.2).unwrap_or("");
                let _ = std::process::Command::new("control.exe").args(["/name", name]).spawn();
                None
            }
            "recorder" => {
                // Enter plays the recording (again: stops it)
                if !mci("stop play") || !mci("close play") {}
                mci(&format!("open \"{}\" type waveaudio alias play", row[3]));
                mci("play play");
                None
            }
            "charmap" => {
                crate::settings::copy_text(&row[0]);
                Some((format!("{} copied", row[1]), format!("{} is on the clipboard.", row[0])))
            }
            "events" => Some((format!("{} event {}", row[2], row[3]), format!("{}  ·  {}  ·  {} log", row[0], row[1], row[4]))),
            "devices" => Some((row[1].clone(), format!("Class: {}\nStatus: {}\nInstance ID: {}", row[0], row[2], row[3]))),
            _ => Some((row[0].clone(), row[1..].join("\n"))),
        }
    });
    if let Some((t, body)) = show {
        crate::dialog::ask(Some(hwnd), &t, &body, &["Close"], 0);
    }
    let _ = InvalidateRect(Some(hwnd), None, false);
}

unsafe extern "system" fn proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let s = GetDpiForWindow(hwnd).max(96) as f32 / 96.0;
    let mut rc = RECT::default();
    let _ = GetClientRect(hwnd, &mut rc);
    let (w, h) = (rc.right as f32 / s, rc.bottom as f32 / s);
    let redraw = || { let _ = InvalidateRect(Some(hwnd), None, false); };
    let keep_in_view = |st: &mut St| {
        let top = st.sel as f32 * ROW;
        if top < st.scroll { st.scroll = top; }
        if top + ROW > st.scroll + (h - HEAD) { st.scroll = top + ROW - (h - HEAD); }
    };
    match msg {
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let hdc = BeginPaint(hwnd, &mut ps);
            ST.with(|c| {
                let mut st = c.borrow_mut();
                if st.rt.is_none() {
                    if let Ok(f) = D2D1CreateFactory::<ID2D1Factory>(D2D1_FACTORY_TYPE_SINGLE_THREADED, None) {
                        let props = D2D1_RENDER_TARGET_PROPERTIES { pixelFormat: D2D1_PIXEL_FORMAT { format: DXGI_FORMAT_B8G8R8A8_UNORM, alphaMode: D2D1_ALPHA_MODE_IGNORE }, r#type: crate::flyout::rt_type(), ..Default::default() };
                        st.rt = f.CreateDCRenderTarget(&props).ok();
                        if let Some(rt) = &st.rt { crate::flyout::crisp_text(rt); }
                        st.dw = DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED).ok();
                    }
                }
                if let Some(rt) = st.rt.clone() {
                    if rt.BindDC(hdc, &rc).is_ok() {
                        rt.SetDpi(96.0 * s, 96.0 * s);
                        rt.BeginDraw();
                        let _ = draw(&st, w, h);
                        if rt.EndDraw(None, None).is_err() { st.rt = None; }
                    }
                }
            });
            let _ = EndPaint(hwnd, &ps);
            LRESULT(0)
        }
        WM_ERASEBKGND => LRESULT(1),
        WM_TIMER => { redraw(); LRESULT(0) } // the recording clock
        WM_SIZE => { redraw(); LRESULT(0) }
        WM_MOUSEWHEEL => {
            let d = ((wp.0 >> 16) & 0xFFFF) as i16 as f32;
            ST.with(|c| { let mut st = c.borrow_mut(); let max = (st.rows.len() as f32 * ROW - (h - HEAD)).max(0.0); st.scroll = (st.scroll - d / 120.0 * ROW * 3.0).clamp(0.0, max); });
            redraw();
            LRESULT(0)
        }
        WM_LBUTTONDOWN | WM_LBUTTONDBLCLK => {
            let y = ((lp.0 >> 16) & 0xFFFF) as i16 as f32 / s;
            if y > HEAD {
                ST.with(|c| { let mut st = c.borrow_mut(); let i = ((y - HEAD + st.scroll) / ROW) as usize; if i < st.rows.len() { st.sel = i; } });
                redraw();
                if msg == WM_LBUTTONDBLCLK { open_row(hwnd); }
            }
            LRESULT(0)
        }
        WM_KEYDOWN => {
            match wp.0 as u16 {
                0x26 | 0x28 | 0x21 | 0x22 | 0x24 | 0x23 => ST.with(|c| {
                    let mut st = c.borrow_mut();
                    let n = st.rows.len().max(1);
                    let page = ((h - HEAD) / ROW) as usize;
                    st.sel = match wp.0 as u16 { 0x26 => st.sel.saturating_sub(1), 0x28 => (st.sel + 1).min(n - 1), 0x21 => st.sel.saturating_sub(page), 0x22 => (st.sel + page).min(n - 1), 0x24 => 0, _ => n - 1 };
                    keep_in_view(&mut st);
                }),
                0x0D => open_row(hwnd),
                0x08 => ST.with(|c| { let mut st = c.borrow_mut(); if st.tool == "registry" && st.path.pop().is_some() { load(&mut st); } }),
                0x74 => ST.with(|c| load(&mut c.borrow_mut())),
                0x52 if ST.with(|c| c.borrow().tool == "recorder") => {
                    let msg = toggle_record();
                    if REC_START.lock().unwrap().is_some() { SetTimer(Some(hwnd), 1, 500, None); } else { let _ = KillTimer(Some(hwnd), 1); }
                    ST.with(|c| load(&mut c.borrow_mut()));
                    if let Some(m) = msg { crate::dialog::ask(Some(hwnd), "Sound Recorder", &m, &["OK"], 0); }
                }
                0x2E if ST.with(|c| c.borrow().tool == "recorder") => {
                    let file = ST.with(|c| { let st = c.borrow(); st.rows.get(st.sel).map(|r| (r[0].clone(), r[3].clone())) });
                    if let Some((name, path)) = file {
                        if crate::dialog::ask(Some(hwnd), "Delete recording", &format!("{name} will be moved to the Recycle Bin."), &["Delete", "Cancel"], 1) == Some(0) {
                            unsafe {
                                use windows::Win32::UI::Shell::*;
                                let from: Vec<u16> = path.encode_utf16().chain([0, 0]).collect();
                                let mut op = SHFILEOPSTRUCTW { hwnd, wFunc: FO_DELETE, pFrom: windows::core::PCWSTR(from.as_ptr()), fFlags: (FOF_ALLOWUNDO | FOF_NOCONFIRMATION | FOF_SILENT).0 as u16, ..Default::default() };
                                let _ = SHFileOperationW(&mut op);
                            }
                            ST.with(|c| load(&mut c.borrow_mut()));
                        }
                    }
                }
                _ => {}
            }
            redraw();
            LRESULT(0)
        }
        WM_DESTROY => { PostQuitMessage(0); LRESULT(0) }
        _ => DefWindowProcW(hwnd, msg, wp, lp),
    }
}

/// `--tool <name>`: run one tool in this process until its window closes.
pub unsafe fn run_tool(tool: &str) -> windows::core::Result<()> {
    ST.with(|c| { let mut st = c.borrow_mut(); st.tool = tool.into(); load(&mut st); });
    let inst = windows::Win32::System::LibraryLoader::GetModuleHandleW(None)?;
    let wc = WNDCLASSW { style: CS_DBLCLKS, lpfnWndProc: Some(proc), hInstance: inst.into(), lpszClassName: w!("shellbits_tool"), hCursor: LoadCursorW(None, IDC_ARROW)?, ..Default::default() };
    RegisterClassW(&wc);
    let title = ST.with(|c| c.borrow().title.clone());
    let hwnd = CreateWindowExW(WINDOW_EX_STYLE(0), w!("shellbits_tool"), &HSTRING::from(title), WS_OVERLAPPEDWINDOW, CW_USEDEFAULT, CW_USEDEFAULT, 1180, 720, None, None, Some(inst.into()), None)?;
    let dark: i32 = 1;
    let _ = DwmSetWindowAttribute(hwnd, DWMWA_USE_IMMERSIVE_DARK_MODE, &dark as *const _ as *const _, 4);
    crate::flyout::show_painted(hwnd, SW_SHOWNORMAL);
    let mut msg = MSG::default();
    while GetMessageW(&mut msg, None, 0, 0).as_bool() {
        let _ = TranslateMessage(&msg);
        DispatchMessageW(&msg);
    }
    Ok(())
}

/// `--snapshot-tool out.bmp <name>`: the tool's list drawn off-screen (renders only).
pub unsafe fn snapshot(out: &str, tool: &str) -> windows::core::Result<()> {
    let (w, h) = (1180i32, 720i32);
    let f: ID2D1Factory = D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None)?;
    let props = D2D1_RENDER_TARGET_PROPERTIES { pixelFormat: D2D1_PIXEL_FORMAT { format: DXGI_FORMAT_B8G8R8A8_UNORM, alphaMode: D2D1_ALPHA_MODE_IGNORE }, r#type: D2D1_RENDER_TARGET_TYPE_SOFTWARE, ..Default::default() };
    let rt = f.CreateDCRenderTarget(&props)?;
    crate::flyout::crisp_text(&rt);
    let mut st = St { tool: tool.into(), rt: Some(rt.clone()), dw: Some(DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED)?), ..Default::default() };
    if tool == "registry" {
        st.path = vec!["HKEY_CURRENT_USER".into(), "Control Panel".into(), "Desktop".into()];
    }
    load(&mut st);
    let dc = CreateCompatibleDC(None);
    let bi = BITMAPINFO { bmiHeader: BITMAPINFOHEADER { biSize: size_of::<BITMAPINFOHEADER>() as u32, biWidth: w, biHeight: -h, biPlanes: 1, biBitCount: 32, ..Default::default() }, ..Default::default() };
    let mut bits = std::ptr::null_mut();
    let dib = CreateDIBSection(None, &bi, DIB_RGB_COLORS, &mut bits, None, 0)?;
    let old = SelectObject(dc, dib.into());
    rt.BindDC(dc, &RECT { left: 0, top: 0, right: w, bottom: h })?;
    rt.BeginDraw();
    draw(&st, w as f32, h as f32)?;
    rt.EndDraw(None, None)?;
    crate::photos::write_bmp(out, w, h, std::slice::from_raw_parts(bits as *const u8, (w * h * 4) as usize));
    SelectObject(dc, old);
    let _ = DeleteDC(dc);
    let _ = DeleteObject(dib.into());
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn events_and_devices_parse() {
        let xml = "<Events><Event xmlns='x'><System><Provider Name='Disk'/><EventID>7</EventID><Level>2</Level><TimeCreated SystemTime='2026-11-18T10:00:00.1234Z'/></System></Event></Events>";
        assert_eq!(super::parse_events(xml, "System"), vec![vec!["Error", "2026-11-18 10:00:00", "Disk", "7", "System"]]);
        let pnp = "Instance ID:                USB\\VID_1\nDevice Description:         Mouse\nClass Name:                 Mouse\nStatus:                     Started\n\nInstance ID:                PCI\\X\nDevice Description:         GPU\nClass Name:                 Display\nStatus:                     Started\n";
        let d = super::parse_devices(pnp);
        assert_eq!(d[0], vec!["Display", "GPU", "Started", "PCI\\X"]);
        assert_eq!(d[1][1], "Mouse");
    }
}
