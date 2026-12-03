//! Claude Code as a native Rust window (Ctrl+Alt+C / `shellbits --claude`), laid out like the
//! Claude desktop app's Code tab (measured from it at 100%): custom 36px title bar, 266px session
//! sidebar (#1F1F1F) with your real sessions grouped by folder, centered 733px conversation column on
//! #191919, #252525 user bubbles, collapsed grey tool summaries, the #303030 composer with model /
//! effort / permission pickers under it, and the Environment / Context panel on the right.
//! It drives the real Claude Code CLI (`claude -p` stream-json, kept alive per session), including
//! permission prompts (Allow / Deny), stop, resume, and switching model, effort or permission mode.

use std::cell::RefCell;
use std::ffi::c_void;
use std::io::{BufRead, Write};
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering::Relaxed};
use std::sync::Mutex;

use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Direct2D::Common::*;
use windows::Win32::Graphics::Direct2D::*;
use windows::Win32::Graphics::DirectWrite::*;
use windows::Win32::Graphics::Dwm::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::UI::Controls::*;
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::flyout::{glyph, rect, rrect, utf16};
use crate::quick::rgb;

pub static WIN: AtomicIsize = AtomicIsize::new(0);
static EDIT: AtomicIsize = AtomicIsize::new(0);
const WM_CC_DATA: u32 = WM_APP + 100;
const T_ANIM: usize = 7;

// measured from the desktop app (DIPs)
const TOP: f32 = 36.0;
const SIDE_W: f32 = 266.0;
/// Ctrl+= / Ctrl+- / Ctrl+0 zoom, in percent (the app's own zoom steps 50..200).
static ZOOM: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(100);
/// The window's DPI with the zoom applied: everything draws and hit-tests in these units.
/// The message box and terminal box fonts at the window's scale times its zoom (made again on Ctrl+= / -).
unsafe fn refont(main: HWND) {
    static FONTS: std::sync::Mutex<(isize, isize)> = std::sync::Mutex::new((0, 0));
    let s = eff_dpi(main) / 96.0;
    let font = CreateFontW(-(15.0 * s) as i32, 0, 0, 0, 400, 0, 0, 0, DEFAULT_CHARSET, OUT_DEFAULT_PRECIS, CLIP_DEFAULT_PRECIS, CLEARTYPE_QUALITY, 0, w!("Segoe UI Variable Text"));
    let mono = CreateFontW(-(13.0 * s) as i32, 0, 0, 0, 400, 0, 0, 0, DEFAULT_CHARSET, OUT_DEFAULT_PRECIS, CLIP_DEFAULT_PRECIS, CLEARTYPE_QUALITY, 0, w!("Cascadia Mono"));
    SendMessageW(HWND(EDIT.load(Relaxed) as *mut _), WM_SETFONT, Some(WPARAM(font.0 as usize)), Some(LPARAM(1)));
    SendMessageW(HWND(TEDIT.load(Relaxed) as *mut _), WM_SETFONT, Some(WPARAM(mono.0 as usize)), Some(LPARAM(1)));
    let old = std::mem::replace(&mut *FONTS.lock().unwrap(), (font.0 as isize, mono.0 as isize));
    for f in [old.0, old.1].into_iter().filter(|f| *f != 0) {
        let _ = DeleteObject(HGDIOBJ(f as *mut _));
    }
}

unsafe fn eff_dpi(hwnd: HWND) -> f32 {
    GetDpiForWindow(hwnd) as f32 * ZOOM.load(Relaxed) as f32 / 100.0
}
/// The next zoom step up or down (or back to 100).
pub fn zoom_step(now: u32, key: usize) -> u32 {
    const STEPS: [u32; 9] = [50, 67, 75, 80, 90, 100, 110, 125, 150];
    match key {
        0xBB | 0x6B => STEPS.iter().copied().find(|&z| z > now).unwrap_or(200.min(now.max(150) + 25)),
        0xBD | 0x6D => STEPS.iter().rev().copied().find(|&z| z < now).unwrap_or(50),
        _ => 100,
    }
}
/// The session sidebar folded away (the panel button at the top left).
static SIDE_HIDDEN: AtomicBool = AtomicBool::new(false);
fn side() -> f32 {
    if SIDE_HIDDEN.load(Relaxed) { 0.0 } else { SIDE_W }
}
const RIGHT: f32 = 320.0;
const COL: f32 = 733.0;
const COMPOSER_H: f32 = 44.0;
const BOTTOM: f32 = 84.0; // composer + model row
const C_MAIN: u32 = 0x191919;
const C_SIDE: u32 = 0x1F1F1F;
const C_LINE: u32 = 0x303030;
const C_TOPLINE: u32 = 0x353535;
const C_BUBBLE: u32 = 0x252525;
const C_SEL: u32 = 0x404040;
const C_HOVER: u32 = 0x2A2A2A;
const C_DIM: u32 = 0x9B9B9B;
const C_ACCENT: u32 = 0xD97757;
const C_BLUE: u32 = 0x257DE0;

// ======================= model =======================

#[derive(Clone, Debug, PartialEq)]
pub enum Kind {
    User,
    Assistant,
    Tool,
    ToolResult,
    Info,
    Permission, // waiting for Allow / Deny
}

#[derive(Clone, Debug)]
pub struct Entry {
    pub kind: Kind,
    pub text: String,
    pub tool: String,       // tool name for Tool entries
    pub request_id: String, // Permission
    pub input: String,      // Permission: original tool input (JSON)
    pub images: Vec<String>, // User: pictures sent with the message (base64), shown as thumbnails
    pub picks: Vec<String>,  // Permission for AskUserQuestion: answers chosen so far, one per question
    pub time: String,        // when it was written (ISO 8601, UTC), from the session file
}

impl Entry {
    fn new(kind: Kind, text: impl Into<String>) -> Self {
        Entry { kind, text: shown_text(text.into()), tool: String::new(), request_id: String::new(), input: String::new(), images: Vec::new(), picks: Vec::new(), time: String::new() }
    }
}

#[derive(Clone, Debug, Default)]
pub struct SessionInfo {
    pub id: String,
    pub title: String,
    pub cwd: String,
    pub modified: u64,
}

struct Proc {
    stdin: std::process::ChildStdin,
    child: std::process::Child,
}

#[derive(Clone)]
struct Settings {
    folder: String,
    session: Option<String>, // resume this id on the next start
    model: String,           // "" = the CLI's default
    effort: String,
    mode: String,
}

static LOG: Mutex<Vec<Entry>> = Mutex::new(Vec::new());
static LIVE: Mutex<Option<usize>> = Mutex::new(None);
static PROC: Mutex<Option<Proc>> = Mutex::new(None);
static SET: Mutex<Option<Settings>> = Mutex::new(None);
static SESSIONS: Mutex<Vec<SessionInfo>> = Mutex::new(Vec::new());
static MODEL_SHOWN: Mutex<String> = Mutex::new(String::new());
/// The model id that wrote the session's latest reply (for the context report's window).
static MODEL_RAW: Mutex<String> = Mutex::new(String::new());
static CONTEXT: Mutex<Option<f32>> = Mutex::new(None);
static CONTEXT_TOKENS: Mutex<Option<(f64, f64)>> = Mutex::new(None); // tokens in use, window size
static WINDOW: Mutex<Option<f64>> = Mutex::new(None); // the model's context window, once the CLI has reported it
static BUSY: AtomicBool = AtomicBool::new(false);
static BUSY_SINCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0); // tick count when the reply was asked for

/// The status line under a reply being written: "Working... 12s", minutes once past a minute.
pub fn status_line(ms: u64) -> String {
    let s = ms / 1000;
    if s < 60 { format!("Working\u{2026} {s}s") } else { format!("Working\u{2026} {}m {}s", s / 60, s % 60) }
}
/// Characters streamed in the reply being written (text and thinking), for the status line's token count.
static STREAM_CHARS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
static IDLE_SINCE: Mutex<Option<std::time::Instant>> = Mutex::new(None); // when the session last did anything

/// Environment variables that belong to a Claude Code session we were started from: all CLAUDE* and
/// ANTHROPIC* ones, but only when the CLAUDECODE marker says we are inside one (your own settings,
/// such as an API key set for the whole PC, are otherwise left alone).
pub fn inherited_session_vars(names: &[String]) -> Vec<&str> {
    if !names.iter().any(|n| n.eq_ignore_ascii_case("CLAUDECODE")) {
        return Vec::new();
    }
    names.iter().map(String::as_str).filter(|n| { let u = n.to_ascii_uppercase(); u.starts_with("CLAUDE") || u.starts_with("ANTHROPIC") }).collect()
}

/// Is the `claude` tool itself signed in to a Claude account (its own stored sign-in, the one
/// `claude auth login` makes)? Only then can a session run on the user's Claude plan.
/// The Settings pane's lines (label, value) from Claude Code's own settings.json and sign-in file.
/// Secret values are never shown: environment entries are listed by name only.
pub fn settings_lines(settings_json: &str, credentials_json: &str) -> Vec<(String, String)> {
    let v: serde_json::Value = serde_json::from_str(settings_json).unwrap_or_default();
    let s = |x: &serde_json::Value, d: &str| x.as_str().map(String::from).unwrap_or_else(|| d.to_string());
    let env: Vec<String> = v["env"].as_object().map(|m| m.keys().cloned().collect()).unwrap_or_default();
    let allow = v["permissions"]["allow"].as_array().map_or(0, |a| a.len());
    let deny = v["permissions"]["deny"].as_array().map_or(0, |a| a.len());
    vec![
        ("Claude plan".into(), if plan_signed_in(credentials_json) { "Signed in".into() } else { "Not signed in - use Sign in below".into() }),
        ("Default model".into(), s(&v["model"], "Claude Code's default")),
        ("Default permission mode".into(), match v["permissions"]["defaultMode"].as_str().unwrap_or("") {
            "acceptEdits" => "Accept edits", "plan" => "Plan mode", "bypassPermissions" => "Bypass permissions", _ => "Ask permissions" }.into()),
        ("Allowed / denied rules".into(), format!("{allow} / {deny}")),
        ("Environment overrides".into(), if env.is_empty() { "None".into() } else { env.join(", ") }),
        ("Output style".into(), s(&v["outputStyle"], "Default")),
    ]
}

pub fn plan_signed_in(credentials_json: &str) -> bool {
    serde_json::from_str::<serde_json::Value>(credentials_json).ok().is_some_and(|v| v["claudeAiOauth"]["accessToken"].as_str().is_some_and(|t| !t.is_empty()))
}

/// Whether to stop the CLI helper: only one that exists, is not working, and has been idle past the limit.
pub fn release_helper(busy: bool, has_helper: bool, idle_secs: u64, limit_secs: u64) -> bool {
    has_helper && !busy && idle_secs >= limit_secs
}

/// Idle time after which the helper is let go: 10 minutes (SHELLBITS_CLAUDE_IDLE_SECS overrides, for tests).
fn idle_limit() -> u64 {
    std::env::var("SHELLBITS_CLAUDE_IDLE_SECS").ok().and_then(|v| v.parse().ok()).unwrap_or(600)
}
static TODOS: Mutex<Vec<(String, String)>> = Mutex::new(Vec::new());
/// Messages typed with Ctrl+Enter while a reply was being written: sent, in order, once it ends.
static QUEUE: Mutex<Vec<String>> = Mutex::new(Vec::new());
/// What this window's turns in the open session would cost at API rates (the CLI reports it per turn).
static COST: Mutex<f64> = Mutex::new(0.0);
/// A session list read in the background, waiting to be shown.
static SCANNED: Mutex<Option<Vec<SessionInfo>>> = Mutex::new(None);
/// Unsent text per session, kept while you look at other sessions.
static DRAFTS: Mutex<std::collections::BTreeMap<String, String>> = Mutex::new(std::collections::BTreeMap::new());

/// Height of the task card pinned above the message box: none once every task is done.
pub fn task_card_h(todos: &[(String, String)]) -> f32 {
    if todos.is_empty() || todos.iter().all(|t| t.1 == "completed") { 0.0 } else { 40.0 + todos.len().min(8) as f32 * 28.0 }
}

/// Tokens left before Claude Code compacts on its own (it keeps a buffer of ~3.3% of the window).
pub fn until_compact(used: f64, window: f64) -> f64 {
    (window * (1.0 - 0.033) - used).max(0.0)
}

/// Remote Control for the helper this window runs (the switch in the right panel).
static REMOTE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
/// The CLI's own /context report: (session id, rows (category, tokens), in use, window).
static REPORT: Mutex<Option<(String, Vec<(String, f64)>, f64, f64)>> = Mutex::new(None);
/// The session whose report was last asked for ("" after a turn ends, so it is asked again).
static REPORT_ASKED: Mutex<String> = Mutex::new(String::new());
/// "Max", "Pro", ... from `claude auth status`, when the tool is signed in.
static PLAN_LABEL: Mutex<Option<String>> = Mutex::new(None);

/// A token count as the CLI writes it: "382", "10.6k", "1.2M", "< 20" (read as 20).
pub fn parse_tokens(t: &str) -> Option<f64> {
    let t = t.trim().trim_start_matches(['<', '~', ' ']).trim();
    let (num, mul) = match t.chars().last()? {
        'k' | 'K' => (&t[..t.len() - 1], 1e3),
        'm' | 'M' => (&t[..t.len() - 1], 1e6),
        _ => (t, 1.0),
    };
    num.trim().replace(',', "").parse::<f64>().ok().map(|n| n * mul)
}

/// The CLI's /context markdown -> (rows, tokens in use, window).
pub fn context_report(md: &str) -> Option<(Vec<(String, f64)>, f64, f64)> {
    let tl = md.lines().find(|l| l.contains("**Tokens:**"))?;
    let tl = tl.split("**Tokens:**").nth(1)?;
    let mut it = tl.split('/');
    let used = parse_tokens(it.next()?)?;
    let window = parse_tokens(it.next()?.split('(').next()?)?;
    let mut rows = Vec::new();
    let mut inside = false;
    for l in md.lines() {
        if l.starts_with("###") {
            inside = l.contains("by category");
            continue;
        }
        if !inside || !l.starts_with('|') {
            continue;
        }
        let f: Vec<&str> = l.split('|').map(str::trim).collect();
        if f.len() < 3 || f[1] == "Category" || f[1].starts_with("--") {
            continue;
        }
        if let Some(n) = parse_tokens(f[2]) {
            rows.push((f[1].to_string(), n));
        }
    }
    (!rows.is_empty()).then_some((rows, used, window))
}

/// A row's colour in the panel and the bar, after the app's.
pub fn report_colour(name: &str) -> u32 {
    // sampled from the app (2026-11-18)
    match name {
        "Messages" => 0x338CED,
        "System tools" => 0xE76624,
        "MCP tools" => 0x00A888,
        "System prompt" => 0xD28E05,
        "Free space" => 0x2B2B2B,
        n if n == "Autocompact buffer" || n.contains("deferred") => 0x5E5E5E,
        _ => 0x959595,
    }
}

/// The app's order for the Context rows and the block each sits in (0 what is in use, 1 buffer and free
/// space, 2 deferred tools, which take no room until used).
pub fn report_rank(name: &str) -> (u8, usize) {
    const ORDER: [&str; 9] = ["Messages", "System tools", "MCP tools", "System prompt", "Skills", "MCP server instructions", "Memory files", "Autocompact buffer", "Free space"];
    let i = ORDER.iter().position(|o| *o == name).unwrap_or(6);
    if name.contains("deferred") { (2, if name.starts_with("MCP") { 0 } else { 1 }) } else if i >= 7 { (1, i) } else { (0, i) }
}

/// Ask the CLI for its own context report of a session, in the background. `/context` is a local
/// command: no model call; --no-session-persistence keeps the session file untouched.
fn fetch_report(id: &str, folder: &str) {
    {
        let mut asked = REPORT_ASKED.lock().unwrap();
        if *asked == id {
            return;
        }
        *asked = id.to_string();
    }
    let (id, folder) = (id.to_string(), folder.to_string());
    std::thread::spawn(move || {
        use std::os::windows::process::CommandExt;
        let mut args: Vec<String> = ["-p", "/context", "--resume", &id, "--no-session-persistence", "--output-format", "json"].iter().map(|x| x.to_string()).collect();
        // the session's own model, so the report uses its window (not the CLI's default model's)
        let model = Some(settings().model).filter(|m| !m.is_empty()).unwrap_or_else(|| MODEL_RAW.lock().unwrap().clone());
        if !model.is_empty() {
            args.extend(["--model".into(), model]);
        }
        let mut cmd = cli(&mut args);
        let Ok(out) = cmd.args(&args).current_dir(&folder).stdin(std::process::Stdio::null()).stderr(std::process::Stdio::null()).creation_flags(0x0800_0000).output() else { return };
        let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap_or_default();
        if let Some((rows, used, window)) = context_report(v["result"].as_str().unwrap_or("")) {
            *REPORT.lock().unwrap() = Some((id, rows, used, window));
            notify();
        }
    });
}

/// "Max" / "Pro" / ... from `claude auth status` when the tool is signed in, read once in the background.
fn fetch_plan() {
    std::thread::spawn(|| {
        use std::os::windows::process::CommandExt;
        let mut args = vec!["auth".to_string(), "status".into(), "--json".into()];
        let mut cmd = cli(&mut args);
        let Ok(out) = cmd.args(&args).stdin(std::process::Stdio::null()).stderr(std::process::Stdio::null()).creation_flags(0x0800_0000).output() else { return };
        if let Some(p) = plan_label(&String::from_utf8_lossy(&out.stdout)) {
            *PLAN_LABEL.lock().unwrap() = Some(p);
            notify();
        }
    });
}

/// The plan word for the footer from `claude auth status --json`: None when not signed in.
pub fn plan_label(json: &str) -> Option<String> {
    let v: serde_json::Value = serde_json::from_str(json).ok()?;
    if v["loggedIn"] != true {
        return None;
    }
    let sub = ["subscriptionType", "subscription", "plan"].iter().find_map(|k| v[*k].as_str()).unwrap_or("");
    let mut c = sub.chars();
    Some(match c.next() {
        Some(f) => f.to_uppercase().collect::<String>() + c.as_str(),
        None => "Signed in".into(),
    })
}

/// `claude mcp list` for a folder: (folder, [(name, status)]), read in the background.
static MCP_LIVE: Mutex<Option<(String, Vec<(String, String)>)>> = Mutex::new(None);
static MCP_ASKED: Mutex<String> = Mutex::new(String::new());

/// Lines of `claude mcp list` ("name: target - \u{2713} Connected") -> (name, short status).
pub fn mcp_status(text: &str) -> Vec<(String, String)> {
    text.lines().filter_map(|l| {
        let (name, rest) = l.split_once(": ")?;
        let status = rest.rsplit(" - ").next()?;
        let st = if status.contains("Connected") { "Connected" } else if status.contains("auth") { "Needs sign-in" } else if status.contains("Failed") { "Failed" } else { return None };
        Some((name.trim().to_string(), st.to_string()))
    }).collect()
}

/// How many connectors need you to reconnect (sign in again, or failed).
pub fn to_reconnect(list: &[(String, String)]) -> usize {
    list.iter().filter(|x| x.1 != "Connected").count()
}

fn fetch_mcp(folder: &str) {
    {
        let mut a = MCP_ASKED.lock().unwrap();
        if *a == folder { return; }
        *a = folder.to_string();
    }
    let folder = folder.to_string();
    std::thread::spawn(move || {
        use std::os::windows::process::CommandExt;
        let mut args = vec!["mcp".to_string(), "list".into()];
        let mut cmd = cli(&mut args);
        let Ok(out) = cmd.args(&args).current_dir(&folder).stdin(std::process::Stdio::null()).stderr(std::process::Stdio::null()).creation_flags(0x0800_0000).output() else { return };
        *MCP_LIVE.lock().unwrap() = Some((folder, mcp_status(&String::from_utf8_lossy(&out.stdout))));
        notify();
    });
}

/// Open pull request number per session folder (0 = none / not a repository), filled in the background.
static PRS: Mutex<Option<std::collections::HashMap<String, u32>>> = Mutex::new(None);

/// `gh pr view --json number,state` output -> the number when the PR is open.
pub fn open_pr(json: &str) -> Option<u32> {
    let v: serde_json::Value = serde_json::from_str(json).ok()?;
    (v["state"] == "OPEN").then(|| v["number"].as_u64()).flatten().map(|n| n as u32)
}

/// Look up each folder once. ponytail: one `gh` call per git folder, once per window run.
fn fetch_prs(folders: Vec<String>) {
    {
        let mut m = PRS.lock().unwrap();
        if m.is_some() { return; }
        *m = Some(Default::default());
    }
    std::thread::spawn(move || {
        use std::os::windows::process::CommandExt;
        let run = |f: &str, exe: &str, a: &[&str]| std::process::Command::new(exe).args(a).current_dir(f).stdin(std::process::Stdio::null()).stderr(std::process::Stdio::null()).creation_flags(0x0800_0000).output().ok().filter(|o| o.status.success()).map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string());
        for f in folders {
            let n = run(&f, "git", &["branch", "--show-current"]).filter(|b| !b.is_empty() && b != "main" && b != "master")
                .and_then(|b| run(&f, "gh", &["pr", "view", &b, "--json", "number,state"]))
                .and_then(|j| open_pr(&j)).unwrap_or(0);
            if n > 0 {
                PRS.lock().unwrap().get_or_insert_with(Default::default).insert(f, n);
                notify();
            }
        }
    });
}

fn settings() -> Settings {
    SET.lock().unwrap().clone().unwrap_or_else(|| Settings {
        folder: std::env::var("USERPROFILE").unwrap_or_else(|_| "C:\\".into()),
        session: None,
        model: String::new(),
        effort: "medium".into(),
        mode: "default".into(),
    })
}

fn set_settings(f: impl FnOnce(&mut Settings)) {
    let mut s = settings();
    f(&mut s);
    *SET.lock().unwrap() = Some(s);
}

fn claude_exe() -> String {
    let local = format!("{}\\.local\\bin\\claude.exe", std::env::var("USERPROFILE").unwrap_or_default());
    if std::path::Path::new(&local).exists() { local } else { "claude.exe".into() }
}

fn notify() {
    unsafe {
        let _ = PostMessageW(Some(HWND(WIN.load(Relaxed) as *mut c_void)), WM_CC_DATA, WPARAM(0), LPARAM(0));
    }
}

/// One tool call as the app summarises it ("ran a command", "read a file", ...).
/// Percent of the context window one request filled, from its usage block.
/// ponytail: until the CLI has reported the real window, it is guessed - 1M for "[1m]" models or
/// when more than 200k is already in use, else 200k; a 1M session under 200k reads too high until then.
#[cfg(test)]
pub fn context_percent(usage: &serde_json::Value, model: &str, known_window: Option<f64>) -> Option<f32> {
    context_tokens(usage, model, known_window).map(|(used, window)| (used / window * 100.0).min(100.0) as f32)
}

/// (tokens in use, window size) for one request's usage block - see `context_percent` for the window guess.
pub fn context_tokens(usage: &serde_json::Value, model: &str, known_window: Option<f64>) -> Option<(f64, f64)> {
    let used: f64 = ["input_tokens", "cache_creation_input_tokens", "cache_read_input_tokens", "output_tokens"].iter().filter_map(|k| usage[*k].as_f64()).sum();
    if used <= 0.0 {
        return None;
    }
    Some((used, known_window.unwrap_or(if model.contains("[1m]") || used > 200_000.0 { 1_000_000.0 } else { 200_000.0 })))
}

/// Which docked pane is open in place of the right-hand panel.
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Pane {
    Files,
    Diff,
    Terminal,
    Preview,
    Settings,
}
/// A docked pane takes half the window, as in the app; its expand button gives it everything right of
/// the sidebar.
static PANE_FULL: AtomicBool = AtomicBool::new(false);
fn pane_target(cw: f32) -> f32 {
    if PANE_FULL.load(Relaxed) { (cw - side() - 1.0).max(300.0) } else { (cw * 0.5).round().max(300.0) }
}
fn pane_w(cw: f32) -> f32 {
    let w = pane_target(cw);
    // a pane that just opened slides in from the right edge (ease-out over PANE_MS)
    let from = RIGHT.min(w);
    from + (w - from) * pane_ease(PANE_T0.lock().unwrap().map_or(1.0, |t0| t0.elapsed().as_millis() as f32 / PANE_MS))
}
/// When the open pane started sliding in, and how long the slide takes.
static PANE_T0: Mutex<Option<std::time::Instant>> = Mutex::new(None);
const PANE_MS: f32 = 180.0;
const T_PANE: usize = 0x5041;
/// Cubic ease-out, clamped: 0 -> 0, 1 -> 1.
pub fn pane_ease(t: f32) -> f32 {
    let t = t.clamp(0.0, 1.0);
    1.0 - (1.0 - t).powi(3)
}
const T_GLIDE: usize = 0x6C3;

/// Terminal pane: a real cmd.exe on a pseudo console (crate::term), started in the session folder
/// the first time the pane is used, and the folder it was started in.
static CONSOLE: Mutex<Option<crate::term::Console>> = Mutex::new(None);
static TERM_DIR: Mutex<String> = Mutex::new(String::new());
static TEDIT: AtomicIsize = AtomicIsize::new(0);
/// Find in page (Ctrl+F): its text box, the query, which match is current, and a jump waiting to happen.
static FEDIT: AtomicIsize = AtomicIsize::new(0);
static FIND_PROC: AtomicIsize = AtomicIsize::new(0);
static FIND: Mutex<Option<(String, usize, bool)>> = Mutex::new(None); // (query, current match, jump pending)

/// Which laid-out items hold `q` (case-insensitive): your messages, replies and step labels.
pub fn find_hits(texts: &[String], q: &str) -> Vec<usize> {
    let q = q.to_lowercase();
    if q.is_empty() {
        return Vec::new();
    }
    texts.iter().enumerate().filter(|(_, t)| t.to_lowercase().contains(&q)).map(|(i, _)| i).collect()
}

unsafe extern "system" fn find_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let main = GetParent(hwnd).unwrap_or_default();
    match msg {
        WM_KEYDOWN if wp.0 == 0x0D => {
            let back = GetKeyState(VK_SHIFT.0 as i32) < 0;
            if let Some(f) = FIND.lock().unwrap().as_mut() {
                f.1 = if back { f.1.wrapping_sub(1) } else { f.1 + 1 };
                f.2 = true;
            }
            let _ = InvalidateRect(Some(main), None, false);
            return LRESULT(0);
        }
        WM_KEYDOWN if wp.0 == 0x1B => {
            close_find(main);
            return LRESULT(0);
        }
        WM_CHAR if wp.0 == 13 || wp.0 == 27 => return LRESULT(0),
        _ => {}
    }
    let prev: WNDPROC = std::mem::transmute(FIND_PROC.load(Relaxed));
    let r = CallWindowProcW(prev, hwnd, msg, wp, lp);
    if msg == WM_CHAR || (msg == WM_KEYDOWN && matches!(wp.0, 0x08 | 0x2E)) {
        // the query changed: first match again
        let mut buf = [0u16; 256];
        let n = GetWindowTextW(hwnd, &mut buf) as usize;
        let q = String::from_utf16_lossy(&buf[..n]);
        *FIND.lock().unwrap() = Some((q, 0, true));
        let _ = InvalidateRect(Some(main), None, false);
    }
    r
}

unsafe fn open_find(main: HWND) {
    let mut f = HWND(FEDIT.load(Relaxed) as *mut c_void);
    if f.is_invalid() {
        let inst = windows::Win32::System::LibraryLoader::GetModuleHandleW(None).map(|m| HINSTANCE(m.0)).ok();
        f = CreateWindowExW(WINDOW_EX_STYLE(0), w!("EDIT"), w!(""), WS_CHILD | WINDOW_STYLE(ES_AUTOHSCROLL as u32), 0, 0, 10, 10, Some(main), None, inst, None).unwrap_or_default();
        let s = eff_dpi(main) / 96.0;
        let font = CreateFontW(-(14.0 * s) as i32, 0, 0, 0, 400, 0, 0, 0, DEFAULT_CHARSET, OUT_DEFAULT_PRECIS, CLIP_DEFAULT_PRECIS, CLEARTYPE_QUALITY, 0, w!("Segoe UI Variable Text"));
        SendMessageW(f, WM_SETFONT, Some(WPARAM(font.0 as usize)), Some(LPARAM(1)));
        FIND_PROC.store(SetWindowLongPtrW(f, GWLP_WNDPROC, find_proc as *const () as usize as isize), Relaxed);
        FEDIT.store(f.0 as isize, Relaxed);
    }
    let q = FIND.lock().unwrap().as_ref().map(|x| x.0.clone()).unwrap_or_default();
    *FIND.lock().unwrap() = Some((q, 0, true));
    let _ = ShowWindow(f, SW_SHOW);
    let _ = SetFocus(Some(f));
    SendMessageW(f, 0x00B1, Some(WPARAM(0)), Some(LPARAM(-1))); // select what was typed before
    let _ = InvalidateRect(Some(main), None, false);
}

unsafe fn close_find(main: HWND) {
    *FIND.lock().unwrap() = None;
    let _ = ShowWindow(HWND(FEDIT.load(Relaxed) as *mut c_void), SW_HIDE);
    let _ = SetFocus(Some(HWND(EDIT.load(Relaxed) as *mut c_void)));
    let _ = InvalidateRect(Some(main), None, false);
}

/// Where `q` occurs in `text` (case-insensitive), as UTF-16 (start, length) ranges for DirectWrite.
pub fn match_ranges(text: &str, q: &str) -> Vec<(u32, u32)> {
    let ql: Vec<char> = q.to_lowercase().chars().collect();
    if ql.is_empty() {
        return Vec::new();
    }
    let chars: Vec<(char, u32)> = text.chars().scan(0u32, |at, c| { let p = *at; *at += c.len_utf16() as u32; Some((c.to_lowercase().next().unwrap_or(c), p)) }).collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i + ql.len() <= chars.len() {
        if chars[i..i + ql.len()].iter().zip(&ql).all(|(a, b)| a.0 == *b) {
            let end = chars.get(i + ql.len()).map_or_else(|| chars[i + ql.len() - 1].1 + chars[i + ql.len() - 1].0.len_utf16() as u32, |c| c.1);
            out.push((chars[i].1, end - chars[i].1));
            i += ql.len();
        } else {
            i += 1;
        }
    }
    out
}

/// How far a top-level bullet's text sits in from the reply's edge (measured in the app: 33 px).
const BULLET_IN: f32 = 33.0;

/// Markdown split into runs of plain text and top-level bullet items (each item: its text without the
/// "- " marker, with any indented lines under it). Blank lines between items are dropped.
pub fn bullet_blocks(md: &str) -> Vec<(bool, String)> {
    let mut out: Vec<(bool, String)> = Vec::new();
    let mut in_item = false;
    for line in md.lines() {
        let item = line.strip_prefix("- ").or_else(|| line.strip_prefix("* "));
        if let Some(rest) = item {
            out.push((true, rest.to_string()));
            in_item = true;
        } else if in_item && (line.starts_with("  ") || line.starts_with('\t')) {
            let last = out.last_mut().unwrap();
            last.1.push('\n');
            last.1.push_str(line);
        } else if in_item && line.trim().is_empty() {
            // a blank line inside a list: wait for what follows
        } else {
            in_item = false;
            match out.last_mut() {
                Some((false, s)) => {
                    s.push('\n');
                    s.push_str(line);
                }
                _ => out.push((false, line.to_string())),
            }
        }
    }
    // plain runs keep no blank edges (the gap after a block does that)
    for b in out.iter_mut().filter(|b| !b.0) {
        b.1 = b.1.trim_matches('\n').to_string();
    }
    out.retain(|b| b.0 || !b.1.trim().is_empty());
    out
}

/// Text longer than SHOWN_MAX characters is cut for display: laying out megabytes of one message in
/// DirectWrite takes minutes (a pasted log, a tool's huge output) and froze the window.
const SHOWN_MAX: usize = 60_000;
pub fn shown_text(s: String) -> String {
    match s.char_indices().nth(SHOWN_MAX) {
        Some((cut, _)) => format!("{}\n\n\u{2026} ({} more characters not shown)", &s[..cut], s[cut..].chars().count()),
        None => s,
    }
}

/// The text an item can be found by.
fn item_text(it: &Item) -> String {
    match it {
        Item::User(_, s, _) | Item::Text(_, s) => s.clone(),
        Item::Group { label, .. } => label.clone(),
        _ => String::new(),
    }
}
/// The size the Terminal pane holds (columns, rows), kept up to date while it is drawn.
static TERM_SIZE: Mutex<(usize, usize)> = Mutex::new((62, 30));
/// Preview pane: local servers that are listening, as (port, program).
static SERVERS: Mutex<Vec<(u16, String)>> = Mutex::new(Vec::new());

/// The git branch `dir` (or a folder above it) is on; a worktree's `.git` file is followed.
pub fn git_branch(dir: &str) -> Option<String> {
    let mut d = std::path::Path::new(dir);
    loop {
        let g = d.join(".git");
        let gitdir = if g.is_dir() {
            g
        } else if let Ok(t) = std::fs::read_to_string(&g) {
            let p = std::path::PathBuf::from(t.trim().strip_prefix("gitdir:")?.trim());
            if p.is_absolute() { p } else { d.join(p) }
        } else {
            d = d.parent()?;
            continue;
        };
        let head = std::fs::read_to_string(gitdir.join("HEAD")).ok()?;
        let head = head.trim();
        return Some(match head.strip_prefix("ref: refs/heads/") {
            Some(b) => b.to_string(),
            None => head.chars().take(7).collect(), // detached: the commit
        });
    }
}

/// Send keys to the console, starting it first if it is not running.
fn term_send(keys: &str) {
    let mut c = CONSOLE.lock().unwrap();
    if !c.as_ref().is_some_and(|c| c.alive()) {
        let dir = TERM_DIR.lock().unwrap().clone();
        // as wide as the pane holds at 13 px Cascadia Mono (~7.9 px a character)
        let (cols, rows) = *TERM_SIZE.lock().unwrap();
        *c = crate::term::start(&dir, cols, rows, notify).ok();
    }
    if let Some(c) = c.as_ref() {
        c.write(keys);
    }
}

/// When the window is not in front, flash its taskbar button until it is (a reply finished, or a
/// question / permission waits), as the app's notification does.
/// Also a Windows notification: a tray-icon balloon, which Windows shows as a toast (no AppUserModelID
/// needed); the icon is removed again after 10 s. Quiet hours / do not disturb are respected.
/// In shell mode our own tray host shows the balloon as one of our banners.
fn attention(what: &str) {
    unsafe {
        let h = HWND(WIN.load(Relaxed) as *mut c_void);
        if !h.is_invalid() && GetForegroundWindow() != h {
            let fi = FLASHWINFO { cbSize: std::mem::size_of::<FLASHWINFO>() as u32, hwnd: h, dwFlags: FLASHW_TRAY | FLASHW_TIMERNOFG, uCount: 0, dwTimeout: 0 };
            let _ = FlashWindowEx(&fi);
            if std::env::var_os("SHELLBITS_SNAPSHOT").is_none() {
                balloon(h, what);
            }
        }
    }
}

unsafe fn balloon(h: HWND, what: &str) {
    use windows::Win32::UI::Shell::*;
    let put = |dst: &mut [u16], t: &str| { let n = dst.len() - 1; for (d, c) in dst.iter_mut().zip(t.encode_utf16().take(n).chain([0])) { *d = c; } };
    let mut nid = NOTIFYICONDATAW { cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32, hWnd: h, uID: 0xC1A, uFlags: NIF_ICON | NIF_TIP | NIF_INFO, dwInfoFlags: NIIF_INFO | NIIF_RESPECT_QUIET_TIME, ..Default::default() };
    nid.hIcon = LoadIconW(None, IDI_APPLICATION).unwrap_or_default();
    put(&mut nid.szTip, "Claude Code");
    put(&mut nid.szInfoTitle, "Claude Code");
    put(&mut nid.szInfo, what);
    let _ = Shell_NotifyIconW(NIM_DELETE, &nid);
    let _ = Shell_NotifyIconW(NIM_ADD, &nid);
    let hv = h.0 as isize;
    std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_secs(10));
        let nid = NOTIFYICONDATAW { cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32, hWnd: HWND(hv as *mut c_void), uID: 0xC1A, ..Default::default() };
        let _ = Shell_NotifyIconW(NIM_DELETE, &nid);
    });
}

fn term_runs() -> Vec<Vec<(String, u8)>> {
    CONSOLE.lock().unwrap().as_ref().map(|c| c.screen.lock().unwrap().runs()).unwrap_or_default()
}

unsafe extern "system" fn term_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    // Up / Down in an empty box: the console's own command history
    if msg == WM_KEYDOWN && (wp.0 == VK_UP.0 as usize || wp.0 == VK_DOWN.0 as usize) && GetWindowTextLengthW(hwnd) == 0 {
        term_send(if wp.0 == VK_UP.0 as usize { "\x1b[A" } else { "\x1b[B" });
        return LRESULT(0);
    }
    if msg == WM_KEYDOWN && wp.0 == VK_RETURN.0 as usize {
        let cmd = edit_text(hwnd);
        let _ = SetWindowTextW(hwnd, w!(""));
        {
            UI.with(|u| if let Ok(mut u) = u.try_borrow_mut() { u.pane_scroll = f32::MAX; });
        }
        term_send(&format!("{cmd}\r")); // an empty line too, like pressing Enter in a console
        return LRESULT(0);
    }
    if msg == WM_KEYDOWN && wp.0 == 'C' as usize && GetKeyState(VK_CONTROL.0 as i32) < 0 && SendMessageW(hwnd, EM_GETSEL, None, None).0 & 0xFFFF == (SendMessageW(hwnd, EM_GETSEL, None, None).0 >> 16) & 0xFFFF {
        term_send("\x03"); // Ctrl+C with nothing selected stops the running program
        return LRESULT(0);
    }
    if msg == WM_CHAR && wp.0 == 13 {
        return LRESULT(0);
    }
    let prev: WNDPROC = std::mem::transmute(TERM_PROC.load(Relaxed));
    CallWindowProcW(prev, hwnd, msg, wp, lp)
}
static TERM_PROC: AtomicIsize = AtomicIsize::new(0);

/// Listening TCP ports from `netstat -ano -p tcp` that a browser could open (1024 and up), with the
/// process id, each port once.
pub fn listening(netstat: &str) -> Vec<(u16, u32)> {
    let mut v: Vec<(u16, u32)> = Vec::new();
    for l in netstat.lines() {
        let f: Vec<&str> = l.split_whitespace().collect();
        if f.len() == 5 && f[0] == "TCP" && f[3] == "LISTENING" {
            let (addr, pid) = (f[1], f[4].parse().unwrap_or(0));
            let local = addr.starts_with("127.0.0.1:") || addr.starts_with("0.0.0.0:") || addr.starts_with("[::1]:") || addr.starts_with("[::]:");
            if let Some(port) = addr.rsplit(':').next().and_then(|p| p.parse::<u16>().ok()) {
                if local && port >= 1024 && !v.iter().any(|x| x.0 == port) {
                    v.push((port, pid));
                }
            }
        }
    }
    v.sort();
    v
}

/// The Preview pane lists local servers only after "Detect dev server" (the app opens on an empty page).
static DETECTED: AtomicBool = AtomicBool::new(false);

fn load_servers() {
    *SERVERS.lock().unwrap() = Vec::new();
    std::thread::spawn(|| {
        use std::os::windows::process::CommandExt;
        let out = std::process::Command::new("netstat").args(["-ano", "-p", "tcp"]).creation_flags(0x0800_0000).output();
        let ports = listening(&out.map(|o| String::from_utf8_lossy(&o.stdout).to_string()).unwrap_or_default());
        let names = std::process::Command::new("tasklist").args(["/fo", "csv", "/nh"]).creation_flags(0x0800_0000).output().map(|o| String::from_utf8_lossy(&o.stdout).to_string()).unwrap_or_default();
        let name_of = |pid: u32| names.lines().find_map(|l| {
            let f: Vec<&str> = l.split("\",\"").collect();
            (f.get(1).map(|x| x.trim_matches('"')) == Some(&pid.to_string())).then(|| f[0].trim_matches('"').to_string())
        }).unwrap_or_default();
        // Windows' own listeners (RPC, printing, sign-in) are not something to preview
        const SYSTEM: [&str; 7] = ["", "System", "svchost.exe", "lsass.exe", "wininit.exe", "services.exe", "spoolsv.exe"];
        *SERVERS.lock().unwrap() = ports.into_iter().filter(|(p, _)| *p < 49152).map(|(p, pid)| (p, name_of(pid))).filter(|(_, n)| !SYSTEM.contains(&n.as_str())).collect();
        notify();
    });
}

/// The lines of the Diff pane (git's output), or why there are none.
static DIFF: Mutex<Vec<String>> = Mutex::new(Vec::new());
/// The Changes pane as the app shows it: one row per changed file (path, added, removed, new file),
/// the repository folder and branch, and which rows are opened into their diff.
static DIFF_FILES: Mutex<Vec<(String, usize, usize, bool)>> = Mutex::new(Vec::new());
static DIFF_REPO: Mutex<(String, String)> = Mutex::new((String::new(), String::new()));
static DIFF_BASE: Mutex<String> = Mutex::new(String::new());
static DIFF_OPEN: Mutex<Option<(usize, Vec<String>)>> = Mutex::new(None);

/// The commit the app measures a session's changes from: the last one made before the session began
/// (else the repository's first commit).
fn diff_base(folder: &str, since: Option<u64>) -> String {
    use std::os::windows::process::CommandExt;
    let out = |args: &[&str]| std::process::Command::new("git").arg("-C").arg(folder).args(args).creation_flags(0x0800_0000).output().ok().filter(|o| o.status.success()).map(|o| String::from_utf8_lossy(&o.stdout).into_owned());
    since.and_then(|s| out(&["rev-list", "-1", &format!("--before={s}"), "HEAD"])).map(|b| b.trim().to_string()).filter(|b| !b.is_empty())
        .or_else(|| out(&["rev-list", "--max-parents=0", "HEAD"]).and_then(|b| b.lines().next().map(str::to_string)))
        .unwrap_or_else(|| "HEAD".into())
}

fn session_start(id: &str) -> Option<u64> {
    session_file(id).and_then(|f| std::fs::metadata(f).ok()?.created().ok()).and_then(|c| c.duration_since(std::time::UNIX_EPOCH).ok()).map(|d| d.as_secs())
}

/// The right panel's Changes total for a session whose shell worked in a git repository: lines added
/// and removed there since the session began (tracked files plus new ones), counted in the background
/// at most once a minute. None until counted, or when the session has no repository.
fn git_changes(id: &str) -> Option<(usize, usize)> {
    static C: Mutex<Option<std::collections::HashMap<String, (std::time::Instant, Option<(usize, usize)>)>>> = Mutex::new(None);
    let repo = APP_GIT.lock().unwrap().as_ref().and_then(|m| m.get(id).cloned())?;
    let mut c = C.lock().unwrap();
    let m = c.get_or_insert_with(Default::default);
    let stale = m.get(id).is_none_or(|e| e.0.elapsed().as_secs() >= 60);
    let now = m.get(id).and_then(|e| e.1);
    if stale {
        m.insert(id.to_string(), (std::time::Instant::now(), now));
        let key = id.to_string();
        let (id, since) = (id.to_string(), session_start(id));
        drop(c);
        let job = std::thread::spawn(move || {
            use std::os::windows::process::CommandExt;
            let base = diff_base(&repo, since);
            let out = |args: &[&str]| std::process::Command::new("git").arg("-C").arg(&repo).args(args).creation_flags(0x0800_0000).output().ok().filter(|o| o.status.success()).map(|o| String::from_utf8_lossy(&o.stdout).into_owned());
            let Some(ns) = out(&["diff", "-M", &base, "--numstat"]) else { return };
            let (mut a, mut d) = numstat(&ns).iter().fold((0, 0), |s, f| (s.0 + f.1, s.1 + f.2));
            for f in out(&["ls-files", "--others", "--exclude-standard"]).unwrap_or_default().lines().take(500) {
                a += std::fs::read_to_string(std::path::Path::new(&repo).join(f)).map_or(0, |s| s.lines().count());
            }
            let _ = &mut d;
            C.lock().unwrap().get_or_insert_with(Default::default).insert(id, (std::time::Instant::now(), Some((a, d))));
            notify();
        });
        if std::env::var_os("SHELLBITS_SNAPSHOT").is_some() {
            // a render waits for the count, so the picture has it
            let _ = job.join();
            return C.lock().unwrap().as_ref().and_then(|m| m.get(&key).and_then(|e| e.1));
        }
    }
    now
}

/// `git diff --numstat` lines -> (path, added, removed); binary files ("-") count as 0.
pub fn numstat(text: &str) -> Vec<(String, usize, usize)> {
    text.lines().filter_map(|l| {
        let mut p = l.splitn(3, '\t');
        let a = p.next()?.parse().unwrap_or(0);
        let d = p.next()?.parse().unwrap_or(0);
        Some((renamed_to(p.next()?), a, d))
    }).collect()
}

/// A numstat path after a rename, as the app lists it: "res/{a.rc => b.rc}" or "a => b" -> the new path.
pub fn renamed_to(path: &str) -> String {
    match (path.find('{'), path.find('}')) {
        (Some(o), Some(c)) if o < c && path[o..c].contains(" => ") => {
            let inner = &path[o + 1..c];
            let new = inner.split(" => ").nth(1).unwrap_or("");
            format!("{}{}{}", &path[..o], new, &path[c + 1..]).replace("//", "/")
        }
        _ => path.split(" => ").last().unwrap_or(path).to_string(),
    }
}

/// Colour of one line of a diff: additions green, removals red, hunk and file headers dimmed.
pub fn diff_colour(line: &str) -> u32 {
    if line.starts_with("+++") || line.starts_with("---") || line.starts_with("diff ") || line.starts_with("index ") {
        0x9B9B9B
    } else if line.starts_with("@@") {
        0x6CB4EE
    } else if line.starts_with('+') {
        0x6CCB8E
    } else if line.starts_with('-') {
        0xF0806F
    } else {
        0xD8D8D8
    }
}

/// A folder's entries for the Files pane: folders first, then files, each group by name without
/// regard to case; names starting with a dot stay (they are part of a project).
pub fn sorted_entries(mut entries: Vec<(String, bool)>) -> Vec<(String, bool)> {
    entries.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.to_lowercase().cmp(&b.0.to_lowercase())));
    entries
}

/// Files pane tree: row `i` (a folder, relative path) opens with `children` under it, or closes
/// (everything under it goes) when it is open already.
pub fn tree_toggle(mut rows: Vec<(String, bool)>, i: usize, children: Vec<(String, bool)>) -> Vec<(String, bool)> {
    let Some(dir) = rows.get(i).map(|r| r.0.clone()) else { return rows };
    let pre = format!("{dir}\\");
    let end = rows[i + 1..].iter().position(|r| !r.0.starts_with(&pre)).map_or(rows.len(), |p| i + 1 + p);
    if end > i + 1 {
        rows.drain(i + 1..end);
    } else {
        rows.splice(i + 1..i + 1, children.into_iter().map(|(n, d)| (format!("{pre}{n}"), d)));
    }
    rows
}

fn list_dir(dir: &str) -> Vec<(String, bool)> {
    sorted_entries(std::fs::read_dir(dir).into_iter().flatten().flatten().map(|e| (e.file_name().to_string_lossy().into_owned(), e.file_type().is_ok_and(|t| t.is_dir()))).collect())
}

/// Run `git diff` for the session's folder in the background and hand the lines to the Diff pane.
fn load_diff(folder: String) {
    *DIFF.lock().unwrap() = vec!["Reading changes\u{2026}".to_string()];
    let folder = settings().session.and_then(|id| APP_GIT.lock().unwrap().as_ref().and_then(|m| m.get(&id).cloned())).unwrap_or(folder);
    *DIFF_OPEN.lock().unwrap() = None;
    // the app counts what changed since the session began: the last commit from before its first line
    let since = settings().session.and_then(|id| session_start(&id));
    std::thread::spawn(move || {
        use std::os::windows::process::CommandExt;
        let out = |args: &[&str]| std::process::Command::new("git").arg("-C").arg(&folder).args(args).creation_flags(0x0800_0000).output().ok().filter(|o| o.status.success()).map(|o| String::from_utf8_lossy(&o.stdout).into_owned());
        let base = diff_base(&folder, since);
        if let Some(ns) = out(&["diff", "-M", &base, "--numstat"]) {
            let mut files: Vec<(String, usize, usize, bool)> = numstat(&ns).into_iter().map(|(p, a, d)| (p, a, d, false)).collect();
            // files git does not track yet count as new, every line added
            for p in out(&["ls-files", "--others", "--exclude-standard"]).unwrap_or_default().lines().take(500) {
                let n = std::fs::read_to_string(std::path::Path::new(&folder).join(p)).map_or(0, |s| s.lines().count());
                files.push((p.to_string(), n, 0, true));
            }
            files.sort_by(|a, b| a.0.cmp(&b.0)); // git's order (byte order), as the app lists them
            *DIFF_REPO.lock().unwrap() = (folder.clone(), git_branch(&folder).unwrap_or_else(|| "HEAD".into()));
            *DIFF_BASE.lock().unwrap() = base.clone();
            *DIFF_FILES.lock().unwrap() = files;
        } else {
            DIFF_FILES.lock().unwrap().clear();
        }
        let run = |args: &[&str]| std::process::Command::new("git").arg("-C").arg(&folder).args(args).creation_flags(0x0800_0000).output();
        let lines = match (run(&["diff", "--stat"]), run(&["diff"])) {
            (Ok(stat), Ok(diff)) if diff.status.success() => {
                let text = format!("{}\n{}", String::from_utf8_lossy(&stat.stdout), String::from_utf8_lossy(&diff.stdout));
                // only visible lines are drawn, so a long diff is cheap; memory capped at 50,000 lines
                let total = text.lines().count();
                let mut v: Vec<String> = text.lines().take(50_000).map(|l| l.replace('\t', "    ")).collect();
                if total > 50_000 { v.push(format!("... {} more lines not shown", total - 50_000)); }
                if v.iter().all(|l| l.trim().is_empty()) { vec!["No changes.".to_string()] } else { v }
            }
            (_, Ok(diff)) => {
                let err = String::from_utf8_lossy(&diff.stderr).to_string();
                // git's own wording here is a usage hint, not something to show
                if err.to_lowercase().contains("not a git repository") { vec!["Not a git repository: no changes to show.".to_string()] }
                else { vec![err.lines().next().unwrap_or("git could not read the changes.").to_string()] }
            }
            _ => vec!["git was not found on this PC.".to_string()],
        };
        *DIFF.lock().unwrap() = lines;
        notify();
    });
}

/// A token count as the app writes it: 273, 1.7k, 10k, 918.3k, 1M.
/// The Context panel's rows: memory files and skill listings (estimated from their text, about
/// 4 characters a token), the rest of what is in use (messages, tools, system prompt), free space.
/// The app's order: messages first, then skills, memory files, the autocompact buffer (the last
/// 3.3% of the window, kept free for compacting), free space.
pub fn breakdown(used: f64, window: f64, memory: f64, skills: f64) -> Vec<(u32, &'static str, f64)> {
    let memory = memory.min(used);
    let skills = skills.min(used - memory);
    let free = (window - used).max(0.0);
    let buffer = (window * 0.033).min(free);
    vec![
        (C_BLUE, "Messages and system", used - memory - skills),
        (0x9A9A9A, "Skills", skills),
        (0x8A8A8A, "Memory files", memory),
        (0x6A6A6A, "Autocompact buffer", buffer),
        (0x3A3A3A, "Free space", free - buffer),
    ]
}

/// (memory-file tokens, skill-listing tokens) for a session folder, cached per folder.
/// Memory files Claude Code loads for a session: ~/.claude/CLAUDE.md, CLAUDE.md in the folder and each
/// folder above it, and the session's auto-memory index (memory/MEMORY.md beside its history).
fn memory_files(folder: &str, session: Option<&str>) -> Vec<String> {
    let home = std::path::PathBuf::from(std::env::var("USERPROFILE").unwrap_or_default()).join(".claude");
    let mut v: Vec<std::path::PathBuf> = vec![home.join("CLAUDE.md")];
    let mut dir = Some(std::path::Path::new(folder));
    while let Some(d) = dir {
        v.push(d.join("CLAUDE.md"));
        dir = d.parent();
    }
    if let Some(f) = session.and_then(session_file) {
        if let Some(d) = f.parent() {
            v.push(d.join("memory").join("MEMORY.md"));
        }
    }
    let mut out: Vec<String> = v.into_iter().filter(|p| p.is_file()).map(|p| p.display().to_string()).collect();
    out.dedup();
    *MEM_LIST.lock().unwrap() = out.clone();
    out
}
static MEM_LIST: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// What a Context row holds, one name per line, for its hover tip.
fn ctx_tip(k: u8) -> Option<String> {
    let home = std::path::PathBuf::from(std::env::var("USERPROFILE").unwrap_or_default()).join(".claude");
    let v: Vec<String> = match k {
        0 => std::fs::read_dir(home.join("skills")).into_iter().flatten().flatten().filter(|e| e.path().join("SKILL.md").is_file()).map(|e| e.file_name().to_string_lossy().into_owned()).collect(),
        1 => MEM_LIST.lock().unwrap().clone(),
        _ => folder_connectors(&settings().folder).into_iter().map(|c| c.0).collect(),
    };
    if v.is_empty() { None } else { Some(v.into_iter().take(25).collect::<Vec<_>>().join("\n")) }
}
static MEM_OPEN: AtomicBool = AtomicBool::new(false);

fn context_parts(folder: &str) -> (f64, f64) {
    static CACHE: Mutex<Option<(String, f64, f64)>> = Mutex::new(None);
    if let Some((f, m, k)) = CACHE.lock().unwrap().as_ref() {
        if f == folder {
            return (*m, *k);
        }
    }
    let home = std::path::PathBuf::from(std::env::var("USERPROFILE").unwrap_or_default()).join(".claude");
    let len = |p: std::path::PathBuf| std::fs::metadata(p).map_or(0, |m| m.len()) as f64;
    // CLAUDE.md in ~/.claude, the folder and each folder above it (Claude Code reads them all)
    let mut memory = len(home.join("CLAUDE.md"));
    let mut dir = Some(std::path::Path::new(folder));
    while let Some(d) = dir {
        memory += len(d.join("CLAUDE.md"));
        dir = d.parent();
    }
    // each skill is listed by its name and description line
    let skills: f64 = std::fs::read_dir(home.join("skills")).into_iter().flatten().flatten()
        .filter_map(|e| std::fs::read_to_string(e.path().join("SKILL.md")).ok())
        .map(|t| t.lines().filter(|l| l.starts_with("name:") || l.starts_with("description:")).map(|l| l.len() as f64).sum::<f64>())
        .sum();
    let r = (memory / 4.0, skills / 4.0);
    *CACHE.lock().unwrap() = Some((folder.to_string(), r.0, r.1));
    r
}

/// MCP servers Claude Code would start for a folder, from ~/.claude.json: the global ones and the
/// folder's own (by path, either slash), as (name, kind). Only names and kinds are read.
pub fn connectors(config: &serde_json::Value, folder: &str) -> Vec<(String, String)> {
    let kind = |v: &serde_json::Value| v.get("type").and_then(|t| t.as_str()).unwrap_or("stdio").to_string();
    let mut v: Vec<(String, String)> = Vec::new();
    let norm = |p: &str| p.replace('\\', "/").trim_end_matches('/').to_lowercase();
    let want = norm(folder);
    let project = config.get("projects").and_then(|p| p.as_object()).and_then(|p| p.iter().find(|(k, _)| norm(k) == want)).map(|(_, v)| v);
    for m in [config.get("mcpServers"), project.and_then(|p| p.get("mcpServers"))].into_iter().flatten() {
        if let Some(m) = m.as_object() {
            for (name, s) in m {
                if !v.iter().any(|x| &x.0 == name) {
                    v.push((name.clone(), kind(s)));
                }
            }
        }
    }
    v
}

fn folder_connectors(folder: &str) -> Vec<(String, String)> {
    let f = std::path::PathBuf::from(std::env::var("USERPROFILE").unwrap_or_default()).join(".claude.json");
    let cfg: serde_json::Value = std::fs::read_to_string(f).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default();
    connectors(&cfg, folder)
}

pub fn tokens(n: f64) -> String {
    let short = |v: f64, unit: &str| {
        let t = format!("{v:.1}");
        format!("{}{unit}", t.strip_suffix(".0").unwrap_or(&t))
    };
    if n >= 999_950.0 {
        short(n / 1e6, "M")
    } else if n >= 1000.0 {
        short(n / 1e3, "k")
    } else {
        format!("{n:.0}")
    }
}

/// The files this session created (its Write calls; edits to existing files do not count - that is
/// what the real app lists), newest first, each once.
pub fn outputs(log: &[Entry]) -> Vec<String> {
    let mut seen = Vec::new();
    for e in log.iter().rev().filter(|e| e.kind == Kind::Tool && !e.input.is_empty() && e.tool == "Write") {
        if !seen.contains(&e.input) {
            seen.push(e.input.clone());
        }
    }
    seen
}

/// Lines one edit adds and removes: lines of the new text not in the old, and the other way round
/// (a line that only moved is neither) - close to what a diff counts.
pub fn line_delta(old: &str, new: &str) -> (usize, usize) {
    let mut left: std::collections::HashMap<&str, isize> = std::collections::HashMap::new();
    for l in old.lines() {
        *left.entry(l).or_default() += 1;
    }
    let mut added = 0;
    for l in new.lines() {
        match left.get_mut(l) {
            Some(n) if *n > 0 => *n -= 1,
            _ => added += 1,
        }
    }
    (added, left.values().filter(|n| **n > 0).map(|n| *n as usize).sum())
}

/// The app's "Changes" line for a session: every Edit, MultiEdit and Write the session made, as lines
/// added and removed (a Write counts its whole text as added). From the session file's tool calls.
pub fn session_changes(text: &str) -> (usize, usize) {
    let (mut add, mut del) = (0, 0);
    for line in text.lines().filter(|l| l.contains("\"tool_use\"") && (l.contains("\"Edit\"") || l.contains("\"Write\"") || l.contains("\"MultiEdit\""))) {
        let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else { continue };
        for c in v["message"]["content"].as_array().into_iter().flatten().filter(|c| c["type"] == "tool_use") {
            let inp = &c["input"];
            let s = |k: &str| inp[k].as_str().unwrap_or("").to_string();
            let edits: Vec<(String, String)> = match c["name"].as_str().unwrap_or("") {
                "Edit" => vec![(s("old_string"), s("new_string"))],
                "Write" => vec![(String::new(), s("content"))],
                "MultiEdit" => inp["edits"].as_array().into_iter().flatten().map(|e| (e["old_string"].as_str().unwrap_or("").to_string(), e["new_string"].as_str().unwrap_or("").to_string())).collect(),
                _ => vec![],
            };
            for (o, n) in edits {
                let (a, d) = line_delta(&o, &n);
                add += a;
                del += d;
            }
        }
    }
    (add, del)
}

/// The app's "Background tasks" section: commands the session started with run_in_background, as
/// (description, still running), plus how many have finished. A task counts as finished once its
/// <task-notification> with a completed / failed / killed status is in the session.
pub fn background_tasks(text: &str) -> (Vec<(String, bool)>, usize) {
    let mut started: Vec<(String, String)> = Vec::new(); // tool_use id, description
    let mut bg_of: std::collections::HashMap<String, String> = Default::default(); // background id -> tool_use id
    let mut done: std::collections::HashSet<String> = Default::default(); // background ids
    let mut described: std::collections::HashMap<String, String> = Default::default(); // Bash tool_use id -> description
    for line in text.lines() {
        if line.contains("\"Bash\"") && line.contains("\"tool_use\"") {
            let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else { continue };
            for c in v["message"]["content"].as_array().into_iter().flatten().filter(|c| c["type"] == "tool_use" && c["name"] == "Bash") {
                let i = &c["input"];
                let d = i["description"].as_str().filter(|d| !d.is_empty()).or(i["command"].as_str()).unwrap_or("").to_string();
                described.insert(c["id"].as_str().unwrap_or("").to_string(), d);
            }
        } else if line.contains("ID: ") && line.contains("background") && line.contains("tool_result") {
            // "running in background with ID: x", or a long command "moved to the background (ID: x)"
            let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else { continue };
            for c in v["message"]["content"].as_array().into_iter().flatten().filter(|c| c["type"] == "tool_result") {
                let body = c["content"].as_str().map(String::from).unwrap_or_else(|| c["content"].to_string());
                if let Some(i) = body.find("ID: ").filter(|_| body.contains("background")) {
                    let id: String = body[i + 4..].chars().take_while(|ch| ch.is_ascii_alphanumeric()).collect();
                    let tool = c["tool_use_id"].as_str().unwrap_or("").to_string();
                    if let Some(d) = described.get(&tool) { started.push((tool.clone(), d.clone())); }
                    bg_of.insert(id, tool);
                }
            }
        }
        if let Some(i) = line.find("<task-id>") {
            let id: String = line[i + 9..].chars().take_while(|ch| ch.is_ascii_alphanumeric()).collect();
            if ["<status>completed", "<status>failed", "<status>killed"].iter().any(|k| line.contains(k)) {
                done.insert(id);
            }
        }
    }
    let finished: std::collections::HashSet<&String> = bg_of.iter().filter(|(b, _)| done.contains(*b)).map(|(_, t)| t).collect();
    let running: Vec<(String, bool)> = started.iter().filter(|(t, _)| !finished.contains(t)).map(|(_, d)| (d.clone(), true)).collect();
    let n = running.len();
    (running, started.len() - n)
}

static BG: Mutex<Option<(String, u64, Vec<(String, bool)>, usize)>> = Mutex::new(None);

fn bg_for(id: &str) -> Option<(Vec<(String, bool)>, usize)> {
    let path = session_file(id)?;
    let size = std::fs::metadata(&path).ok()?.len();
    let mut c = BG.lock().unwrap();
    if let Some((cid, csize, run, fin)) = c.as_ref() {
        if cid == id && *csize == size { return Some((run.clone(), *fin)); }
    }
    // a huge session: its last 64 MB (background tasks are recent by nature)
    let text = if size > 64 << 20 {
        use std::io::{Read, Seek};
        let mut f = std::fs::File::open(&path).ok()?;
        f.seek(std::io::SeekFrom::Start(size - (64 << 20))).ok()?;
        let mut v = Vec::new();
        f.read_to_end(&mut v).ok()?;
        String::from_utf8_lossy(&v).into_owned()
    } else {
        std::fs::read_to_string(&path).ok()?
    };
    let (run, fin) = background_tasks(&text);
    *c = Some((id.to_string(), size, run.clone(), fin));
    Some((run, fin))
}

/// Session id -> (file size when counted, added, removed): counted again only when the file grows.
static CHANGES: Mutex<Option<(String, u64, usize, usize)>> = Mutex::new(None);

fn changes_for(id: &str) -> Option<(usize, usize)> {
    let path = session_file(id)?;
    let size = std::fs::metadata(&path).ok()?.len();
    let mut c = CHANGES.lock().unwrap();
    if let Some((cid, csize, a, d)) = c.as_ref() {
        if cid == id && *csize == size {
            return Some((*a, *d));
        }
    }
    if size > 256 << 20 {
        return None; // too big to read whole every time; git's count covers sessions in a repository
    }
    let (a, d) = session_changes(&std::fs::read_to_string(&path).ok()?);
    *c = Some((id.to_string(), size, a, d));
    Some((a, d))
}

/// "14237" -> "14,237", as the app writes the counts.
pub fn thousands(n: usize) -> String {
    let s = n.to_string();
    let mut out = String::new();
    for (i, ch) in s.chars().enumerate() {
        if i > 0 && (s.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

/// A model id as the app shows it: "claude-opus-5-5" -> "Opus 5.5", "claude-sonnet-4-5-20250929" ->
/// "Sonnet 4.5", a "[1m]" suffix -> " (1M)". None for ids that are not a Claude model.
pub fn model_name(id: &str) -> Option<String> {
    let (base, big) = id.strip_suffix("[1m]").map_or((id, false), |b| (b, true));
    let mut parts = base.strip_prefix("claude-")?.split('-');
    let family = parts.next().filter(|f| !f.is_empty() && f.chars().all(|c| c.is_ascii_alphabetic()))?;
    // version numbers follow; a trailing 8-digit release date is not part of the name
    let version: Vec<&str> = parts.filter(|p| p.len() < 8 && p.chars().all(|c| c.is_ascii_digit())).take(2).collect();
    let mut name = cap(family);
    if !version.is_empty() {
        name = format!("{name} {}", version.join("."));
    }
    Some(if big { format!("{name} (1M)") } else { name })
}

pub fn verb(tool: &str) -> &'static str {
    match tool {
        "Bash" | "PowerShell" => "ran a command",
        "Read" => "read a file",
        "Edit" | "MultiEdit" | "Write" | "NotebookEdit" => "edited a file",
        "Grep" | "Glob" => "searched",
        "WebFetch" => "fetched a page",
        "WebSearch" => "searched the web",
        "Agent" | "Task" => "ran an agent",
        "TodoWrite" => "updated the plan",
        "Thinking" => "thought",
        _ => "used a tool",
    }
}

/// The app's update_plan call on a step list: "items" replaces it, "advance" completes the running step
/// and starts the next, "done" / "start" (1-based) mark steps.
pub fn apply_plan(mut list: Vec<(String, String)>, input: &serde_json::Value) -> Vec<(String, String)> {
    if let Some(items) = input["items"].as_array() {
        list = items.iter().map(|t| (t["content"].as_str().unwrap_or("").to_string(), t["status"].as_str().unwrap_or("pending").to_string())).collect();
    }
    if input["advance"].as_bool() == Some(true) {
        if let Some(k) = list.iter().position(|x| x.1 == "in_progress") {
            list[k].1 = "completed".into();
        }
        if let Some(k) = list.iter().position(|x| x.1 == "pending") {
            list[k].1 = "in_progress".into();
        }
    }
    for d in input["done"].as_array().into_iter().flatten().filter_map(|d| d.as_u64()) {
        if let Some(x) = list.get_mut((d as usize).wrapping_sub(1)) {
            x.1 = "completed".into();
        }
    }
    if let Some(s) = input["start"].as_u64() {
        for x in list.iter_mut().filter(|x| x.1 == "in_progress") {
            x.1 = "pending".into();
        }
        if let Some(x) = list.get_mut((s as usize).wrapping_sub(1)) {
            x.1 = "in_progress".into();
        }
    }
    list
}

/// "Ran a command, read 2 files, edited a file": consecutive tool calls folded like the app does.
pub fn summary(tools: &[&str]) -> String {
    let mut parts: Vec<(&str, usize)> = Vec::new();
    for t in tools {
        let v = verb(t);
        match parts.iter_mut().find(|p| p.0 == v) {
            Some(p) => p.1 += 1,
            None => parts.push((v, 1)),
        }
    }
    let s = parts
        .iter()
        .map(|(v, n)| {
            if *n == 1 {
                return v.to_string();
            }
            // "read a file" x3 -> "read 3 files"
            let words: Vec<&str> = v.split(' ').collect();
            match words.iter().position(|x| *x == "a" || *x == "an") {
                Some(i) => {
                    let mut out: Vec<String> = words.iter().map(|x| x.to_string()).collect();
                    out[i] = n.to_string();
                    let last = out.len() - 1;
                    out[last].push('s');
                    out.join(" ")
                }
                None => format!("{v} ({n}x)"),
            }
        })
        .collect::<Vec<_>>()
        .join(", ");
    cap(&s)
}

/// A step of one file tool reads as the app writes it: the verb, then the file's name
/// ("Read  notes.md"). `line` is that tool's tool_line. None for other steps.
/// "Output is being written to: <file>" in a background command's result -> that file.
pub fn live_output(t: &str) -> Option<String> {
    let i = t.find("Output is being written to: ")?;
    let rest = &t[i + 28..];
    let path = rest.lines().next()?.trim().trim_end_matches('.');
    (!path.is_empty()).then(|| path.to_string())
}

pub fn single_step(tool: &str, line: &str) -> Option<(&'static str, String)> {
    let verb = match tool { "Read" => "Read", "Edit" | "MultiEdit" => "Edited", "Write" => "Wrote", "NotebookEdit" => "Edited", _ => return None };
    let path = line.strip_prefix(tool)?.trim();
    let name = path.rsplit(['/', '\\']).next().unwrap_or(path);
    (!name.is_empty()).then(|| (verb, name.to_string()))
}

/// One-line detail of a tool call ("Bash  git status").
/// The question still to answer on an AskUserQuestion card: (text, option labels, option descriptions).
/// None once every question has a pick.
pub fn question_card(input: &serde_json::Value, picks: &[String]) -> Option<(String, Vec<String>)> {
    let qs = input["questions"].as_array()?;
    let q = qs.get(picks.len())?;
    let mut text = q["question"].as_str().unwrap_or("").to_string();
    if qs.len() > 1 {
        text = format!("Question {} of {}\n{}", picks.len() + 1, qs.len(), text);
    }
    let opts = q["options"].as_array().into_iter().flatten()
        .map(|o| match o["description"].as_str() { Some(d) if !d.is_empty() => format!("{} \u{2014} {}", o["label"].as_str().unwrap_or(""), d), _ => o["label"].as_str().unwrap_or("").to_string() })
        .collect();
    Some((text, opts))
}

/// The tool input to send back once every question is answered: the questions plus an answers map.
pub fn question_answer(input: &serde_json::Value, picks: &[String]) -> serde_json::Value {
    let mut out = input.clone();
    let answers: serde_json::Map<String, serde_json::Value> = input["questions"].as_array().into_iter().flatten().zip(picks)
        .map(|(q, a)| (q["question"].as_str().unwrap_or("").to_string(), serde_json::Value::String(a.clone()))).collect();
    out["answers"] = serde_json::Value::Object(answers);
    out
}

/// What an expanded step shows under its first line: an edit's removed and added lines, the start
/// of a written file, a read's line range. Each line starts "- " / "+ " / "  " for its colour.
pub fn tool_detail(name: &str, input: &serde_json::Value) -> String {
    let take = |t: &str, mark: &str| t.lines().take(4).map(|l| format!("{mark}{}", l.chars().take(160).collect::<String>())).collect::<Vec<_>>().join("\n");
    match name {
        "Edit" => {
            let (old, new) = (input["old_string"].as_str().unwrap_or(""), input["new_string"].as_str().unwrap_or(""));
            [take(old, "- "), take(new, "+ ")].into_iter().filter(|x| !x.is_empty()).collect::<Vec<_>>().join("\n")
        }
        "MultiEdit" => format!("  {} edits", input["edits"].as_array().map_or(0, |a| a.len())),
        "Write" => {
            let c = input["content"].as_str().unwrap_or("");
            let n = c.lines().count();
            let mut t = take(c, "+ ");
            if n > 4 { t.push_str(&format!("\n  \u{2026} {} lines in all", n)); }
            t
        }
        "Read" => match (input["offset"].as_u64(), input["limit"].as_u64()) {
            (Some(o), Some(l)) => format!("  lines {o}-{}", o + l),
            (Some(o), None) => format!("  from line {o}"),
            (None, Some(l)) => format!("  first {l} lines"),
            _ => String::new(),
        },
        _ => String::new(),
    }
}

pub fn tool_line(name: &str, input: &serde_json::Value) -> String {
    let key = ["command", "file_path", "pattern", "path", "url", "description", "query", "prompt"]
        .iter()
        .find_map(|k| input.get(*k).and_then(|v| v.as_str()))
        .unwrap_or("");
    let first: String = key.lines().next().unwrap_or("").chars().take(140).collect();
    format!("{name}  {first}")
}

fn text_of(c: &serde_json::Value) -> String {
    match c {
        serde_json::Value::String(s) => s.clone(),
        serde_json::Value::Array(a) => a.iter().filter_map(|x| x.get("text").and_then(|t| t.as_str())).collect::<Vec<_>>().join("\n"),
        _ => String::new(),
    }
}

/// Apply one stream-json line (live) or one session-file line (history) to the conversation.
pub fn apply(v: &serde_json::Value, log: &mut Vec<Entry>, live: &mut Option<usize>, history: bool) -> bool {
    let before = log.len();
    let changed = apply_inner(v, log, live, history);
    // every entry this line made carries the line's time (shown when you hover a message)
    if let Some(t) = v["timestamp"].as_str() {
        for e in log.iter_mut().skip(before) {
            e.time = t.to_string();
        }
    }
    changed
}

/// "2026-11-14T00:35:12.123Z" -> "12:35 AM" in this PC's time zone ("" if it does not read).
pub fn local_time(iso: &str) -> String {
    use windows::Win32::Foundation::SYSTEMTIME;
    let num = |a: usize, b: usize| iso.get(a..b).and_then(|x| x.parse::<u16>().ok());
    let (Some(y), Some(mo), Some(d), Some(h), Some(mi), Some(sec)) = (num(0, 4), num(5, 7), num(8, 10), num(11, 13), num(14, 16), num(17, 19)) else { return String::new() };
    let utc = SYSTEMTIME { wYear: y, wMonth: mo, wDay: d, wHour: h, wMinute: mi, wSecond: sec, ..Default::default() };
    let mut loc = SYSTEMTIME::default();
    if unsafe { windows::Win32::System::Time::SystemTimeToTzSpecificLocalTime(None, &utc, &mut loc) }.is_err() {
        return String::new();
    }
    let h12 = if loc.wHour % 12 == 0 { 12 } else { loc.wHour % 12 };
    format!("{}:{:02} {}", h12, loc.wMinute, if loc.wHour < 12 { "AM" } else { "PM" })
}

fn apply_inner(v: &serde_json::Value, log: &mut Vec<Entry>, live: &mut Option<usize>, history: bool) -> bool {
    match v.get("type").and_then(|t| t.as_str()).unwrap_or("") {
        "system" if v["subtype"] == "init" => {
            if let Some(m) = v["model"].as_str().and_then(model_name) {
                *MODEL_SHOWN.lock().unwrap() = m;
            }
            if let Some(id) = v["session_id"].as_str() {
                let id = id.to_string();
                set_settings(|s| s.session = Some(id));
            }
            false
        }
        "stream_event" => {
            let ev = &v["event"];
            if ev["type"] == "content_block_delta" {
                let d = &ev["delta"];
                let n = d["text"].as_str().or(d["thinking"].as_str()).or(d["partial_json"].as_str()).map_or(0, str::len);
                STREAM_CHARS.fetch_add(n, Relaxed);
            }
            if ev["type"] == "content_block_delta" && ev["delta"]["type"] == "text_delta" {
                let t = ev["delta"]["text"].as_str().unwrap_or("");
                match *live {
                    Some(i) if i < log.len() => log[i].text.push_str(t),
                    _ => {
                        log.push(Entry::new(Kind::Assistant, t));
                        *live = Some(log.len() - 1);
                    }
                }
                return true;
            }
            false
        }
        "assistant" => {
            // how full the context is: what the latest request sent in (its prompt, cached or not) plus its reply
            if let Some((used, window)) = context_tokens(&v["message"]["usage"], v["message"]["model"].as_str().unwrap_or(""), *WINDOW.lock().unwrap()) {
                *CONTEXT.lock().unwrap() = Some((used / window * 100.0).min(100.0) as f32);
                *CONTEXT_TOKENS.lock().unwrap() = Some((used, window));
            }
            // the model that wrote this reply (so a session opened from history shows its model too)
            if let Some(m) = v["message"]["model"].as_str().and_then(model_name) {
                *MODEL_SHOWN.lock().unwrap() = m;
                *MODEL_RAW.lock().unwrap() = v["message"]["model"].as_str().unwrap_or("").to_string();
            }
            let mut changed = false;
            for b in v["message"]["content"].as_array().into_iter().flatten() {
                match b["type"].as_str() {
                    Some("text") => {
                        let t = b["text"].as_str().unwrap_or("").to_string();
                        if t.trim().is_empty() {
                            continue;
                        }
                        match live.take() {
                            Some(i) if i < log.len() => log[i].text = t,
                            _ => log.push(Entry::new(Kind::Assistant, t)),
                        }
                        changed = true;
                    }
                    Some("thinking") => {
                        // shown folded like the app's "Thought" step; the text when the model gives it
                        *live = None;
                        let t = b["thinking"].as_str().unwrap_or("").trim();
                        let mut e = Entry::new(Kind::Tool, if t.is_empty() { "Thought".to_string() } else { t.to_string() });
                        e.tool = "Thinking".into();
                        log.push(e);
                        changed = true;
                    }
                    Some("tool_use") => {
                        *live = None;
                        let name = b["name"].as_str().unwrap_or("Tool");
                        if name.ends_with("update_plan") {
                            // the desktop app's own step list (its plan card); kept the same way as TodoWrite
                            let mut todos = TODOS.lock().unwrap();
                            *todos = apply_plan(std::mem::take(&mut *todos), &b["input"]);
                        }
                        if name == "TodoWrite" {
                            // the plan Claude keeps: shown as a checklist in the right panel, like the app
                            *TODOS.lock().unwrap() = b["input"]["todos"]
                                .as_array()
                                .into_iter()
                                .flatten()
                                .map(|t| (t["content"].as_str().unwrap_or("").to_string(), t["status"].as_str().unwrap_or("pending").to_string()))
                                .collect();
                        }
                        let detail = tool_detail(name, &b["input"]);
                        let line = tool_line(name, &b["input"]);
                        let mut e = Entry::new(Kind::Tool, if detail.is_empty() { line } else { format!("{line}\n{detail}") });
                        e.tool = name.to_string();
                        if matches!(name, "Write" | "Edit" | "MultiEdit" | "NotebookEdit") {
                            // the file it wrote, for the Outputs list
                            e.input = b["input"]["file_path"].as_str().or(b["input"]["notebook_path"].as_str()).unwrap_or("").to_string();
                        }
                        log.push(e);
                        changed = true;
                    }
                    _ => {}
                }
            }
            changed
        }
        "user" => {
            if v["isMeta"] == true {
                return false;
            }
            // the summary written when a long conversation is compacted: a marker, not the summary text
            if v["isCompactSummary"] == true {
                log.push(Entry::new(Kind::Info, "Conversation compacted: earlier messages were summarised to free up context."));
                return true;
            }
            let content = &v["message"]["content"];
            if history {
                if let Some(s) = content.as_str() {
                    // the prompts you typed (skip command echoes / caveats)
                    if !s.starts_with('<') && !s.trim().is_empty() {
                        log.push(Entry::new(Kind::User, s));
                        return true;
                    }
                    return false;
                }
            }
            let mut changed = false;
            let pics: Vec<String> = if history { content.as_array().into_iter().flatten().filter(|b| b["type"] == "image").filter_map(|b| b["source"]["data"].as_str().map(String::from)).collect() } else { Vec::new() };
            let before = log.len();
            for b in content.as_array().into_iter().flatten() {
                if b["type"] == "tool_result" {
                    let failed = b["is_error"] == true;
                    let t = text_of(&b["content"]);
                    let lines: Vec<&str> = t.lines().collect();
                    let mut s = lines.iter().take(4).copied().collect::<Vec<_>>().join("\n");
                    if lines.len() > 4 {
                        s.push_str(&format!("\n\u{2026} {} more lines", lines.len() - 4));
                    }
                    let mut e = Entry::new(Kind::ToolResult, s);
                    if failed {
                        e.tool = "error".into(); // drawn in red when the step is opened
                    }
                    log.push(e);
                    changed = true;
                } else if history && b["type"] == "text" {
                    let t = b["text"].as_str().unwrap_or("");
                    if !t.starts_with('<') && !t.trim().is_empty() {
                        log.push(Entry::new(Kind::User, t));
                        changed = true;
                    }
                }
            }
            if !pics.is_empty() {
                // the pictures belong to the message they came with (or stand alone)
                match log[before..].iter_mut().rev().find(|e| e.kind == Kind::User) {
                    Some(e) => e.images = pics,
                    None => {
                        let mut e = Entry::new(Kind::User, "");
                        e.images = pics;
                        log.push(e);
                    }
                }
                changed = true;
            }
            changed
        }
        "control_request" if v["request"]["subtype"] == "can_use_tool" => {
            let tool = v["request"]["tool_name"].as_str().unwrap_or("Tool");
            let input = &v["request"]["input"];
            let text = match tool {
                "ExitPlanMode" => format!("Claude's plan\n\n{}", input["plan"].as_str().unwrap_or("")),
                "AskUserQuestion" => String::new(), // card text comes from question_card
                _ => format!("Allow Claude to use {}?\n{}", tool, tool_line(tool, input)),
            };
            let mut e = Entry::new(Kind::Permission, text);
            e.tool = tool.to_string();
            e.request_id = v["request_id"].as_str().unwrap_or("").to_string();
            e.input = input.to_string();
            log.push(e);
            true
        }
        "result" => {
            *live = None;
            // the CLI reports the model's real context window here: remember it for the percentage
            // (the turn's "usage" is a total over all its requests, so it is not used for that)
            if let Some(w) = v["modelUsage"].as_object().and_then(|m| m.values().filter_map(|x| x["contextWindow"].as_f64()).fold(None, |a: Option<f64>, b| Some(a.map_or(b, |a| a.max(b))))) {
                *WINDOW.lock().unwrap() = Some(w);
            }
            if v["is_error"] == true {
                log.push(Entry::new(Kind::Info, v["result"].as_str().unwrap_or("Something went wrong.")));
            }
            if let Some(c) = v["total_cost_usd"].as_f64() {
                *COST.lock().unwrap() += c;
            }
            true
        }
        _ => false,
    }
}

// ======================= sessions on disk =======================

fn projects_dir() -> std::path::PathBuf {
    std::path::PathBuf::from(std::env::var("USERPROFILE").unwrap_or_default()).join(".claude").join("projects")
}

/// Every session file: title (custom or first prompt), folder, last change. Newest first.
/// A fallback name for a session without a title: the first line of what you typed (60 characters at
/// most). The message may be plain text or a list of blocks; text that is not yours - tool results,
/// system notes in <tags> - is skipped.
pub fn prompt_title(content: &serde_json::Value) -> Option<String> {
    let texts: Vec<&str> = match content {
        serde_json::Value::String(s) => vec![s.as_str()],
        serde_json::Value::Array(a) => a.iter().filter(|b| b["type"] == "text").filter_map(|b| b["text"].as_str()).collect(),
        _ => Vec::new(),
    };
    texts
        .into_iter()
        .flat_map(str::lines)
        .map(str::trim)
        .find(|l| !l.is_empty() && !l.starts_with('<'))
        .map(|l| l.chars().take(60).collect())
}

/// The newest title among session-file lines: a name you gave it beats an automatic one.
pub fn last_title(lines: &str) -> Option<String> {
    let find = |kind: &str, field: &str| {
        lines.lines().rev().filter(|l| l.contains(kind)).find_map(|l| serde_json::from_str::<serde_json::Value>(l).ok()?[field].as_str().map(str::to_string))
    };
    find("\"custom-title\"", "customTitle").or_else(|| find("\"ai-title\"", "aiTitle"))
}

/// `last_title` over the last 64 KB of a session file.
fn tail_title(path: &std::path::Path) -> Option<String> {
    use std::io::{Read, Seek, SeekFrom};
    let mut f = std::fs::File::open(path).ok()?;
    let len = f.metadata().ok()?.len();
    f.seek(SeekFrom::Start(len.saturating_sub(65_536))).ok()?;
    let mut buf = Vec::new();
    f.read_to_end(&mut buf).ok()?;
    last_title(&String::from_utf8_lossy(&buf))
}

/// The folder named by the newest line in `text` that names one. A session started without a folder
/// and later moved into a project says so only in its later lines.
pub fn last_cwd(text: &str) -> Option<String> {
    text.lines().rev().filter(|l| l.contains("\"cwd\"")).find_map(|l| {
        let v: serde_json::Value = serde_json::from_str(l).ok()?;
        v["cwd"].as_str().filter(|c| !c.is_empty()).map(str::to_string)
    })
}

/// `last_cwd` over the last 64 KB of a session file.
fn tail_cwd(path: &std::path::Path) -> Option<String> {
    use std::io::{Read, Seek, SeekFrom};
    let mut f = std::fs::File::open(path).ok()?;
    let len = f.metadata().ok()?.len();
    f.seek(SeekFrom::Start(len.saturating_sub(65_536))).ok()?;
    let mut buf = Vec::new();
    f.read_to_end(&mut buf).ok()?;
    last_cwd(&String::from_utf8_lossy(&buf))
}

/// The line Claude Code itself writes when a session is renamed.
pub fn title_line(id: &str, title: &str) -> String {
    serde_json::json!({ "type": "custom-title", "customTitle": title, "sessionId": id }).to_string()
}

/// Rename a session by appending that line to its history file (nothing already there is touched).
pub fn rename_in(path: &std::path::Path, id: &str, title: &str) -> std::io::Result<()> {
    use std::io::{Read, Seek, SeekFrom, Write};
    let mut f = std::fs::OpenOptions::new().read(true).append(true).open(path)?;
    // the new line must start on its own line
    let mut last = [b'\n'];
    if f.metadata()?.len() > 0 {
        f.seek(SeekFrom::End(-1))?;
        f.read_exact(&mut last)?;
    }
    let lead = if last[0] == b'\n' { "" } else { "\n" };
    f.write_all(format!("{lead}{}\n", title_line(id, title)).as_bytes())
}

/// One session file read from disk: its folder, and its title (a name given later wins, else the
/// automatic one, else the first thing typed). None if the file names no folder.
fn read_session(p: &std::path::Path, id: &str, modified: u64) -> Option<SessionInfo> {
    let file = std::fs::File::open(p).ok()?;
    let mut info = SessionInfo { id: id.to_string(), modified, ..Default::default() };
    let mut first_prompt = String::new();
    for line in std::io::BufReader::new(file).lines().map_while(Result::ok).take(400) {
        if info.cwd.is_empty() && line.contains("\"cwd\"") {
            if let Ok(v) = serde_json::from_str::<serde_json::Value>(&line) {
                info.cwd = v["cwd"].as_str().unwrap_or("").to_string();
            }
        }
        if line.contains("\"custom-title\"") || line.contains("\"ai-title\"") {
            if let Ok(v) = serde_json::from_str::<serde_json::Value>(&line) {
                if let Some(t) = v["customTitle"].as_str().or(v["aiTitle"].as_str()) {
                    info.title = t.to_string();
                }
            }
        }
        if first_prompt.is_empty() && line.contains("\"type\":\"user\"") {
            if let Ok(v) = serde_json::from_str::<serde_json::Value>(&line) {
                if v["isMeta"] != true {
                    first_prompt = prompt_title(&v["message"]["content"]).unwrap_or_default();
                }
            }
        }
    }
    // a later rename sits near the end of the file: the newest title there wins
    if let Some(t) = tail_title(p) {
        info.title = t;
    }
    // where the session is NOW: one that was moved into a project belongs in that project's group
    // (the first folder is often the app's own scratch folder, which put everything under "This computer")
    if let Some(c) = tail_cwd(p) {
        info.cwd = c;
    }
    if info.title.is_empty() {
        info.title = if first_prompt.is_empty() { "New session".into() } else { first_prompt };
    }
    (!info.cwd.is_empty()).then_some(info)
}

/// The session list as kept between runs: one line per session - modified time, id, folder, title.
pub fn sessions_to_text(list: &[SessionInfo]) -> String {
    let clean = |s: &str| s.replace(['\t', '\n', '\r'], " ");
    list.iter().map(|s| format!("{}\t{}\t{}\t{}", s.modified, s.id, clean(&s.cwd), clean(&s.title))).collect::<Vec<_>>().join("\n")
}

pub fn sessions_from_text(text: &str) -> Vec<SessionInfo> {
    text.lines()
        .filter_map(|l| {
            let f: Vec<&str> = l.splitn(4, '\t').collect();
            let [modified, id, cwd, title] = f[..] else { return None };
            Some(SessionInfo { modified: modified.parse().ok()?, id: id.to_string(), cwd: cwd.to_string(), title: title.to_string() })
        })
        .collect()
}

fn sessions_cache() -> std::path::PathBuf {
    std::path::PathBuf::from(std::env::var("LOCALAPPDATA").unwrap_or_default()).join("shellbits").join("claude-sessions-2.txt")
}

/// Every session, newest first. Reading 250 session files takes half a second or more, so what was
/// learned last time is kept: a file whose modified time has not changed is not opened again.
/// What the real Claude desktop app records about one of its sessions (its own files, only ever read).
#[derive(Debug, Default, PartialEq)]
pub struct AppInfo {
    pub title: String,
    pub folder: String, // the project folder it is filed under ("" when it has none)
    pub starred: bool,  // pinned in the app's sidebar
    pub archived: bool,
    pub status: String, // completed / review_ready / blocked ... from the app's last summary
    pub last: u64,      // last activity, seconds
    pub effort: String, // the effort the app ran it with ("" unknown)
    pub mode: String,   // its permission mode ("" unknown)
    pub git: String,    // the first folder its shell worked in that is a git repository ("" none)
}

/// The app's Environment panel names the git repository the session's shell has worked in (its
/// shellFolders, in order): the first one that holds a .git.
pub fn first_git(folders: &[String]) -> String {
    folders.iter().find(|f| std::path::Path::new(f).join(".git").exists()).cloned().unwrap_or_default()
}

/// Session id -> that git folder.
static APP_GIT: Mutex<Option<std::collections::HashMap<String, String>>> = Mutex::new(None);

/// Session id -> (effort, permission mode) the desktop app last used for it.
static APP_MODES: Mutex<Option<std::collections::HashMap<String, (String, String)>>> = Mutex::new(None);

/// One of the app's `local_<id>.json` session records -> (the CLI session id it belongs to, its details).
pub fn parse_app_session(json: &str) -> Option<(String, AppInfo)> {
    let v: serde_json::Value = serde_json::from_str(json).ok()?;
    let id = v["cliSessionId"].as_str().filter(|s| !s.is_empty())?.to_string();
    let text = |x: &serde_json::Value| x.as_str().unwrap_or("").to_string();
    // a project folder is one the user chose; the app's own scratch folders are "This computer"
    let folder = [&v["folderPlace"]["cwd"], &v["gitAnchorsFolderRealpath"]].into_iter().map(text).find(|f| !f.is_empty()).unwrap_or_default();
    Some((id, AppInfo {
        title: text(&v["title"]),
        folder,
        starred: v["isStarred"] == true,
        archived: v["isArchived"] == true,
        status: text(&v["postTurnSummary"]["status_category"]),
        last: v["lastActivityAt"].as_u64().unwrap_or(0) / 1000,
        effort: text(&v["effort"]),
        mode: text(&v["permissionMode"]),
        git: first_git(&v["shellFolders"].as_array().map(|a| a.iter().filter_map(|x| x.as_str().map(str::to_string)).collect::<Vec<_>>()).unwrap_or_default()),
    }))
}

/// The sidebar groups you made in the app ("cracking tutti" ...), from its claude_desktop_config.json
/// (preferences.epitaxyPrefs.dframe-group-scopes, every scope): app session key "local_<id>" ->
/// (group name, place in the group's saved order; unordered ones last).
/// Only scopes of `account` (the signed-in account's id, the first part of a scope key) count, as the
/// app shows just that account's groups; an empty `account` takes them all.
pub fn user_groups(config: &str, account: &str) -> std::collections::HashMap<String, (String, usize)> {
    let mut out = std::collections::HashMap::new();
    let Ok(v) = serde_json::from_str::<serde_json::Value>(config) else { return out };
    for scope in v["preferences"]["epitaxyPrefs"]["dframe-group-scopes"].as_object().into_iter().flatten().filter(|(k, _)| k.starts_with(account)).map(|(_, v)| v) {
        let names: std::collections::HashMap<&str, &str> = scope["groups"].as_array().into_iter().flatten().filter_map(|g| Some((g["id"].as_str()?, g["name"].as_str()?))).collect();
        for (key, gid) in scope["assignments"].as_object().into_iter().flatten() {
            if let (Some(local), Some(g)) = (key.strip_prefix("code:"), gid.as_str()) {
                if let Some(name) = names.get(g) {
                    let rank = scope["order"][g].as_array().and_then(|o| o.iter().position(|k| k == key.as_str())).unwrap_or(usize::MAX);
                    out.insert(local.to_string(), (name.to_string(), rank));
                }
            }
        }
    }
    out
}

/// Session id -> the user-made group it sits in (read with the app's records).
static GROUP_OF: Mutex<Option<std::collections::HashMap<String, (String, usize)>>> = Mutex::new(None);

/// Every session the desktop app knows, by CLI session id. Empty when the app is not installed.
fn app_sessions() -> std::collections::HashMap<String, AppInfo> {
    let app_dir = std::path::PathBuf::from(std::env::var("APPDATA").unwrap_or_default()).join("Claude");
    let root = app_dir.join("claude-code-sessions");
    // the signed-in account (its id only - only that field of config.json is used; its sign-in tokens are never touched)
    let account = std::fs::read_to_string(app_dir.join("config.json")).ok()
        .and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok())
        .and_then(|v| v["lastKnownAccountUuid"].as_str().map(String::from)).unwrap_or_default();
    let groups = user_groups(&std::fs::read_to_string(app_dir.join("claude_desktop_config.json")).unwrap_or_default(), &account);
    let mut local_ids: std::collections::HashMap<String, String> = std::collections::HashMap::new();
    let mut group_of = std::collections::HashMap::new();
    let mut out = std::collections::HashMap::new();
    // the app lists only the signed-in account's sessions (one folder per account); others stay out
    let has_account = !account.is_empty() && root.join(&account).is_dir();
    for a in std::fs::read_dir(root).into_iter().flatten().flatten() {
        if has_account && a.file_name().to_string_lossy() != account.as_str() {
            continue;
        }
        for b in std::fs::read_dir(a.path()).into_iter().flatten().flatten() {
            for f in std::fs::read_dir(b.path()).into_iter().flatten().flatten() {
                let name = f.file_name().to_string_lossy().to_string();
                if name.starts_with("local_") && name.ends_with(".json") {
                    if let Some((id, info)) = std::fs::read_to_string(f.path()).ok().and_then(|t| parse_app_session(&t)) {
                        if let Some(g) = groups.get(name.trim_end_matches(".json")) {
                            group_of.insert(id.clone(), g.clone());
                        }
                        local_ids.insert(id.clone(), name.trim_end_matches(".json").to_string());
                        out.insert(id, info);
                    }
                }
            }
        }
    }
    *GROUP_OF.lock().unwrap() = Some(group_of);
    *APP_LOCAL_IDS.lock().unwrap() = Some(local_ids);
    out
}

/// Each session's state as the app last summed it up (completed / review_ready / blocked), by id.
static STATUS: Mutex<Option<std::collections::HashMap<String, String>>> = Mutex::new(None);

/// The dot at the right of a sidebar row: waiting for you (blue), stuck (amber), or none.
pub fn status_dot(status: &str) -> Option<u32> {
    match status {
        "review_ready" => Some(0x257DE0), // sampled from the app
        "blocked" => Some(0xF2B04D),
        _ => None,
    }
}

/// Sessions the app has starred: they show under Pinned, with the ones pinned in this window.
static STARRED: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// Make the list say what the real app's sidebar says: its titles, its project folders, its pins,
/// newest activity first, archived ones left out. Sessions the app does not know keep their own details
/// and come after.
pub fn overlay(mut list: Vec<SessionInfo>, app: &std::collections::HashMap<String, AppInfo>, now: u64) -> (Vec<SessionInfo>, Vec<String>) {
    list.retain(|s| !app.get(&s.id).is_some_and(|a| a.archived));
    // the real sidebar lists the app's own sessions only; command-line sessions it does not know stay out,
    // except ones active in the last 2 hours (a session this window just started is not lost)
    if !app.is_empty() {
        list.retain(|s| app.contains_key(&s.id) || now.saturating_sub(s.modified) < 7200);
    }
    for s in &mut list {
        if let Some(a) = app.get(&s.id) {
            if !a.title.is_empty() {
                s.title = a.title.clone();
            }
            if !a.folder.is_empty() {
                s.cwd = a.folder.clone();
            }
            // the app orders by its own last-activity time
            if a.last > 0 {
                s.modified = a.last;
            }
        }
    }
    list.sort_by(|x, y| (app.contains_key(&y.id), y.modified).cmp(&(app.contains_key(&x.id), x.modified)));
    let starred = list.iter().filter(|s| app.get(&s.id).is_some_and(|a| a.starred)).map(|s| s.id.clone()).collect();
    (list, starred)
}

pub fn scan_sessions() -> Vec<SessionInfo> {
    let known: std::collections::HashMap<String, SessionInfo> = sessions_from_text(&std::fs::read_to_string(sessions_cache()).unwrap_or_default()).into_iter().map(|s| (s.id.clone(), s)).collect();
    let mut out = Vec::new();
    for d in std::fs::read_dir(projects_dir()).into_iter().flatten().flatten() {
        for f in std::fs::read_dir(d.path()).into_iter().flatten().flatten() {
            let p = f.path();
            if p.extension().and_then(|e| e.to_str()) != Some("jsonl") {
                continue;
            }
            let modified = f.metadata().and_then(|m| m.modified()).ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map(|d| d.as_secs()).unwrap_or(0);
            let id = p.file_stem().unwrap_or_default().to_string_lossy().to_string();
            match known.get(&id).filter(|k| k.modified == modified) {
                Some(k) => out.push(k.clone()),
                None => out.extend(read_session(&p, &id, modified)),
            }
        }
    }
    out.sort_by(|a, b| b.modified.cmp(&a.modified));
    let cache = sessions_cache();
    if let Some(dir) = cache.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let _ = std::fs::write(cache, sessions_to_text(&out));
    let app = app_sessions();
    *STATUS.lock().unwrap() = Some(app.iter().map(|(id, a)| (id.clone(), a.status.clone())).collect());
    *APP_MODES.lock().unwrap() = Some(app.iter().map(|(id, a)| (id.clone(), (a.effort.clone(), a.mode.clone()))).collect());
    *APP_GIT.lock().unwrap() = Some(app.iter().filter(|(_, a)| !a.git.is_empty()).map(|(id, a)| (id.clone(), a.git.clone())).collect());
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    let (out, starred) = overlay(out, &app, now);
    *STARRED.lock().unwrap() = starred;
    out
}

/// Where a session's history is kept, if it still exists.
fn session_file(id: &str) -> Option<std::path::PathBuf> {
    std::fs::read_dir(projects_dir()).into_iter().flatten().flatten().map(|d| d.path().join(format!("{id}.jsonl"))).find(|p| p.exists())
}

/// How much of a session's history file is read when it is opened.
const HISTORY_TAIL: u64 = 48 << 20;

fn load_history(info: &SessionInfo) -> Vec<Entry> {
    let p = session_file(&info.id);
    let mut log = Vec::new();
    let mut live = None;
    if let Some(p) = p {
        if let Ok(mut f) = std::fs::File::open(p) {
            // a history of hundreds of MB (pictures pasted in, long sessions) is read from its last
            // HISTORY_TAIL bytes only, starting at a whole line - opening it stays quick
            let len = f.metadata().map_or(0, |m| m.len());
            let mut skip_first = false;
            if len > HISTORY_TAIL {
                use std::io::Seek;
                let _ = f.seek(std::io::SeekFrom::Start(len - HISTORY_TAIL));
                skip_first = true;
                log.push(Entry::new(Kind::Assistant, "*Earlier messages of this long session are not shown here.*".to_string()));
            }
            for line in std::io::BufReader::new(f).lines().skip(if skip_first { 1 } else { 0 }).map_while(Result::ok) {
                if let Ok(v) = serde_json::from_str::<serde_json::Value>(&line) {
                    if v["isSidechain"] == true || v["type"] == "system" {
                        continue;
                    }
                    apply(&v, &mut log, &mut live, true);
                }
            }
        }
    }
    log
}

// ======================= the CLI process =======================

fn stop_proc() {
    if let Some(mut p) = PROC.lock().unwrap().take() {
        let _ = p.child.kill();
    }
    BUSY.store(false, Relaxed);
}

/// A `claude` command with this window's rules applied to `args` and the environment.
fn cli(args: &mut Vec<String>) -> std::process::Command {
    // Use the Claude plan when the tool is signed in to one: leave out the user settings file (on this
    // PC it redirects the tool to another provider with an API key) and any ANTHROPIC_* variables, so
    // the tool falls back to its own Claude sign-in. No key or token is read or copied by this window.
    // ponytail: this also drops the user file's permission rules and hooks for these sessions; if that
    // matters, pass a --settings file with everything but its env block instead
    let creds = std::path::PathBuf::from(std::env::var("USERPROFILE").unwrap_or_default()).join(".claude").join(".credentials.json");
    let plan = plan_signed_in(&std::fs::read_to_string(creds).unwrap_or_default());
    if plan {
        args.extend(["--setting-sources".into(), "project,local".into()]);
    }
    let mut cmd = std::process::Command::new(claude_exe());
    if plan {
        for (k, _) in std::env::vars_os() {
            if k.to_string_lossy().to_ascii_uppercase().starts_with("ANTHROPIC_") {
                cmd.env_remove(k);
            }
        }
    }
    // started from inside another Claude Code session (a terminal it opened, a test): do not hand
    // that session's own variables to our helper - with them it exits without answering
    let names: Vec<String> = std::env::vars_os().map(|(k, _)| k.to_string_lossy().into_owned()).collect();
    for k in inherited_session_vars(&names) {
        cmd.env_remove(k);
    }
    cmd
}

fn ensure_proc() -> bool {
    let mut g = PROC.lock().unwrap();
    if let Some(p) = g.as_mut() {
        if p.child.try_wait().ok().flatten().is_none() {
            return true;
        }
    }
    use std::os::windows::process::CommandExt;
    let s = settings();
    let mut args: Vec<String> = ["-p", "--input-format", "stream-json", "--output-format", "stream-json", "--verbose", "--include-partial-messages", "--permission-prompts", "host"]
        .iter()
        .map(|x| x.to_string())
        .collect();
    args.extend(["--permission-mode".into(), s.mode.clone(), "--effort".into(), s.effort.clone()]);
    if !s.model.is_empty() {
        args.extend(["--model".into(), s.model.clone()]);
    }
    // resume the session - unless its history has been deleted meanwhile: then start a new one
    // (the CLI would just exit, and the message would vanish without a word)
    match s.session.as_ref().filter(|id| session_file(id).is_some()) {
        Some(id) => args.extend(["--resume".into(), id.clone()]),
        None if s.session.is_some() => set_settings(|s| s.session = None),
        None => {}
    }
    if REMOTE.load(Relaxed) {
        // the session joins Remote Control (claude.ai/code, the mobile app) under its title
        args.push("--remote-control".into());
        args.push(SESSIONS.lock().unwrap().iter().find(|x| Some(&x.id) == s.session.as_ref()).map(|x| x.title.clone()).unwrap_or_else(|| "Rust UI".into()));
    }
    let mut cmd = cli(&mut args);
    let child = cmd
        .args(&args)
        .current_dir(&s.folder)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .creation_flags(0x0800_0000)
        .spawn();
    let Ok(mut child) = child else {
        LOG.lock().unwrap().push(Entry::new(Kind::Info, "Couldn't start Claude Code (claude.exe)."));
        return false;
    };
    let out = child.stdout.take().unwrap();
    let stdin = child.stdin.take().unwrap();
    std::thread::spawn(move || {
        for line in std::io::BufReader::new(out).lines().map_while(Result::ok) {
            if let Ok(v) = serde_json::from_str::<serde_json::Value>(&line) {
                let is_result = v["type"] == "result";
                let changed = apply(&v, &mut LOG.lock().unwrap(), &mut LIVE.lock().unwrap(), false);
                if v["type"] == "control_request" {
                    attention("Claude is waiting for your answer."); // a question or permission waits for you
                }
                if is_result {
                    BUSY.store(false, Relaxed);
                    REPORT_ASKED.lock().unwrap().clear(); // the context changed: read the report again
                    if QUEUE.lock().unwrap().is_empty() {
                        attention("Claude finished replying.");
                    }
                    // the next queued message (Ctrl+Enter) goes now
                    let next = { let mut q = QUEUE.lock().unwrap(); (!q.is_empty()).then(|| q.remove(0)) };
                    if let Some(t) = next {
                        send(t);
                    }
                }
                if changed || is_result {
                    notify();
                }
            }
        }
        // the CLI went away while a reply was still expected: say so instead of waiting forever
        if BUSY.swap(false, Relaxed) {
            LOG.lock().unwrap().push(Entry::new(Kind::Info, "Claude Code stopped before it replied. Send the message again to restart it."));
        }
        notify();
    });
    *g = Some(Proc { stdin, child });
    true
}

fn write_line(v: serde_json::Value) -> bool {
    let mut g = PROC.lock().unwrap();
    match g.as_mut() {
        Some(p) => writeln!(p.stdin, "{v}").and_then(|_| p.stdin.flush()).is_ok(),
        None => false,
    }
}

/// Standard base64 (for pictures sent inside a message).
/// Standard base64 back to bytes (padding and line breaks allowed). None if it is not base64.
pub fn unbase64(s: &str) -> Option<Vec<u8>> {
    let val = |c: u8| -> Option<u32> {
        Some(match c { b'A'..=b'Z' => c - b'A', b'a'..=b'z' => c - b'a' + 26, b'0'..=b'9' => c - b'0' + 52, b'+' => 62, b'/' => 63, _ => return None } as u32)
    };
    let bytes: Vec<u8> = s.bytes().filter(|c| !c.is_ascii_whitespace() && *c != b'=').collect();
    let mut out = Vec::with_capacity(bytes.len() * 3 / 4);
    for c in bytes.chunks(4) {
        let n = c.iter().try_fold(0u32, |acc, b| Some(acc << 6 | val(*b)?))? << (6 * (4 - c.len()));
        let k = match c.len() { 4 => 3, 3 => 2, 2 => 1, _ => return None };
        out.extend_from_slice(&n.to_be_bytes()[1..1 + k]);
    }
    Some(out)
}

/// Decoded picture thumbnails by a key of the base64 text (its length and ends), and the ones being decoded.
static THUMBS: Mutex<Option<std::collections::HashMap<(usize, u64), (u32, u32, std::sync::Arc<Vec<u8>>)>>> = Mutex::new(None);
static THUMBS_BUSY: Mutex<Option<std::collections::HashSet<(usize, u64)>>> = Mutex::new(None);
/// Set when a thumbnail finishes, so the conversation is laid out again with it.
static THUMBS_NEW: AtomicBool = AtomicBool::new(false);

fn thumb_key(b64: &str) -> (usize, u64) {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    b64.get(..256).unwrap_or(b64).hash(&mut h);
    b64.get(b64.len().saturating_sub(256)..).unwrap_or("").hash(&mut h);
    (b64.len(), h.finish())
}

/// A PNG's pixel size from its header (no decoding).
pub fn png_size(bytes: &[u8]) -> Option<(u32, u32)> {
    if bytes.len() < 24 || &bytes[1..4] != b"PNG" {
        return None;
    }
    Some((u32::from_be_bytes(bytes[16..20].try_into().ok()?), u32::from_be_bytes(bytes[20..24].try_into().ok()?)))
}

/// Fit w x h inside 240 x 160, as the thumbnails are drawn.
pub fn fit_thumb(w: u32, h: u32) -> (u32, u32) {
    let s = (240.0 / w.max(1) as f32).min(160.0 / h.max(1) as f32).min(1.0);
    (((w as f32 * s).round() as u32).max(1), ((h as f32 * s).round() as u32).max(1))
}

/// A picture's thumbnail for the conversation: (w, h, pixels when decoded). An undecoded one starts
/// decoding on a worker thread; the conversation is laid out again when it is ready.
fn thumb_for(b64: &str) -> Option<(u32, u32, Option<std::sync::Arc<Vec<u8>>>)> {
    let key = thumb_key(b64);
    if let Some((w, h, px)) = THUMBS.lock().unwrap().as_ref().and_then(|m| m.get(&key).cloned()) {
        return Some((w, h, Some(px)));
    }
    // the size from the header (pictures without one are decoded here, as before)
    let head = unbase64(b64.get(..64).unwrap_or(b64)).unwrap_or_default();
    let Some((w, h)) = png_size(&head).map(|(w, h)| fit_thumb(w, h)) else {
        let (w, h, px) = picture_thumb(&unbase64(b64)?, 240, 160)?;
        let px = std::sync::Arc::new(px);
        THUMBS.lock().unwrap().get_or_insert_with(Default::default).insert(key, (w, h, px.clone()));
        return Some((w, h, Some(px)));
    };
    if THUMBS_BUSY.lock().unwrap().get_or_insert_with(Default::default).insert(key) {
        let data = b64.to_string();
        std::thread::spawn(move || {
            unsafe { let _ = windows::Win32::System::Com::CoInitializeEx(None, windows::Win32::System::Com::COINIT_MULTITHREADED); }
            if let Some((w, h, px)) = unbase64(&data).and_then(|b| picture_thumb(&b, 240, 160)) {
                THUMBS.lock().unwrap().get_or_insert_with(Default::default).insert(key, (w, h, std::sync::Arc::new(px)));
                THUMBS_NEW.store(true, Relaxed);
                notify();
            }
        });
    }
    Some((w, h, None))
}

/// A picture's bytes as a thumbnail that fits max_w x max_h: (w, h, premultiplied BGRA).
fn picture_thumb(bytes: &[u8], max_w: u32, max_h: u32) -> Option<(u32, u32, Vec<u8>)> {
    use windows::Win32::Graphics::Imaging::*;
    use windows::Win32::System::Com::*;
    unsafe {
        let wic: IWICImagingFactory = CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER).ok()?;
        let stream = wic.CreateStream().ok()?;
        stream.InitializeFromMemory(bytes).ok()?;
        let dec = wic.CreateDecoderFromStream(&stream, std::ptr::null(), WICDecodeMetadataCacheOnDemand).ok()?;
        let frame = dec.GetFrame(0).ok()?;
        let (mut w, mut h) = (0u32, 0u32);
        frame.GetSize(&mut w, &mut h).ok()?;
        let (tw, th) = crate::clip::fit(w, h, max_w, max_h);
        let sc = wic.CreateBitmapScaler().ok()?;
        sc.Initialize(&frame, tw, th, WICBitmapInterpolationModeFant).ok()?;
        let conv = wic.CreateFormatConverter().ok()?;
        conv.Initialize(&sc, &GUID_WICPixelFormat32bppPBGRA, WICBitmapDitherTypeNone, None, 0.0, WICBitmapPaletteTypeCustom).ok()?;
        let mut px = vec![0u8; (tw * th * 4) as usize];
        conv.CopyPixels(std::ptr::null(), tw * 4, &mut px).ok()?;
        Some((tw, th, px))
    }
}

pub fn base64(data: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for c in data.chunks(3) {
        let n = (c[0] as u32) << 16 | (*c.get(1).unwrap_or(&0) as u32) << 8 | *c.get(2).unwrap_or(&0) as u32;
        for k in 0..4 {
            out.push(if k <= c.len() { T[(n >> (18 - 6 * k) & 63) as usize] as char } else { '=' });
        }
    }
    out
}

/// What a typed message becomes: the text to show in the bubble, and the content blocks to send.
/// Every `@path` (or `@"path with spaces"`) that names a picture `read` can load is sent as a real
/// image block and shown as "[image: name]"; other @mentions stay in the text for the CLI to resolve.
pub fn message_content(text: &str, read: impl Fn(&str) -> Option<Vec<u8>>) -> (String, serde_json::Value) {
    let mut shown = String::new();
    let mut blocks = Vec::new();
    let mut rest = text;
    while let Some(at) = rest.find('@') {
        let after = &rest[at + 1..];
        let (path, used) = match after.strip_prefix('"').and_then(|q| q.find('"').map(|end| (&q[..end], end + 2))) {
            Some(quoted) => quoted,
            None => {
                let end = after.find(char::is_whitespace).unwrap_or(after.len());
                (&after[..end], end)
            }
        };
        let ext = path.rsplit('.').next().unwrap_or("").to_ascii_lowercase();
        let media = match ext.as_str() {
            "png" => Some("image/png"),
            "jpg" | "jpeg" => Some("image/jpeg"),
            "gif" => Some("image/gif"),
            "webp" => Some("image/webp"),
            _ => None,
        };
        shown.push_str(&rest[..at]);
        match media.and_then(|m| read(path).map(|bytes| (m, bytes))) {
            Some((m, bytes)) => {
                blocks.push(serde_json::json!({ "type": "image", "source": { "type": "base64", "media_type": m, "data": base64(&bytes) } }));
                shown.push_str(&format!("[image: {}]", path.rsplit(['\\', '/']).next().unwrap_or(path)));
            }
            None => shown.push_str(&rest[at..at + 1 + used]),
        }
        rest = &rest[at + 1 + used..];
    }
    shown.push_str(rest);
    blocks.push(serde_json::json!({ "type": "text", "text": shown }));
    (shown, serde_json::Value::Array(blocks))
}

fn send(text: String) {
    if text.trim().is_empty() {
        return;
    }
    // pictures up to 5 MB go along as images
    let (text, content) = message_content(&text, |p| std::fs::read(p).ok().filter(|b| b.len() <= 5_000_000));
    let mut e = Entry::new(Kind::User, text.clone());
    e.images = content.as_array().into_iter().flatten().filter(|b| b["type"] == "image").filter_map(|b| b["source"]["data"].as_str().map(String::from)).collect();
    LOG.lock().unwrap().push(e);
    *IDLE_SINCE.lock().unwrap() = Some(std::time::Instant::now());
    notify();
    std::thread::spawn(move || {
        if !ensure_proc() {
            notify();
            return;
        }
        BUSY.store(true, Relaxed);
        BUSY_SINCE.store(unsafe { windows::Win32::System::SystemInformation::GetTickCount64() }, Relaxed);
        STREAM_CHARS.store(0, Relaxed);
        let ok = write_line(serde_json::json!({ "type": "user", "message": { "role": "user", "content": content } }));
        if !ok {
            stop_proc();
            LOG.lock().unwrap().push(Entry::new(Kind::Info, "Lost the Claude Code process; send again to restart it."));
        }
        notify();
    });
}

/// Answer a permission prompt.
fn answer(i: usize, allow: bool) {
    let e = {
        let mut log = LOG.lock().unwrap();
        let Some(e) = log.get_mut(i) else { return };
        if e.kind != Kind::Permission {
            return;
        }
        let snapshot = e.clone();
        e.kind = Kind::Info;
        e.text = match (e.tool.as_str(), allow) {
            ("ExitPlanMode", true) => "Plan approved".into(),
            ("ExitPlanMode", false) => "Kept planning".into(),
            ("AskUserQuestion", false) => "Question skipped".into(),
            _ => format!("{} {}", if allow { "Allowed" } else { "Denied" }, e.tool),
        };
        snapshot
    };
    let input: serde_json::Value = serde_json::from_str(&e.input).unwrap_or(serde_json::json!({}));
    let response = if allow {
        serde_json::json!({ "behavior": "allow", "updatedInput": input })
    } else {
        serde_json::json!({ "behavior": "deny", "message": match e.tool.as_str() {
            "ExitPlanMode" => "The user wants to keep planning. Do not start yet.",
            "AskUserQuestion" => "The user skipped the question.",
            _ => "The user denied this.",
        } })
    };
    write_line(serde_json::json!({ "type": "control_response", "response": { "subtype": "success", "request_id": e.request_id, "response": response } }));
    notify();
}

fn pick_option(i: usize, k: usize) {
    let done = {
        let mut log = LOG.lock().unwrap();
        let Some(e) = log.get_mut(i) else { return };
        if e.kind != Kind::Permission {
            return;
        }
        let input: serde_json::Value = serde_json::from_str(&e.input).unwrap_or_default();
        let Some(label) = input["questions"][e.picks.len()]["options"][k]["label"].as_str() else { return };
        e.picks.push(label.to_string());
        if question_card(&input, &e.picks).is_some() {
            None
        } else {
            e.kind = Kind::Info;
            e.text = format!("Answered: {}", e.picks.join(", "));
            Some((e.request_id.clone(), question_answer(&input, &e.picks)))
        }
    };
    if let Some((id, input)) = done {
        write_line(serde_json::json!({ "type": "control_response", "response": { "subtype": "success", "request_id": id, "response": { "behavior": "allow", "updatedInput": input } } }));
    }
    notify();
}

fn interrupt() {
    LOG.lock().unwrap().push(Entry::new(Kind::Info, "Interrupted. Tell Claude what to do instead."));
    write_line(serde_json::json!({ "type": "control_request", "request_id": format!("stop-{}", std::process::id()), "request": { "subtype": "interrupt" } }));
}

// ======================= UI state =======================

#[derive(Clone, Copy, PartialEq, Debug)]
enum Act {
    New,
    Search,
    Session(usize),
    Group(usize, bool), // tool group start index, expanded?
    Allow(usize),
    Pick(usize, usize),
    Deny(usize),
    Send,
    Stop,
    Attach,
    Mic,
    Compact,
    CreatePr,
    LiveOutput(usize), // a background command's output file, in the Rust Notepad      // the Changes header's "Create PR" button
    Remote,
    CopyMsg(usize),
    CopyCode(usize),
    ToBottom,
    SettingsAct(usize),
    Model,
    Effort,
    Mode,
    Folder,
    Panel,
    Link(usize), // a link in a reply (index into Ui::links)
    Fold(usize), // a sidebar group heading (index into Ui::group_names): fold or unfold it
    Output(usize), // a file in the Outputs list (index into Ui::outputs): open it
    PaneClose,     // the x of a docked pane
    PaneFull,      // its expand button
    PaneUp,        // Files pane: the parent folder
    PaneRow(usize), // Files pane: an entry (index into Ui::pane_files)
    MoreOutputs,   // "Show more" / "Show less" under the Outputs list
    ChangesRow,    // the Changes line: opens the diff pane
    DiffOpen(usize), // Changes pane: open that file
    MemFold,         // the Context panel's "Memory files" fold
    PageItem(usize), // a row on the Scheduled / Plugins page
    PageBg,          // the page itself: clicks there do nothing
    CtxPart(u8),     // a Context row's name: hover lists its parts (0 skills, 1 memory, 2 MCP tools, 3 MCP servers)
    MemFile(usize),  // ...one of them: open it
    FindPrev,
    FindNext,
    FindClose,
    Web(u8),  // claude.ai pages the CLI doesn't cover
    Tool(u8), // top-right tools: terminal, diff, browser, folder, more
    Gear, // the settings button in the account row
    TitleMenu,      // the chevron after the session title
    RowMenu(usize), // the "..." on a hovered session row
    SideToggle, // the panel button at the top left: hide / show the session sidebar
    Min,
    Max,
    Close,
}

/// The hover text of a button (None: no tip).
fn tip_for(a: Act) -> Option<&'static str> {
    Some(match a {
        Act::Tool(0) => "Terminal",
        Act::Tool(1) => "Changes",
        Act::Tool(2) => "Preview",
        Act::Tool(3) => "Files",
        Act::Tool(_) => "More",
        Act::Panel => "Environment panel",
        Act::New => "New session (Ctrl+N)",
        Act::Search => "Search sessions (Ctrl+K)",
        Act::Attach => "Attach files",
        Act::Mic => "Voice typing (Win+H)",
        Act::Gear => "Settings",
        Act::SideToggle => "Show / hide the sidebar",
        Act::ToBottom => "Scroll to the latest",
        Act::CopyMsg(_) => "Copy",
        Act::CopyCode(_) => "Copy code",
        Act::Compact => "Compact this session now",
        Act::LiveOutput(_) => "Open what this command has written so far",
        Act::CreatePr => "Ask Claude to open a pull request with these changes",
        Act::Remote => "Remote Control",
        Act::Model => "Model",
        Act::Effort => "Effort",
        Act::Mode => "Permission mode (Shift+Tab)",
        Act::Send => "Send (Enter)",
        Act::Stop => "Stop (Esc)",
        Act::Min => "Minimize",
        Act::Max => "Maximize",
        Act::Close => "Close",
        _ => return None,
    })
}

#[derive(Default)]
struct Ui {
    scroll: f32,
    stick: bool,
    glide: Option<(f32, f32)>, // wheel glide: (goal, the value set last tick - draw clamping it ends the glide)
    hits: Vec<(D2D_RECT_F, Act)>,
    links: Vec<String>, // addresses of the links on screen, for Act::Link
    hover_msg: Option<usize>, // the message under the mouse: it shows a copy button
    msgs: Vec<(D2D_RECT_F, String)>, // the messages on screen and their text, for right-click > Copy
    codes: Vec<String>, // code blocks on screen, for Act::CopyCode
    side_scroll: f32, // how far the session list is scrolled
    items: Vec<(Item, f32)>,                             // the conversation, laid out
    items_key: Option<(usize, usize, u32, usize, usize)>, // what `items` was laid out for
    folded: std::collections::HashSet<String>, // sidebar groups folded shut, by name
    outputs: Vec<String>, // the files in the Outputs list, for Act::Output
    pane: Option<Pane>,              // a docked pane open in place of the right-hand panel
    pane_dir: String,                // Files pane: the folder shown
    pane_files: Vec<(String, bool)>, // ...and its entries (name, is a folder)
    pane_scroll: f32,
    more_outputs: bool,   // the Outputs list is showing everything
    group_names: Vec<String>,                  // the groups on screen, for Act::Fold
    hover: Option<Act>,
    expanded: std::collections::HashSet<usize>,
    selected: Option<usize>,
    filter: String,
    panel: bool,
    anim: u32,
    gfx: Option<Gfx>,
}

thread_local! {
    static UI: RefCell<Ui> = RefCell::new(Ui { stick: true, panel: true, folded: saved_folded(), ..Default::default() });
}

struct Gfx {
    rt: ID2D1DCRenderTarget,
    dw: IDWriteFactory,
    body: IDWriteTextFormat,
    mono: IDWriteTextFormat,
    small: IDWriteTextFormat,
    side: IDWriteTextFormat,
    head: IDWriteTextFormat,
    #[allow(dead_code)]
    icon: IDWriteTextFormat,
    icon10: IDWriteTextFormat,
}

unsafe fn make_gfx() -> windows::core::Result<Gfx> {
    let f: ID2D1Factory = D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None)?;
    let props = D2D1_RENDER_TARGET_PROPERTIES {
        pixelFormat: D2D1_PIXEL_FORMAT { format: DXGI_FORMAT_B8G8R8A8_UNORM, alphaMode: D2D1_ALPHA_MODE_IGNORE }, r#type: crate::flyout::rt_type(),
        ..Default::default()
    };
    let rt = f.CreateDCRenderTarget(&props)?;
    crate::flyout::crisp_text(&rt);
    // an opaque window, so ClearType works here: the same crisp text Chromium draws in the real app
    rt.SetTextAntialiasMode(D2D1_TEXT_ANTIALIAS_MODE_CLEARTYPE);
    let dw: IDWriteFactory = DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED)?;
    let fmt = |name: PCWSTR, size: f32, weight: DWRITE_FONT_WEIGHT, wrap: bool| -> windows::core::Result<IDWriteTextFormat> {
        let t = dw.CreateTextFormat(name, None, weight, DWRITE_FONT_STYLE_NORMAL, DWRITE_FONT_STRETCH_NORMAL, size, w!("en-us"))?;
        t.SetWordWrapping(if wrap { DWRITE_WORD_WRAPPING_WRAP } else { DWRITE_WORD_WRAPPING_NO_WRAP })?;
        if !wrap {
            let trim = DWRITE_TRIMMING { granularity: DWRITE_TRIMMING_GRANULARITY_CHARACTER, ..Default::default() };
            t.SetTrimming(&trim, &dw.CreateEllipsisTrimmingSign(&t)?)?;
            t.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER)?;
        }
        Ok(t)
    };
    let ui = w!("Segoe UI");
    let n = DWRITE_FONT_WEIGHT_NORMAL;
    let icon = fmt(w!("Segoe Fluent Icons"), 16.0, n, false)?;
    icon.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_CENTER)?;
    let icon10 = fmt(w!("Segoe Fluent Icons"), 10.0, n, false)?;
    icon10.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_CENTER)?;
    Ok(Gfx {
        body: fmt(ui, 15.0, n, true)?,
        mono: fmt(w!("Cascadia Mono"), 13.0, n, true)?,
        small: fmt(ui, 13.0, n, false)?,
        side: fmt(ui, 14.0, n, false)?,
        head: fmt(ui, 14.0, DWRITE_FONT_WEIGHT_SEMI_BOLD, false)?,
        icon,
        icon10,
        dw,
        rt,
    })
}

// ----- markdown (the subset the app renders most): **bold**, `code`, ``` blocks, # headings, lists -----

#[cfg(test)]
pub fn blocks(md: &str) -> Vec<(bool, String)> {
    blocks_lang(md).into_iter().map(|(c, t, _)| (c, t)).collect()
}

/// `blocks`, with each code block's language from its fence ("```rust" -> "rust").
pub fn blocks_lang(md: &str) -> Vec<(bool, String, String)> {
    let mut out = Vec::new();
    let mut code = false;
    let mut cur = String::new();
    let mut lang = String::new();
    for line in md.lines() {
        if let Some(rest) = line.trim_start().strip_prefix("```") {
            if !cur.trim().is_empty() {
                out.push((code, cur.trim_end_matches('\n').to_string(), if code { lang.clone() } else { String::new() }));
            }
            cur.clear();
            code = !code;
            if code {
                lang = rest.trim().split_whitespace().next().unwrap_or("").to_lowercase();
            }
            continue;
        }
        cur.push_str(line);
        cur.push('\n');
    }
    if !cur.trim().is_empty() {
        out.push((code, cur.trim_end_matches('\n').to_string(), if code { lang } else { String::new() }));
    }
    out
}

/// What a stretch of code is, for its colour.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Tok { Keyword, Str, Comment, Number }

/// Simple syntax colouring for the common languages: keywords, strings, comments, numbers, as
/// (start, length, kind) in UTF-16 units. ponytail: a word-level scanner, not a parser; good enough
/// for reading, wrong on rare edge cases (raw strings, nested comments).
pub fn highlight(code: &str, lang: &str) -> Vec<(u32, u32, Tok)> {
    let kw: &[&str] = match lang {
        "rust" | "rs" => &["fn", "let", "mut", "pub", "use", "mod", "struct", "enum", "impl", "trait", "match", "if", "else", "for", "while", "loop", "return", "self", "Self", "const", "static", "unsafe", "async", "await", "move", "ref", "in", "as", "where", "type", "crate", "super", "true", "false", "Some", "None", "Ok", "Err", "dyn", "break", "continue"],
        "python" | "py" => &["def", "class", "import", "from", "return", "if", "elif", "else", "for", "while", "in", "not", "and", "or", "is", "None", "True", "False", "with", "as", "try", "except", "finally", "raise", "lambda", "yield", "pass", "break", "continue", "global", "async", "await", "self"],
        "js" | "javascript" | "ts" | "typescript" | "jsx" | "tsx" | "json" => &["function", "const", "let", "var", "return", "if", "else", "for", "while", "import", "export", "from", "class", "new", "this", "true", "false", "null", "undefined", "async", "await", "try", "catch", "throw", "typeof", "interface", "type", "extends", "default", "of", "in"],
        "powershell" | "ps1" | "pwsh" | "ps" => &["function", "param", "if", "else", "elseif", "foreach", "for", "while", "return", "try", "catch", "finally", "throw", "switch", "in", "true", "false", "null"],
        "bash" | "sh" | "shell" | "zsh" => &["if", "then", "else", "elif", "fi", "for", "do", "done", "while", "case", "esac", "function", "return", "export", "local", "in", "echo", "cd"],
        "c" | "cpp" | "c++" | "h" | "cs" | "csharp" | "java" | "go" => &["int", "char", "void", "return", "if", "else", "for", "while", "struct", "class", "public", "private", "static", "const", "new", "true", "false", "null", "nullptr", "func", "package", "import", "using", "namespace", "var", "string", "bool", "include"],
        _ => &[],
    };
    let hash_comments = matches!(lang, "python" | "py" | "powershell" | "ps1" | "pwsh" | "ps" | "bash" | "sh" | "shell" | "zsh" | "toml" | "yaml" | "yml");
    let chars: Vec<char> = code.chars().collect();
    let mut pos16 = Vec::with_capacity(chars.len() + 1); // UTF-16 offset of each char
    let mut acc = 0u32;
    for c in &chars { pos16.push(acc); acc += c.len_utf16() as u32; }
    pos16.push(acc);
    let mut out = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        let start = i;
        let line_comment = (c == '/' && chars.get(i + 1) == Some(&'/')) || (c == '#' && hash_comments) || (c == '-' && chars.get(i + 1) == Some(&'-') && lang == "sql");
        if line_comment {
            while i < chars.len() && chars[i] != '\n' { i += 1; }
            out.push((pos16[start], pos16[i] - pos16[start], Tok::Comment));
        } else if c == '/' && chars.get(i + 1) == Some(&'*') {
            i += 2;
            while i + 1 < chars.len() && !(chars[i] == '*' && chars[i + 1] == '/') { i += 1; }
            i = (i + 2).min(chars.len());
            out.push((pos16[start], pos16[i] - pos16[start], Tok::Comment));
        } else if c == '"' || c == '\'' || c == '`' {
            i += 1;
            while i < chars.len() && chars[i] != c && chars[i] != '\n' {
                if chars[i] == '\\' { i += 1; }
                i += 1;
            }
            i = (i + 1).min(chars.len());
            // a lone apostrophe in Rust is a lifetime, not a string
            if !(c == '\'' && matches!(lang, "rust" | "rs") && pos16[i] - pos16[start] > 4) {
                out.push((pos16[start], pos16[i] - pos16[start], Tok::Str));
            } else {
                i = start + 1;
            }
        } else if c.is_ascii_digit() && (start == 0 || !(chars[start - 1].is_alphanumeric() || chars[start - 1] == '_')) {
            while i < chars.len() && (chars[i].is_ascii_alphanumeric() || chars[i] == '.' || chars[i] == '_') { i += 1; }
            out.push((pos16[start], pos16[i] - pos16[start], Tok::Number));
        } else if c.is_alphabetic() || c == '_' || c == '$' {
            i += 1; // the first character is part of the word: a '$' the loop below would not step over
            while i < chars.len() && (chars[i].is_alphanumeric() || chars[i] == '_' || chars[i] == '-' && lang.starts_with("p")) { i += 1; }
            let word: String = chars[start..i].iter().collect();
            if kw.contains(&word.as_str()) || (matches!(lang, "powershell" | "ps1" | "pwsh" | "ps") && word.starts_with('$')) {
                out.push((pos16[start], pos16[i] - pos16[start], Tok::Keyword));
            }
        } else {
            i += 1;
        }
    }
    out
}

/// A stretch of prose: ordinary text, or a markdown table (rows of cells, the first row is the header).
#[derive(Debug, PartialEq)]
pub enum Seg {
    Text(String),
    Table(Vec<Vec<String>>, Vec<Align>),
}

/// A table column's alignment from its `|:--|:-:|--:|` rule.
#[derive(Debug, PartialEq, Clone, Copy)]
pub enum Align { Left, Center, Right }

/// Each column's alignment from the rule line under a table's header.
pub fn aligns(rule: &str) -> Vec<Align> {
    rule.trim().trim_start_matches('|').trim_end_matches('|').split('|').map(|c| {
        let c = c.trim();
        match (c.starts_with(':'), c.ends_with(':') && c.len() > 1) {
            (true, true) => Align::Center,
            (false, true) => Align::Right,
            _ => Align::Left,
        }
    }).collect()
}

/// Split prose into text and tables. A table is a line starting with `|`, then a `|---|---|` line, then more `|` lines.
pub fn tables(text: &str) -> Vec<Seg> {
    let cells = |l: &str| -> Vec<String> { l.trim().trim_start_matches('|').trim_end_matches('|').split('|').map(|c| c.trim().to_string()).collect() };
    let is_row = |l: &str| l.trim_start().starts_with('|');
    let is_rule = |l: &str| is_row(l) && l.contains('-') && l.chars().all(|c| matches!(c, '|' | '-' | ':' | ' '));
    let lines: Vec<&str> = text.lines().collect();
    let (mut out, mut prose, mut i) = (Vec::new(), String::new(), 0);
    while i < lines.len() {
        if is_row(lines[i]) && lines.get(i + 1).is_some_and(|l| is_rule(l)) {
            if !prose.trim().is_empty() {
                out.push(Seg::Text(prose.trim_end_matches('\n').to_string()));
            }
            prose.clear();
            let mut rows = vec![cells(lines[i])];
            let align = aligns(lines[i + 1]);
            i += 2;
            while i < lines.len() && is_row(lines[i]) {
                rows.push(cells(lines[i]));
                i += 1;
            }
            out.push(Seg::Table(rows, align));
        } else {
            prose.push_str(lines[i]);
            prose.push('\n');
            i += 1;
        }
    }
    if !prose.trim().is_empty() {
        out.push(Seg::Text(prose.trim_end_matches('\n').to_string()));
    }
    out
}

/// Column widths for a table whose columns would naturally be `natural` wide, inside `width`:
/// as they are if they fit, otherwise shrunk in proportion (never under 60).
pub fn column_widths(natural: &[f32], width: f32) -> Vec<f32> {
    let total: f32 = natural.iter().sum();
    if total <= width {
        return natural.to_vec();
    }
    natural.iter().map(|n| (n * width / total).max(60.0)).collect()
}

/// How a stretch of reply text is styled.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Style {
    Code,
    Bold,
    Italic,
    Link,
    H1,
    H2,
    H3,
    Quote,
    Strike,
}

// private one-character markers that `lines` wraps headings and quotes in, so `inline` can style them
const M_H1: char = '\u{11}';
const M_H2: char = '\u{12}';
const M_H3: char = '\u{13}';
const M_QUOTE: char = '\u{14}';

/// Line-level markdown -> the text `inline` takes: headings and quotes get their markers, list
/// items their bullets (nested ones indented), a rule becomes a line.
pub fn lines(md: &str) -> String {
    md.lines()
        .map(|l| {
            let body = l.trim_start();
            let depth = (l.len() - body.len()) / 2;
            let pad = "\u{a0}\u{a0}\u{a0}\u{a0}".repeat(depth);
            if let Some(h) = body.strip_prefix('#') {
                let level = 1 + h.chars().take_while(|c| *c == '#').count();
                let m = [M_H1, M_H2, M_H3][level.min(3) - 1];
                format!("{m}{}{m}", h.trim_start_matches('#').trim().replace("**", ""))
            } else if let Some(x) = body.strip_prefix("- [ ] ").or(body.strip_prefix("* [ ] ")) {
                format!("{pad}\u{2610} {x}") // a task list item: empty box
            } else if let Some(x) = body.strip_prefix("- [x] ").or(body.strip_prefix("- [X] ")).or(body.strip_prefix("* [x] ")) {
                format!("{pad}\u{2611} {x}") // ticked box
            } else if let Some(x) = body.strip_prefix("- ").or(body.strip_prefix("* ")) {
                format!("{pad}{} {x}", if depth == 0 { '\u{2022}' } else { '\u{25e6}' })
            } else if let Some(q) = body.strip_prefix('>') {
                format!("{M_QUOTE}{}{M_QUOTE}", q.trim_start())
            } else if body.len() >= 3 && (body.chars().all(|c| c == '-') || body.chars().all(|c| c == '*')) {
                "\u{2500}".repeat(24)
            } else if depth > 0 && body.chars().next().is_some_and(|c| c.is_ascii_digit()) {
                format!("{pad}{body}") // a nested numbered item keeps its indent
            } else {
                l.to_string()
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Strip inline markers; return the plain text and (start, length, style) runs in UTF-16 units.
/// Handles **bold**, `code`, *italic*, [text](link) and the heading / quote markers from `lines`.
#[cfg(test)]
pub fn inline(s: &str) -> (String, Vec<(u32, u32, Style)>) {
    let (text, runs, _) = inline_links(s);
    (text, runs)
}

/// `inline`, plus where each link goes (in the order of its Link runs).
pub fn inline_links(s: &str) -> (String, Vec<(u32, u32, Style)>, Vec<String>) {
    let mut out = String::new();
    let mut runs = Vec::new();
    let mut urls = Vec::new();
    let mut rest = s;
    let u16len = |x: &str| x.encode_utf16().count() as u32;
    while !rest.is_empty() {
        let c = rest.chars().next().unwrap();
        // ![alt](url): a picture by address - shown as a link to it
        if c == '!' && rest[1..].starts_with('[') {
            if let Some((alt, after)) = rest[2..].split_once("](") {
                if let (false, Some(close)) = (alt.contains('\n'), after.find(')')) {
                    let label = format!("[image: {}]", if alt.is_empty() { "picture" } else { alt });
                    runs.push((u16len(&out), u16len(&label), Style::Link));
                    urls.push(after[..close].trim().to_string());
                    out.push_str(&label);
                    rest = &after[close + 1..];
                    continue;
                }
            }
        }
        // [text](url): show the text
        if c == '[' {
            if let Some((text, after)) = rest[1..].split_once("](") {
                if let (false, Some(close)) = (text.contains('\n') || text.contains('['), after.find(')')) {
                    runs.push((u16len(&out), u16len(text), Style::Link));
                    urls.push(after[..close].trim().to_string());
                    out.push_str(text);
                    rest = &after[close + 1..];
                    continue;
                }
            }
        }
        let (marker, style) = match c {
            '*' if rest.starts_with("**") => ("**", Style::Bold),
            '~' if rest.starts_with("~~") => ("~~", Style::Strike),
            '*' => ("*", Style::Italic),
            '`' => ("`", Style::Code),
            M_H1 => ("\u{11}", Style::H1),
            M_H2 => ("\u{12}", Style::H2),
            M_H3 => ("\u{13}", Style::H3),
            M_QUOTE => ("\u{14}", Style::Quote),
            _ => ("", Style::Bold),
        };
        if !marker.is_empty() {
            if let Some(end) = rest[marker.len()..].find(marker) {
                let inner = &rest[marker.len()..marker.len() + end];
                // a lone * is only italic when it hugs the words ("2 * 3 * 4" stays as typed)
                let hugging = !inner.is_empty() && !inner.starts_with(' ') && !inner.ends_with(' ') && !inner.contains('\n');
                if style != Style::Italic || hugging {
                    runs.push((u16len(&out), u16len(inner), style));
                    out.push_str(inner);
                    rest = &rest[marker.len() * 2 + end..];
                    continue;
                }
            }
        }
        out.push(c);
        rest = &rest[c.len_utf8()..];
    }
    (out, runs, urls)
}

/// Only web addresses are opened from a reply: never a file path or another kind of link.
/// A link to a file that exists: an absolute path, or one relative to the session's folder (the app
/// writes links like [shot.png](snap/shot.png)). Programs and scripts are not opened from a link.
fn file_link(url: &str) -> Option<String> {
    let u = url.trim_start_matches("file:///").replace('/', "\\");
    if u.is_empty() || u.contains("://") || u.starts_with('\u{0}') {
        return None;
    }
    let ext = std::path::Path::new(&u).extension().map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_default();
    if ["exe", "bat", "cmd", "ps1", "vbs", "js", "msi", "lnk", "com", "scr", "reg"].contains(&ext.as_str()) {
        return None;
    }
    let p = std::path::Path::new(&u);
    let full = if p.is_absolute() { p.to_path_buf() } else { std::path::Path::new(&settings().folder).join(p) };
    full.exists().then(|| full.display().to_string())
}

pub fn safe_link(url: &str) -> bool {
    let u = url.to_ascii_lowercase();
    (u.starts_with("https://") || u.starts_with("http://")) && !u.contains(char::is_whitespace)
}

unsafe fn text_layout(g: &Gfx, md: &str, width: f32) -> Option<IDWriteTextLayout> {
    text_layout_links(g, md, width).map(|(l, _, _)| l)
}

/// The layout, and its links as (start, length, address) in UTF-16 units.
/// Marks an inline-code range in a text part's link list.
const CODE_MARK: &str = "\u{0}code";

unsafe fn text_layout_links(g: &Gfx, md: &str, width: f32) -> Option<(IDWriteTextLayout, Vec<(u32, u32, String)>, String)> {
    let (plain, runs, urls) = inline_links(&lines(md));
    let mut links: Vec<(u32, u32, String)> = runs.iter().filter(|r| r.2 == Style::Link).zip(urls).map(|(r, u)| (r.0, r.1, u)).collect();
    // inline code ranges ride along, marked CODE_MARK (never a link: safe_link refuses it), for their boxes
    links.extend(runs.iter().filter(|r| r.2 == Style::Code).map(|r| (r.0, r.1, CODE_MARK.to_string())));
    let l = g.dw.CreateTextLayout(&utf16(&plain), &g.body, width, 1e6).ok()?;
    let _ = l.SetLineSpacing(DWRITE_LINE_SPACING_METHOD_UNIFORM, 21.0, 16.0);
    for (start, len, style) in runs {
        let r = DWRITE_TEXT_RANGE { startPosition: start, length: len };
        match style {
            Style::Bold => _ = l.SetFontWeight(DWRITE_FONT_WEIGHT_SEMI_BOLD, r),
            Style::Italic => _ = l.SetFontStyle(DWRITE_FONT_STYLE_ITALIC, r),
            Style::Link => {
                // the app's link blue (sampled 2026-11-18), underlined
                let _ = l.SetUnderline(true, r);
                if let Ok(blue) = g.rt.CreateSolidColorBrush(&rgb(0x5AA6F2), None) {
                    let _ = l.SetDrawingEffect(&blue, r);
                }
            }
            Style::Strike => _ = l.SetStrikethrough(true, r),
            Style::Code => {
                let _ = l.SetFontFamilyName(w!("Cascadia Mono"), r);
                let _ = l.SetFontSize(13.5, r);
            }
            Style::H1 | Style::H2 | Style::H3 => {
                let _ = l.SetFontWeight(DWRITE_FONT_WEIGHT_SEMI_BOLD, r);
                let _ = l.SetFontSize(match style { Style::H1 => 20.0, Style::H2 => 17.0, _ => 15.0 }, r);
            }
            Style::Quote => {
                if let Ok(dim) = g.rt.CreateSolidColorBrush(&rgb(C_DIM), None) {
                    let _ = l.SetDrawingEffect(&dim, r);
                }
            }
        }
    }
    Some((l, links, plain))
}

// ----- conversation layout -----

/// One piece of a reply.
enum Part {
    Text(IDWriteTextLayout, Vec<(u32, u32, String)>, String, f32, f32), // layout, its links, its plain text (for Find), indent (a bullet's text), space after
    Code(IDWriteTextLayout, String, String), // layout, the code itself (for its copy button), its language
    Table { widths: Vec<f32>, rows: Vec<(f32, Vec<(IDWriteTextLayout, Vec<(u32, u32, String)>)>)> }, // row height, its cells and their links
}
const CELL_PAD: f32 = 12.0; // around a table cell's text

enum Item {
    User(IDWriteTextLayout, String, Vec<(Option<ID2D1Bitmap>, f32, f32)>), // layout, the message as typed (for Copy), picture thumbnails (None: still decoding)

    Text(Vec<Part>, String),         // parts, the reply's markdown (for Copy)
    Group { start: usize, label: String, target: Option<String>, lines: Vec<IDWriteTextLayout>, open: bool, live: Option<String> }, // live: a background command's output file // target: the file of a one-file step
    Permission(usize, IDWriteTextLayout, Vec<String>, bool), // log index, text, button labels, question (one option per row)
    Info(IDWriteTextLayout),
}

unsafe fn metrics(l: &IDWriteTextLayout) -> DWRITE_TEXT_METRICS {
    let mut m = DWRITE_TEXT_METRICS::default();
    let _ = l.GetMetrics(&mut m);
    m
}

unsafe fn build(g: &Gfx, log: &[Entry], width: f32, ui: &Ui) -> Vec<(Item, f32)> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < log.len() {
        let e = &log[i];
        match e.kind {
            Kind::User => {
                if let Ok(l) = g.dw.CreateTextLayout(&utf16(&e.text), &g.body, width * 0.75, 1e6) {
                    let _ = l.SetLineSpacing(DWRITE_LINE_SPACING_METHOD_UNIFORM, 21.0, 16.0);
                    // pictures sent with it: thumbnails under the bubble, like the app
                    let props = D2D1_BITMAP_PROPERTIES { pixelFormat: D2D1_PIXEL_FORMAT { format: DXGI_FORMAT_B8G8R8A8_UNORM, alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED }, dpiX: 96.0, dpiY: 96.0 };
                    // decoded on a worker thread and cached; until then a placeholder of the right size
                    let thumbs: Vec<(Option<ID2D1Bitmap>, f32, f32)> = e.images.iter().filter_map(|d| thumb_for(d))
                        .map(|(w, h, px)| (px.and_then(|px| g.rt.CreateBitmap(D2D_SIZE_U { width: w, height: h }, Some(px.as_ptr() as *const c_void), w * 4, &props).ok()), w as f32, h as f32)).collect();
                    let empty = e.text.trim().is_empty();
                    let text_h = if empty { 0.0 } else { metrics(&l).height + 22.0 };
                    let pics_h = thumbs.iter().map(|t| t.2).fold(0.0, f32::max);
                    let h = text_h + if pics_h > 0.0 { pics_h + if empty { 0.0 } else { 8.0 } } else { 0.0 };
                    if h > 0.0 {
                        out.push((Item::User(l, e.text.clone(), thumbs), h));
                    }
                }
                i += 1;
            }
            Kind::Assistant => {
                let mut parts = Vec::new();
                let mut h = 0.0;
                for (code, s, lang) in blocks_lang(&crate::tex::math_text(&e.text)) {
                    if code {
                        if let Ok(l) = g.dw.CreateTextLayout(&utf16(&s), &g.mono, width - 28.0, 1e6) {
                            // syntax colours (VS Code's dark palette)
                            for (start, len, tok) in highlight(&s, &lang) {
                                let c = match tok { Tok::Keyword => 0x569CD6, Tok::Str => 0xCE9178, Tok::Comment => 0x6A9955, Tok::Number => 0xB5CEA8 };
                                if let Ok(br) = g.rt.CreateSolidColorBrush(&rgb(c), None) {
                                    let _ = l.SetDrawingEffect(&br, DWRITE_TEXT_RANGE { startPosition: start, length: len });
                                }
                            }
                            h += metrics(&l).height + 38.0;
                            parts.push(Part::Code(l, s.clone(), lang));
                        }
                        continue;
                    }
                    for seg in tables(&s) {
                        match seg {
                            Seg::Text(t) => {
                                // top-level bullets get the app's hanging indent: dot 11 px in, text 33 px in
                                let blocks = bullet_blocks(&t);
                                for (k, (bullet, md)) in blocks.iter().enumerate() {
                                    let indent = if *bullet { BULLET_IN } else { 0.0 };
                                    if let Some((l, links, plain)) = text_layout_links(g, md, width - indent) {
                                        let next_bullet = blocks.get(k + 1).is_some_and(|b| b.0);
                                        // measured in the app: 3 px between items, 17 above a list, 21 below it
                                        let after = match (*bullet, next_bullet) { (true, true) => 3.0, (true, false) => 21.0, (false, true) => 17.0, _ => 11.0 };
                                        h += metrics(&l).height + after;
                                        parts.push(Part::Text(l, links, plain, indent, after));
                                    }
                                }
                            }
                            Seg::Table(cells, align) => {
                                // lay every cell out unconstrained to learn the columns' natural widths, then fit them
                                let ncols = cells.iter().map(Vec::len).max().unwrap_or(0);
                                let mut rows: Vec<Vec<(IDWriteTextLayout, Vec<(u32, u32, String)>)>> = Vec::new();
                                let mut natural = vec![0f32; ncols];
                                for (r, row) in cells.iter().enumerate() {
                                    let mut ls = Vec::new();
                                    for (c, cell) in row.iter().enumerate() {
                                        let src = if r == 0 { format!("**{}**", cell.replace("**", "")) } else { cell.clone() };
                                        if let Some((l, links, _)) = text_layout_links(g, &src, 4000.0) {
                                            natural[c] = natural[c].max(metrics(&l).widthIncludingTrailingWhitespace + CELL_PAD * 2.0);
                                            ls.push((l, links));
                                        }
                                    }
                                    rows.push(ls);
                                }
                                let widths = column_widths(&natural, width);
                                let mut laid = Vec::new();
                                for row in rows {
                                    let mut rh = 0f32;
                                    for (c, (l, _)) in row.iter().enumerate() {
                                        let _ = l.SetMaxWidth((widths[c] - CELL_PAD * 2.0).max(20.0));
                                        let _ = l.SetTextAlignment(match align.get(c) {
                                            Some(Align::Center) => DWRITE_TEXT_ALIGNMENT_CENTER,
                                            Some(Align::Right) => DWRITE_TEXT_ALIGNMENT_TRAILING,
                                            _ => DWRITE_TEXT_ALIGNMENT_LEADING,
                                        });
                                        rh = rh.max(metrics(l).height);
                                    }
                                    h += rh + 16.0;
                                    laid.push((rh + 16.0, row));
                                }
                                h += 10.0;
                                parts.push(Part::Table { widths, rows: laid });
                            }
                        }
                    }
                }
                out.push((Item::Text(parts, e.text.clone()), (h - 10.0).max(0.0)));
                i += 1;
            }
            Kind::Tool | Kind::ToolResult => {
                let start = i;
                let mut names = Vec::new();
                let mut lines = Vec::new();
                while i < log.len() && matches!(log[i].kind, Kind::Tool | Kind::ToolResult) {
                    if log[i].kind == Kind::Tool {
                        names.push(log[i].tool.as_str());
                    }
                    lines.push((log[i].text.clone(), log[i].tool == "error"));
                    i += 1;
                }
                let open = ui.expanded.contains(&start);
                let mut ls = Vec::new();
                let mut h = 22.0;
                if open {
                    for (t, failed) in &lines {
                        if let Ok(l) = g.dw.CreateTextLayout(&utf16(t), &g.mono, width - 24.0, 1e6) {
                            // a failed result in red; an edit's removed lines red, added lines green
                            let paint = |start: u32, len: u32, c: u32| {
                                if let Ok(br) = g.rt.CreateSolidColorBrush(&rgb(c), None) {
                                    let _ = l.SetDrawingEffect(&br, DWRITE_TEXT_RANGE { startPosition: start, length: len });
                                }
                            };
                            if *failed {
                                paint(0, t.encode_utf16().count() as u32, 0xE06C6C);
                            } else {
                                let mut at = 0u32;
                                for line in t.split('\n') {
                                    let n = line.encode_utf16().count() as u32;
                                    if line.starts_with("+ ") { paint(at, n, 0x6CC36C) } else if line.starts_with("- ") { paint(at, n, 0xE06C6C) }
                                    at += n + 1;
                                }
                            }
                            h += metrics(&l).height + 6.0;
                            ls.push(l);
                        }
                    }
                    h += 4.0;
                }
                let first_line = log[start..i].iter().find(|e| e.kind == Kind::Tool).map(|e| e.text.lines().next().unwrap_or("").to_string()).unwrap_or_default();
                let target = if names.len() == 1 { single_step(names[0], &first_line) } else { None };
                let label = match &target { Some((v, _)) => v.to_string(), None => summary(&names) };
                let live = lines.iter().find_map(|(t, _)| live_output(t));
                out.push((Item::Group { start, label, target: target.map(|t| t.1), lines: ls, open, live }, h));
            }
            Kind::Permission => {
                let input: serde_json::Value = serde_json::from_str(&e.input).unwrap_or_default();
                let (text, buttons, question) = match e.tool.as_str() {
                    "AskUserQuestion" => {
                        let (t, o) = question_card(&input, &e.picks).unwrap_or_default();
                        (t, o, true)
                    }
                    "ExitPlanMode" => (e.text.clone(), vec!["Approve".into(), "Keep planning".into()], false),
                    _ => (e.text.clone(), vec!["Allow".into(), "Deny".into()], false),
                };
                if let Ok(l) = g.dw.CreateTextLayout(&utf16(&text), &g.body, width - 32.0, 1e6) {
                    let h = metrics(&l).height + if question { 30.0 + 40.0 * (buttons.len() + 1) as f32 } else { 72.0 };
                    out.push((Item::Permission(i, l, buttons, question), h));
                }
                i += 1;
            }
            Kind::Info => {
                if let Ok(l) = g.dw.CreateTextLayout(&utf16(&e.text), &g.body, width, 1e6) {
                    let h = metrics(&l).height;
                    out.push((Item::Info(l), h));
                }
                i += 1;
            }
        }
    }
    out
}

// ======================= drawing =======================

unsafe fn draw(ui: &mut Ui, cw: f32, ch: f32, maximized: bool) -> windows::core::Result<()> {
    let Some(g) = ui.gfx.as_ref() else { return Ok(()) };
    let rt = &g.rt;
    let mut hits: Vec<(D2D_RECT_F, Act)> = Vec::new();
    let mut links: Vec<String> = Vec::new();
    let mut msgs: Vec<(D2D_RECT_F, String)> = Vec::new();
    let mut codes: Vec<String> = Vec::new();
    let mut outputs_list: Vec<String> = Vec::new();
    rt.Clear(Some(&rgb(C_MAIN)));
    let b = |c: u32| rt.CreateSolidColorBrush(&rgb(c), None);
    let white = b(0xFFFFFF)?;
    let dim = b(C_DIM)?;
    let soft = b(0xCFCFCF)?;
    let txt = |s: &str, f: &IDWriteTextFormat, r: D2D_RECT_F, br: &ID2D1SolidColorBrush| rt.DrawText(&utf16(s), f, &r, br, D2D1_DRAW_TEXT_OPTIONS_CLIP, DWRITE_MEASURING_MODE_NATURAL);
    let ico = |cp: u32, f: &IDWriteTextFormat, r: D2D_RECT_F, br: &ID2D1SolidColorBrush| {
        rt.DrawText(&glyph(cp), f, &r, br, D2D1_DRAW_TEXT_OPTIONS_NONE, DWRITE_MEASURING_MODE_NATURAL);
        rt.DrawText(&glyph(cp), f, &rect(r.left + 0.5, r.top, r.right + 0.5, r.bottom), br, D2D1_DRAW_TEXT_OPTIONS_NONE, DWRITE_MEASURING_MODE_NATURAL);
    };
    let hover = ui.hover;
    let hov = |a: Act| hover == Some(a);
    let set = settings();

    // ---- sidebar ----
    rt.FillRectangle(&rect(0.0, 0.0, side(), ch), &b(C_SIDE)?);
    rt.FillRectangle(&rect(side(), 0.0, side() + 1.0, ch), &b(C_LINE)?);
    for (k, name) in ["align-left", "panel-left", "chevron-left", "chevron-right"].iter().enumerate() {
        let r = rect(12.0 + k as f32 * 30.0, 4.0, 40.0 + k as f32 * 30.0, 32.0);
        if k == 1 {
            if hov(Act::SideToggle) {
                rt.FillRoundedRectangle(&rrect(r, 5.0), &b(C_HOVER)?);
            }
            hits.push((r, Act::SideToggle));
        }
        lucide(rt, name, r, 18.0, if k == 3 { &dim } else { &white }); // the app's are white and 18 px
    }
    if side() > 0.0 {
        rt.FillRoundedRectangle(&rrect(rect(196.0, 5.0, 256.0, 31.0), 6.0), &b(0x2A2A2A)?);
        rt.FillRoundedRectangle(&rrect(rect(225.0, 6.0, 256.0, 30.0), 6.0), &b(0x383838)?);
        rt.DrawRoundedRectangle(&rrect(rect(225.5, 6.5, 255.5, 29.5), 6.0), &b(0x4A4A4A)?, 1.0, None);
        lucide(rt, "message-circle", rect(198.0, 5.0, 226.0, 31.0), 18.0, &white);
        lucide(rt, "code-xml", rect(227.0, 5.0, 254.0, 31.0), 18.0, &white);
    }
    // hidden sidebar: everything below its buttons is clipped away (and its click zones dropped below)
    let hits_before_side = hits.len();
    rt.PushAxisAlignedClip(&rect(0.0, TOP, side(), ch), D2D1_ANTIALIAS_MODE_ALIASED);
    let mut y = TOP + 7.0;
    for (icon_name, label, act) in [("plus", "New", Act::New), ("search", "Search", Act::Search), ("tray", "Projects", Act::Web(3)), ("copy", "Artifacts", Act::Web(0)), ("clock", "Scheduled", Act::Web(1)), ("plug", "Plugins", Act::Web(2))] {
        let r = rect(8.0, y, side() - 8.0, y + 32.0);
        if hov(act) {
            rt.FillRoundedRectangle(&rrect(r, 6.0), &b(C_HOVER)?);
        }
        lucide(rt, icon_name, rect(16.0, y, 36.0, y + 32.0), 18.0, &white);
        txt(label, &g.side, rect(44.0, y, side() - 16.0, y + 32.0), &white);
        if label == "Projects" {
            // the app's "Beta" badge: a small rounded grey pill after the label
            let bx = 44.0 + 54.0;
            rt.FillRoundedRectangle(&rrect(rect(bx, y + 7.0, bx + 36.0, y + 25.0), 9.0), &b(0x2E2E2E)?); // a full pill, as the app
            txt("Beta", &g.small, rect(bx + 6.0, y + 8.0, bx + 34.0, y + 24.0), &dim);
        }
        hits.push((r, act));
        y += 34.0;
    }
    y += 18.0;
    if !ui.filter.is_empty() {
        txt(&format!("Filter: {}", ui.filter), &g.small, rect(16.0, y, side() - 16.0, y + 24.0), &dim);
        y += 26.0;
    }
    let sessions = SESSIONS.lock().unwrap().clone();
    let groups = grouped(&sessions, &pins(), &ui.filter);
    // every session is listed; the list scrolls with the mouse wheel when it is taller than the sidebar
    let (list_top, list_bot) = (y, ch - 60.0);
    // a group whose heading was clicked is folded: just its heading shows
    let open_rows = |g: &(String, Vec<usize>)| if is_folded(&ui.folded, &g.0) { 0 } else { g.1.len() };
    let content: f32 = groups.iter().map(|g| (if open_rows(g) == 0 { 36.0 } else { 52.0 }) + open_rows(g) as f32 * 34.0).sum();
    ui.side_scroll = ui.side_scroll.clamp(0.0, (content - (list_bot - list_top)).max(0.0));
    y -= ui.side_scroll;
    rt.PushAxisAlignedClip(&rect(0.0, list_top, side(), list_bot), D2D1_ANTIALIAS_MODE_ALIASED);
    let mut group_names = Vec::new();
    for (name, items) in groups.iter() {
        let folded = is_folded(&ui.folded, name);
        if y + 30.0 > list_top && y < list_bot {
            // the app's heading: semibold small grey text, then a chevron (down open, right folded)
            if let Ok(l) = g.dw.CreateTextLayout(&utf16(name), &g.small, side() - 60.0, 28.0) {
                let n = name.encode_utf16().count() as u32;
                let _ = l.SetFontWeight(DWRITE_FONT_WEIGHT_SEMI_BOLD, DWRITE_TEXT_RANGE { startPosition: 0, length: n });
                let _ = l.SetFontSize(12.0, DWRITE_TEXT_RANGE { startPosition: 0, length: n });
                let m = metrics(&l);
                rt.DrawTextLayout(windows_numerics::Vector2 { X: 18.0, Y: y + (28.0 - m.height) / 2.0 - 3.0 }, &l, &soft, D2D1_DRAW_TEXT_OPTIONS_CLIP);
                let cx = 18.0 + m.width + 3.0;
                lucide(rt, if folded { "chevron-right" } else { "chevron-down" }, rect(cx, y + 6.0, cx + 14.0, y + 34.0), 12.0, &soft);
            }
            hits.push((rect(8.0, y.max(list_top), side() - 8.0, (y + 28.0).min(list_bot)), Act::Fold(group_names.len())));
        }
        group_names.push(name.clone());
        y += 33.0; // measured: a heading's text sits 31 px above its first row's
        for &i in items.iter().take(if folded { 0 } else { usize::MAX }) {
            if y + 34.0 <= list_top || y >= list_bot {
                y += 34.0;
                continue; // scrolled out of view
            }
            let r = rect(8.0, y.max(list_top), side() - 8.0, (y + 32.0).min(list_bot));
            let sel = ui.selected == Some(i);
            if sel || hov(Act::Session(i)) {
                rt.FillRoundedRectangle(&rrect(r, 6.0), &b(if sel { C_SEL } else { C_HOVER })?);
            }
            let status = STATUS.lock().unwrap().as_ref().and_then(|m| m.get(&sessions[i].id).cloned()).unwrap_or_default();
            // the app marks nothing for a session that stopped waiting on you (seen 2026-11-18: Part 2 / 3)
            let status = if status == "blocked" { String::new() } else { status };
            // a session written to in the last 90 s is running somewhere (the app's grey dot)
            let now_s = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
            // blue: it changed after you last opened it here (the app's unread dot)
            let unseen = seen_at(&sessions[i].id).is_some_and(|s| sessions[i].modified > s + 5);
            let dot = status_dot(&status).or(if now_s.saturating_sub(sessions[i].modified) < 90 { Some(0x8A8A8A) } else if unseen { Some(0x257DE0) } else { None });
            let tx = if name == "Pinned" {
                lucide(rt, "code-xml", rect(18.0, y, 36.0, y + 32.0), 15.0, &soft);
                44.0
            } else {
                18.0
            };
            let pr = PRS.lock().unwrap().as_ref().and_then(|m| m.get(&sessions[i].cwd).copied());
            let mut right = side() - if dot.is_some() || status == "blocked" { 34.0 } else { 20.0 };
            if let Some(n) = pr {
                // the app's PR badge: a small pill with the number
                let t = format!("#{n}");
                let w = measure(g, &t) + 10.0;
                let r = rect(right - w, y + 8.0, right, y + 24.0);
                rt.FillRoundedRectangle(&rrect(r, 8.0), &b(0x2D3B2D)?);
                txt(&t, &g.small, rect(r.left + 5.0, r.top - 3.0, r.right, r.bottom + 3.0), &b(0x7FC77F)?);
                right = r.left - 6.0;
            }
            if hov(Act::Session(i)) && dot.is_none() && status != "blocked" {
                let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
                let t = time_ago(now, sessions[i].modified);
                let w = measure(g, &t) + 2.0;
                txt(&t, &g.small, rect(side() - 18.0 - w, y + 6.0, side() - 14.0, y + 28.0), &soft);
                right = right.min(side() - 24.0 - w);
            }
            txt(&sessions[i].title, &g.side, rect(tx, y, right, y + 32.0), &white);
            let working = BUSY.load(Relaxed) && settings().session.as_deref() == Some(sessions[i].id.as_str());
            if working && dot.is_none() && status != "blocked" {
                // the session Claude is working in right now: a softly pulsing dot
                let a = 0.45 + 0.4 * ((ui.anim as f32) * 0.35).sin().abs();
                let br = rt.CreateSolidColorBrush(&D2D1_COLOR_F { r: 0.8, g: 0.8, b: 0.8, a }, None)?;
                rt.FillEllipse(&D2D1_ELLIPSE { point: windows_numerics::Vector2 { X: side() - 22.0, Y: y + 16.0 }, radiusX: 3.0, radiusY: 3.0 }, &br);
            } else if status == "blocked" {
                warn_triangle(rt, side() - 22.0, y + 16.0, &soft)?;
            } else if let Some(c) = dot {
                rt.FillEllipse(&D2D1_ELLIPSE { point: windows_numerics::Vector2 { X: side() - 22.0, Y: y + 16.0 }, radiusX: 3.0, radiusY: 3.0 }, &b(c)?);
            }
            hits.push((r, Act::Session(i)));
            if sel || hov(Act::Session(i)) || hov(Act::RowMenu(i)) {
                // the app's row "..." button (it covers the time / dot while shown)
                let d = rect(side() - 38.0, y + 4.0, side() - 14.0, y + 28.0);
                rt.FillRoundedRectangle(&rrect(rect(d.left - 6.0, y + 1.0, side() - 9.0, y + 31.0), 5.0), &b(if sel { C_SEL } else { C_HOVER })?);
                if hov(Act::RowMenu(i)) {
                    rt.FillRoundedRectangle(&rrect(d, 4.0), &b(0x3A3A3A)?);
                }
                lucide(rt, "ellipsis", d, 15.0, &white);
                hits.push((d, Act::RowMenu(i)));
            } else if unread().contains(&sessions[i].id) && dot.is_none() {
                rt.FillEllipse(&D2D1_ELLIPSE { point: windows_numerics::Vector2 { X: side() - 22.0, Y: y + 16.0 }, radiusX: 3.0, radiusY: 3.0 }, &b(0x257DE0)?);
            }
            y += 34.0;
        }
        y += if folded { 3.0 } else { 19.0 }; // measured: folded headings 36 apart, 55 px from a group's last row to the next heading
    }
    rt.PopAxisAlignedClip();
    // thin scroll bar at the sidebar's right edge when the list is longer than the space
    let view_h = list_bot - list_top;
    if content > view_h {
        let th = (view_h * view_h / content).max(30.0);
        let ty = list_top + (view_h - th) * ui.side_scroll / (content - view_h);
        rt.FillRoundedRectangle(&rrect(rect(side() - 6.0, ty, side() - 3.0, ty + th), 1.5), &b(0x5A5A5A)?);
    }
    // the app's footer: your Claude account's name and plan, else the Windows user;
    // its avatar is the email's first letter on purple
    let (acct, plan) = account_footer();
    let email = account_email();
    // measured from the app: the row's centre 22 px above the bottom, avatar r 10 at x 26, name at 44
    let fy = ch - 22.0;
    rt.FillEllipse(&D2D1_ELLIPSE { point: windows_numerics::Vector2 { X: 26.0, Y: fy }, radiusX: 10.0, radiusY: 10.0 }, &b(if email.is_empty() { 0x3A3A3A } else { 0x785EE8 })?);
    let name = if acct.is_empty() { crate::launcher::display_name() } else { acct };
    let initial = email.chars().next().or(name.chars().next()).unwrap_or('?').to_lowercase().to_string();
    let iw = measure(g, &initial);
    txt(&initial, &g.small, rect(26.0 - iw / 2.0 - 1.0, fy - 11.0, 40.0, fy + 11.0), &white);
    let plan = plan.or_else(|| PLAN_LABEL.lock().unwrap().clone());
    let nw = measure_side(g, &name);
    txt(&name, &g.side, rect(44.0, fy - 14.0, 220.0, fy + 14.0), &white);
    if let Some(p) = plan {
        let p = format!("\u{00B7} {p}");
        txt(&p, &g.small, rect(48.0 + nw, fy - 13.0, 220.0, fy + 14.0), &dim);
        lucide(rt, "chevron-down", rect(54.0 + nw + measure(g, &p), fy - 8.0, 66.0 + nw + measure(g, &p), fy + 8.0), 12.0, &soft);
    }
    let gear = rect(222.0, fy - 16.0, 258.0, fy + 16.0);
    if ui.hover == Some(Act::Gear) {
        rt.FillRoundedRectangle(&rrect(gear, 4.0), &b(0x2A2A2A)?);
    }
    lucide(rt, "settings", rect(226.0, fy - 14.0, 254.0, fy + 14.0), 19.0, &white);
    hits.push((gear, Act::Gear));

    rt.PopAxisAlignedClip();
    if side() == 0.0 {
        hits.truncate(hits_before_side);
    }

    // ---- title bar ----
    rt.FillRectangle(&rect(side() + 1.0, TOP - 1.0, cw, TOP), &b(C_TOPLINE)?);
    let title = ui.selected.and_then(|i| sessions.get(i).map(|s| s.title.clone())).unwrap_or_else(|| "New session".into());
    let tw = measure_side(g, &title);
    txt(&title, &g.side, rect(side().max(128.0) + 25.0, -1.0, cw - 420.0, TOP - 1.0), &white);
    let chev = rect(side().max(128.0) + 28.0 + tw, 5.0, side().max(128.0) + 50.0 + tw, TOP - 5.0);
    if hov(Act::TitleMenu) {
        rt.FillRoundedRectangle(&rrect(chev, 5.0), &b(0x2D2D2D)?);
    }
    lucide(rt, "chevron-down", rect(side().max(128.0) + 30.0 + tw, 0.0, side().max(128.0) + 46.0 + tw, TOP), 18.0, &white);
    if ui.selected.is_some() {
        hits.push((chev, Act::TitleMenu));
    }
    let wb = [(Act::Min, 0xE921u32), (Act::Max, if maximized { 0xE923 } else { 0xE922 }), (Act::Close, 0xE8BB)];
    for (k, (act, cp)) in wb.iter().enumerate() {
        let r = rect(cw - 46.0 * (3 - k) as f32, 0.0, cw - 46.0 * (2 - k) as f32, TOP - 1.0);
        if hov(*act) {
            rt.FillRectangle(&r, &b(if *act == Act::Close { 0xC42B1C } else { 0x2D2D2D })?);
        }
        // the app's caption glyphs: thin 1 px grey lines, 10 px across (white when hovered)
        let _ = cp;
        let col = if hov(*act) { white.clone() } else { soft.clone() };
        let (cx, cy) = (((r.left + r.right) / 2.0).round() + 0.5, ((r.top + r.bottom) / 2.0).round() + 0.5);
        let ln = |x0: f32, y0: f32, x1: f32, y1: f32| rt.DrawLine(windows_numerics::Vector2 { X: x0, Y: y0 }, windows_numerics::Vector2 { X: x1, Y: y1 }, &col, 1.0, None);
        match k {
            0 => ln(cx - 5.0, cy, cx + 5.0, cy),
            1 if maximized => {
                // restore: a square with another behind it, up and right
                rt.DrawRectangle(&rect(cx - 5.0, cy - 3.0, cx + 3.0, cy + 5.0), &col, 1.0, None);
                ln(cx - 3.0, cy - 3.0, cx - 3.0, cy - 5.0);
                ln(cx - 3.0, cy - 5.0, cx + 5.0, cy - 5.0);
                ln(cx + 5.0, cy - 5.0, cx + 5.0, cy + 3.0);
                ln(cx + 5.0, cy + 3.0, cx + 3.0, cy + 3.0);
            }
            1 => rt.DrawRectangle(&rect(cx - 5.0, cy - 5.0, cx + 5.0, cy + 5.0), &col, 1.0, None),
            _ => {
                ln(cx - 5.0, cy - 5.0, cx + 5.0, cy + 5.0);
                ln(cx + 5.0, cy - 5.0, cx - 5.0, cy + 5.0);
            }
        }
        hits.push((r, *act));
    }
    let tools = [(Act::Panel, "list"), (Act::Tool(0), "terminal"), (Act::Tool(1), "diff"), (Act::Tool(2), "globe"), (Act::Tool(3), "folder"), (Act::Tool(4), "ellipsis")];
    for (k, (act, name)) in tools.iter().enumerate() {
        // centres measured from the app: 321, 287, 257, 227, 197, 166 px from the right edge
        let cx = cw - [321.0, 287.0, 257.0, 227.0, 197.0, 166.0][k];
        let r = rect(cx - 14.0, 4.0, cx + 14.0, 32.0);
        if (k == 0 && ui.panel) || hov(*act) {
            rt.FillRoundedRectangle(&rrect(r, 5.0), &b(0x2D2D2D)?);
        }
        if *name == "diff" {
            // the app's diff button: a small +/- inside a rounded square
            let (cx, cy) = ((r.left + r.right) / 2.0 + 2.0, (r.top + r.bottom) / 2.0);
            rt.DrawRoundedRectangle(&rrect(rect(cx - 7.5, cy - 7.5, cx + 7.5, cy + 7.5), 2.5), &white, 1.5, None);
            lucide(rt, name, rect(r.left + 2.0, r.top, r.right + 2.0, r.bottom), 9.0, &white);
        } else {
            lucide(rt, name, r, 17.0, &white);
        }
        if k == 0 {
            // the app parts the panel button from the pane buttons with a thin line
            let lx = cw - 304.0;
            rt.FillRectangle(&rect(lx, 10.0, lx + 1.0, 26.0), &b(0x2E2E2E)?);
        }
        hits.push((r, *act));
    }

    // ---- right panel ----
    let right = match ui.pane {
        Some(_) => pane_target(cw), // the conversation takes its final width at once; only the pane slides
        None if ui.panel => RIGHT,
        None => 0.0,
    };
    if let Some(pane) = ui.pane {
        let x = cw - pane_w(cw);
        rt.FillRectangle(&rect(x, TOP, cw, ch), &b(C_MAIN)?);
        rt.FillRectangle(&rect(x, TOP, x + 1.0, ch), &b(C_LINE)?);
        // header: what it shows, and a close button
        let title = match pane {
            Pane::Files => ui.pane_dir.rsplit(['\\', '/']).find(|p| !p.is_empty()).unwrap_or("Files").to_string(),
            Pane::Diff if !DIFF_FILES.lock().unwrap().is_empty() => format!("{}  \u{2192}  working tree", DIFF_REPO.lock().unwrap().1),
            Pane::Diff => "Changes".to_string(),
            Pane::Terminal => "Terminal".to_string(),
            Pane::Preview => "Preview".to_string(),
            Pane::Settings => "Settings".to_string(),
        };
        if matches!(pane, Pane::Terminal | Pane::Preview) {
            // the app shows these as a tab strip: the tab's name, then +
            let tab = if pane == Pane::Terminal { "Terminal" } else { "New tab" };
            let tw = measure_side(g, tab);
            txt(tab, &g.side, rect(x + 20.0, TOP + 8.0, cw - 48.0, TOP + 36.0), &white);
            lucide(rt, "plus", rect(x + 32.0 + tw, TOP + 12.0, x + 52.0 + tw, TOP + 32.0), 16.0, &white);
        } else {
            txt(&title, &g.side, rect(x + 17.0, TOP + 8.0, cw - 48.0, TOP + 36.0), &white);
        }
        let close = rect(cw - 40.0, TOP + 8.0, cw - 12.0, TOP + 36.0);
        if hov(Act::PaneClose) {
            rt.FillRoundedRectangle(&rrect(close, 5.0), &b(C_HOVER)?);
        }
        lucide(rt, "x", close, 16.0, &soft);
        hits.push((close, Act::PaneClose));
        let full = rect(cw - 72.0, TOP + 8.0, cw - 44.0, TOP + 36.0);
        if hov(Act::PaneFull) {
            rt.FillRoundedRectangle(&rrect(full, 5.0), &b(C_HOVER)?);
        }
        lucide(rt, if PANE_FULL.load(Relaxed) { "minimize-2" } else { "maximize-2" }, full, 15.0, &soft);
        hits.push((full, Act::PaneFull));
        rt.FillRectangle(&rect(x + 1.0, TOP + 44.0, cw, TOP + 45.0), &b(C_LINE)?);
        let (top, bot) = (TOP + 52.0, ch - 8.0);
        rt.PushAxisAlignedClip(&rect(x + 1.0, top, cw, bot), D2D1_ANTIALIAS_MODE_ALIASED);
        match pane {
            Pane::Files => {
                // the app's filter box above the tree
                let fb = rect(x + 12.0, top + 2.0, cw - 12.0, top + 32.0);
                rt.FillRoundedRectangle(&rrect(fb, 6.0), &b(0x232323)?);
                rt.DrawRoundedRectangle(&rrect(rect(fb.left + 0.5, fb.top + 0.5, fb.right - 0.5, fb.bottom - 0.5), 6.0), &b(0x3F7FD9)?, 1.0, None);
                lucide(rt, "search", rect(fb.left + 8.0, fb.top, fb.left + 26.0, fb.bottom), 14.0, &soft);
                if edit_text(HWND(PEDIT.load(Relaxed) as *mut c_void)).is_empty() {
                    txt("Filter, or ? to search in files", &g.small, rect(fb.left + 31.0, fb.top + 4.0, fb.right - 8.0, fb.bottom - 4.0), &dim);
                }
                let top = top + 40.0;
                // the app's tree: folders first with a chevron, files with an icon; a folder opens in place
                let rows = ui.pane_files.len();
                ui.pane_scroll = ui.pane_scroll.clamp(0.0, (rows as f32 * 28.0 + 8.0 - (bot - top)).max(0.0));
                for k in 0..rows {
                    let y = top + 4.0 + k as f32 * 28.0 - ui.pane_scroll;
                    if y + 28.0 <= top || y >= bot {
                        continue;
                    }
                    let r = rect(x + 8.0, y.max(top), cw - 8.0, (y + 28.0).min(bot));
                    let act = Act::PaneRow(k);
                    if hov(act) {
                        rt.FillRoundedRectangle(&rrect(r, 5.0), &b(C_HOVER)?);
                    }
                    let (path, is_dir) = ui.pane_files[k].clone();
                    let depth = path.matches('\\').count() as f32;
                    let name = path.rsplit('\\').next().unwrap_or(&path).to_string();
                    let ix = x + 16.0 + depth * 16.0;
                    if is_dir {
                        let open = ui.pane_files.get(k + 1).is_some_and(|n| n.0.starts_with(&format!("{path}\\")));
                        lucide(rt, if open { "chevron-down" } else { "chevron-right" }, rect(ix, y, ix + 16.0, y + 28.0), 13.0, &soft);
                    } else {
                        lucide(rt, "file", rect(ix, y, ix + 16.0, y + 28.0), 14.0, &soft);
                    }
                    txt(&name, &g.side, rect(ix + 22.0, y, cw - 16.0, y + 28.0), &white);
                    hits.push((r, act));
                }
            }
            Pane::Diff if !DIFF_FILES.lock().unwrap().is_empty() => {
                // the app's list: chevron, file icon, name (green when new) + dim folder, +N -M, open, more
                let files = DIFF_FILES.lock().unwrap().clone();
                let open = DIFF_OPEN.lock().unwrap().clone();
                let extra = open.as_ref().map_or(0.0, |o| o.1.len() as f32 * 18.0 + 8.0);
                ui.pane_scroll = ui.pane_scroll.clamp(0.0, (files.len() as f32 * 32.0 + extra - (bot - top)).max(0.0));
                let mut y = top + 4.0 - ui.pane_scroll;
                for (k, (path, a, d, new)) in files.iter().enumerate() {
                    if y + 32.0 > top && y < bot {
                        let r = rect(x + 8.0, y, cw - 8.0, y + 32.0);
                        if hov(Act::PaneRow(k)) {
                            rt.FillRoundedRectangle(&rrect(r, 5.0), &b(C_HOVER)?);
                        }
                        let opened = open.as_ref().is_some_and(|o| o.0 == k);
                        lucide(rt, if opened { "chevron-down" } else { "chevron-right" }, rect(x + 10.0, y, x + 28.0, y + 32.0), 14.0, &soft);
                        lucide(rt, "code", rect(x + 30.0, y, x + 44.0, y + 32.0), 12.0, &soft);
                        let (dir, name) = path.rsplit_once('/').map_or(("", path.as_str()), |(d, n)| (d, n));
                        let nw = measure(g, name);
                        txt(name, &g.small, rect(x + 48.0, y + 5.0, cw - 140.0, y + 27.0), &if *new { b(0x6CCB8E)? } else { white.clone() });
                        txt(dir, &g.small, rect(x + 54.0 + nw, y + 5.0, cw - 140.0, y + 27.0), &dim);
                        let del = if *d > 0 { format!("\u{2212}{d}") } else { String::new() };
                        let dw_ = if del.is_empty() { 0.0 } else { measure(g, &del) + 4.0 };
                        let add = format!("+{a}");
                        let aw = measure(g, &add) + 4.0;
                        let rx = cw - 74.0;
                        txt(&del, &g.small, rect(rx - dw_, y + 5.0, rx, y + 27.0), &b(0xF85149)?);
                        txt(&add, &g.small, rect(rx - dw_ - aw, y + 5.0, rx - dw_, y + 27.0), &b(0x3FB950)?);
                        let open_r = rect(cw - 70.0, y + 6.0, cw - 50.0, y + 26.0);
                        lucide(rt, "arrow-up-right", open_r, 15.0, &white);
                        lucide(rt, "ellipsis", rect(cw - 44.0, y + 6.0, cw - 24.0, y + 26.0), 15.0, &white);
                        hits.push((r, Act::PaneRow(k)));
                        hits.push((open_r, Act::DiffOpen(k)));
                    }
                    y += 32.0;
                    if let Some((_, lines)) = open.as_ref().filter(|o| o.0 == k) {
                        for line in lines {
                            if y + 18.0 > top && y < bot {
                                txt(line, &g.mono, rect(x + 30.0, y, cw + 2000.0, y + 18.0), &b(diff_colour(line))?);
                            }
                            y += 18.0;
                        }
                        y += 8.0;
                    }
                }
            }
            Pane::Diff => {
                let lines = DIFF.lock().unwrap().clone();
                ui.pane_scroll = ui.pane_scroll.clamp(0.0, (lines.len() as f32 * 18.0 - (bot - top)).max(0.0));
                let first = (ui.pane_scroll / 18.0) as usize;
                for (k, line) in lines.iter().enumerate().skip(first).take(((bot - top) / 18.0) as usize + 2) {
                    let y = top + k as f32 * 18.0 - ui.pane_scroll;
                    txt(line, &g.mono, rect(x + 14.0, y, cw + 2000.0, y + 18.0), &b(diff_colour(line))?);
                }
            }
            Pane::Terminal => {
                // output above, the command box (a child edit) in the last 40 px
                let view = bot - top - 44.0;
                // the console follows the pane's size (13 px Cascadia Mono: ~7.9 px a character, 18 px a row)
                let size = ((((cw - x) - 28.0) / 7.9) as usize, (view / 18.0) as usize);
                *TERM_SIZE.lock().unwrap() = size;
                if let Some(c) = CONSOLE.lock().unwrap().as_ref() {
                    c.resize(size.0, size.1);
                }
                let lines = term_runs();
                ui.pane_scroll = ui.pane_scroll.clamp(0.0, (lines.len() as f32 * 18.0 - view).max(0.0));
                let first = (ui.pane_scroll / 18.0) as usize;
                for (k, runs) in lines.iter().enumerate().skip(first).take((view / 18.0) as usize + 2) {
                    let y = top + k as f32 * 18.0 - ui.pane_scroll;
                    if y + 18.0 > top + view { break; }
                    let text: String = runs.iter().map(|r| r.0.as_str()).collect();
                    let Ok(l) = g.dw.CreateTextLayout(&utf16(&text), &g.mono, 4000.0, 18.0) else { continue };
                    let mut at = 0u32;
                    for (t, c) in runs {
                        let n = t.encode_utf16().count() as u32;
                        if *c > 0 {
                            let _ = l.SetDrawingEffect(&b(crate::term::PALETTE[*c as usize - 1])?, DWRITE_TEXT_RANGE { startPosition: at, length: n });
                        }
                        at += n;
                    }
                    rt.DrawTextLayout(windows_numerics::Vector2 { X: x + 14.0, Y: y }, &l, &b(0xD8D8D8)?, D2D1_DRAW_TEXT_OPTIONS_NONE);
                }
                // the console's cursor, as a thin bar where the next character goes
                if let Some((cy, cx)) = CONSOLE.lock().unwrap().as_ref().map(|c| c.screen.lock().unwrap().cursor()) {
                    let y = top + cy as f32 * 18.0 - ui.pane_scroll;
                    if y >= top && y + 18.0 <= top + view {
                        let cxp = x + 14.0 + cx as f32 * 7.9;
                        rt.FillRectangle(&rect(cxp, y + 2.0, cxp + 2.0, y + 16.0), &b(0xD8D8D8)?);
                    }
                }
                let boxr = rect(x + 10.0, bot - 38.0, cw - 10.0, bot - 4.0);
                rt.FillRoundedRectangle(&rrect(boxr, 8.0), &b(0x1A1A1A)?);
                rt.DrawRoundedRectangle(&rrect(boxr, 8.0), &b(C_SEL)?, 1.0, None);
                txt(">", &g.mono, rect(x + 20.0, bot - 38.0, x + 34.0, bot - 4.0), &b(0x6CB4EE)?);
            }
            Pane::Settings => {
                let home = std::path::PathBuf::from(std::env::var("USERPROFILE").unwrap_or_default()).join(".claude");
                let rd = |f: &str| std::fs::read_to_string(home.join(f)).unwrap_or_default();
                let mut yy = top;
                for (label, value) in settings_lines(&rd("settings.json"), &rd(".credentials.json")) {
                    txt(&label, &g.small, rect(x + 17.0, yy, cw - 16.0, yy + 20.0), &soft);
                    txt(&value, &g.side, rect(x + 17.0, yy + 18.0, cw - 16.0, yy + 42.0), &white);
                    yy += 50.0;
                }
                yy += 6.0;
                for (k, label) in ["Sign in with your Claude plan\u{2026}", "Open settings.json in Notepad", "Account settings on claude.ai"].iter().enumerate() {
                    let r = rect(x + 14.0, yy, cw - 14.0, yy + 34.0);
                    rt.FillRoundedRectangle(&rrect(r, 7.0), &b(if hov(Act::SettingsAct(k)) { 0x3A3A3A } else { 0x2C2C2C })?);
                    txt(label, &g.side, rect(r.left + 14.0, r.top, r.right, r.bottom), &white);
                    hits.push((r, Act::SettingsAct(k)));
                    yy += 42.0;
                }
                txt(&format!("Rust UI {} \u{00B7} claude tool: {}", env!("CARGO_PKG_VERSION"), claude_exe()), &g.small, rect(x + 17.0, yy + 8.0, cw - 16.0, yy + 30.0), &dim);
            }
            Pane::Preview => {
                // the app previews a running dev server; here: the local servers, click opens one
                let servers = if DETECTED.load(Relaxed) { SERVERS.lock().unwrap().clone() } else { Vec::new() };
                // the app's address row: back, forward, reload, the address box
                lucide(rt, "chevron-left", rect(x + 12.0, top, x + 30.0, top + 30.0), 15.0, &dim);
                lucide(rt, "chevron-right", rect(x + 36.0, top, x + 54.0, top + 30.0), 15.0, &dim);
                lucide(rt, "rotate-cw", rect(x + 60.0, top, x + 78.0, top + 30.0), 14.0, &soft);
                rt.FillRoundedRectangle(&rrect(rect(x + 86.0, top + 2.0, cw - 44.0, top + 28.0), 6.0), &b(0x2A2A2A)?);
                txt("Type a URL", &g.small, rect(x + 98.0, top + 2.0, cw - 50.0, top + 28.0), &dim);
                rt.FillRectangle(&rect(x + 1.0, top + 36.0, cw, top + 37.0), &b(C_LINE)?);
                let top = top + 44.0;
                if servers.is_empty() {
                    // the app's empty page
                    let cx = (x + cw) / 2.0;
                    let my = (top + bot) / 2.0 + 120.0;
                    lucide(rt, "globe", rect(cx - 12.0, my - 30.0, cx + 12.0, my - 6.0), 22.0, &soft);
                    let centred = |s: &str, f: &IDWriteTextFormat, y: f32, br: &ID2D1SolidColorBrush| {
                        let w = measure(g, s);
                        txt(s, f, rect(cx - w / 2.0 - 40.0, y, cx + w / 2.0 + 40.0, y + 20.0), br);
                    };
                    let w = measure_side(g, "Browse with Claude");
                    txt("Browse with Claude", &g.side, rect(cx - w / 2.0, my + 6.0, cx + w / 2.0 + 4.0, my + 28.0), &white);
                    centred("Type a URL or ask Claude to open a site. Claude can", &g.small, my + 32.0, &soft);
                    centred("read, click, and type.", &g.small, my + 50.0, &soft);
                    let a = "Preview your app instead?";
                    let d = "Detect dev server";
                    let (aw, dw_) = (measure(g, a), measure(g, d));
                    let sx = cx - (aw + dw_ + 10.0) / 2.0;
                    txt(a, &g.small, rect(sx, my + 82.0, sx + aw + 4.0, my + 102.0), &soft);
                    let dr = rect(sx + aw + 6.0, my + 80.0, sx + aw + dw_ + 16.0, my + 104.0);
                    if hov(Act::PaneUp) {
                        rt.FillRoundedRectangle(&rrect(dr, 4.0), &b(C_HOVER)?);
                    }
                    txt(d, &g.small, rect(dr.left + 4.0, dr.top + 2.0, dr.right, dr.bottom), &white);
                    hits.push((dr, Act::PaneUp)); // Detect dev server: look for local servers again
                }
                for (k, (port, name)) in servers.iter().enumerate() {
                    let y = top + 44.0 + k as f32 * 44.0;
                    let r = rect(x + 8.0, y, cw - 8.0, y + 40.0);
                    if hov(Act::PaneRow(k)) {
                        rt.FillRoundedRectangle(&rrect(r, 5.0), &b(C_HOVER)?);
                    }
                    lucide(rt, "globe", rect(x + 16.0, y, x + 38.0, y + 40.0), 17.0, &soft);
                    txt(&format!("http://localhost:{port}"), &g.side, rect(x + 47.0, y + 2.0, cw - 16.0, y + 22.0), &white);
                    txt(name, &g.small, rect(x + 47.0, y + 20.0, cw - 16.0, y + 38.0), &soft);
                    hits.push((r, Act::PaneRow(k)));
                }
            }
        }
        rt.PopAxisAlignedClip();
    } else if ui.panel {
        let x = cw - RIGHT;
        rt.FillRectangle(&rect(x, TOP, x + 1.0, ch), &b(C_LINE)?);
        txt("Environment", &g.small, rect(x + 17.0, TOP + 13.0, cw - 16.0, TOP + 35.0), &white);
        // three rows, 32 apart: where it runs, its folder, Remote Control
        let row = |k: usize| rect(x + 8.0, TOP + 41.0 + k as f32 * 32.0, cw - 8.0, TOP + 69.0 + k as f32 * 32.0);
        let label = |r: D2D_RECT_F| rect(x + 47.0, r.top, cw - 56.0, r.bottom);
        let icon = |r: D2D_RECT_F| rect(x + 16.0, r.top, x + 38.0, r.bottom);
        lucide(rt, "laptop", icon(row(0)), 18.0, &soft);
        txt("This computer", &g.side, label(row(0)), &white);
        if hov(Act::Folder) {
            rt.FillRoundedRectangle(&rrect(row(1), 5.0), &b(C_HOVER)?);
        }
        lucide(rt, "folder", icon(row(1)), 18.0, &soft);
        // the folder the app names: the git repository the session's shell worked in, else the session's
        // own folder; a scratch session with neither has no folder yet
        let git = set.session.as_ref().and_then(|id| APP_GIT.lock().unwrap().as_ref().and_then(|m| m.get(id).cloned()));
        let place = git.clone().unwrap_or_else(|| set.folder.clone());
        let folder = if git.is_none() && set.folder.contains("scratch-workspaces") { "Choose folder\u{2026}".to_string() } else { place.rsplit(['\\', '/']).find(|p| !p.is_empty()).unwrap_or(&place).to_string() };
        txt(&folder, &g.side, label(row(1)), &white);
        hits.push((row(1), Act::Folder));
        // its branch on a row of its own, as the app shows it
        let branch = git_branch(&place);
        let dy = if branch.is_some() { 32.0 } else { 0.0 };
        if let Some(br) = &branch {
            lucide(rt, "git-branch", icon(row(2)), 18.0, &soft);
            txt(br, &g.side, label(row(2)), &white);
        }
        let rc_row = if branch.is_some() { 3 } else { 2 };
        lucide(rt, "monitor", icon(row(rc_row)), 18.0, &soft);
        txt("Remote Control", &g.side, label(row(rc_row)), &white);
        // on: the helper is restarted with --remote-control, so claude.ai/code and the app can drive it
        let on = REMOTE.load(Relaxed);
        let sw = rect(cw - 45.0, TOP + 112.0 + dy, cw - 17.0, TOP + 128.0 + dy);
        rt.FillRoundedRectangle(&rrect(sw, 8.0), &b(if on { C_BLUE } else { 0x4A4A4A })?);
        rt.FillEllipse(&D2D1_ELLIPSE { point: windows_numerics::Vector2 { X: if on { sw.right - 8.0 } else { sw.left + 8.0 }, Y: sw.top + 8.0 }, radiusX: 5.0, radiusY: 5.0 }, &white);
        hits.push((row(rc_row), Act::Remote));

        rt.FillRectangle(&rect(x + 16.0, TOP + 144.0 + dy, cw - 16.0, TOP + 145.0 + dy), &b(C_LINE)?);
        // Context: how full, tokens in use against the window, a bar, then what it is made of
        txt("Context", &g.small, rect(x + 17.0, TOP + 157.0 + dy, cw - 16.0, TOP + 179.0 + dy), &white);
        if let Some(id) = set.session.as_ref() {
            if std::env::var_os("SHELLBITS_SNAPSHOT").is_none() {
                if REPORT_ASKED.lock().unwrap().as_str() != id.as_str() {
                    fetch_report(id, &set.folder);
                }
            }
        }
        let report = REPORT.lock().unwrap().clone().filter(|r| Some(&r.0) == set.session.as_ref());
        let rows: Option<Vec<(u32, String, f64)>> = report.as_ref().map(|r| r.1.iter().map(|(n, t)| (report_colour(n), n.clone(), *t)).collect());
        let use_ = report.as_ref().map(|r| (r.2, r.3)).or(*CONTEXT_TOKENS.lock().unwrap());
        let pct = report.as_ref().map(|r| (r.2 / r.3 * 100.0) as f32).or(*CONTEXT.lock().unwrap());
        // the CLI's own rows when its report is in, else this window's estimate
        let rows: Vec<(u32, String, f64)> = match (rows, use_) {
            (Some(mut r), _) => {
                r.sort_by_key(|x| report_rank(&x.1));
                r
            }
            (None, Some((used, window))) => { let (m, k) = context_parts(&set.folder); breakdown(used, window, m, k).into_iter().map(|(c, n, t)| (c, n.to_string(), t)).collect() }
            _ => Vec::new(),
        };
        txt(&pct.map(|p| format!("{p:.0}% used")).unwrap_or_else(|| "\u{2013}".into()), &g.small, rect(x + 17.0, TOP + 187.0 + dy, cw - 130.0, TOP + 209.0 + dy), &white);
        if let Some((used, window)) = use_ {
            let t = format!("{} / {}", tokens(used), tokens(window));
            txt(&t, &g.small, rect(cw - 16.0 - measure(g, &t) - 2.0, TOP + 187.0 + dy, cw - 8.0, TOP + 209.0 + dy), &soft);
        }
        let bar = rect(x + 17.0, TOP + 212.0 + dy, cw - 16.0, TOP + 215.0 + dy);
        rt.FillRoundedRectangle(&rrect(bar, 1.5), &b(0x3A3A3A)?);
        if let Some((used, window)) = use_ {
            // one segment per row, in the row's colour, like the app's bar
            let _ = used;
            let mut bx = bar.left;
            for (colour, name, n) in rows.iter().map(|r| (r.0, r.1.as_str(), r.2)) {
                if name == "Free space" || name == "Autocompact buffer" || name.contains("deferred") { continue; }
                let w = (bar.right - bar.left) * (n / window) as f32;
                if w > 0.0 {
                    rt.FillRectangle(&rect(bx, bar.top, (bx + w).min(bar.right), bar.bottom), &b(colour)?);
                    bx += w + if w > 2.0 { 1.0 } else { 0.0 };
                }
            }
        } else if let Some(p) = pct {
            rt.FillRoundedRectangle(&rrect(rect(bar.left, bar.top, bar.left + (bar.right - bar.left) * p / 100.0, bar.bottom), 1.5), &b(C_BLUE)?);
        }
        let mut py = TOP + 223.0 + dy;
        if let Some((used, window)) = use_ {
            let mut block = 0;
            for (colour, name, n) in rows.iter().map(|r| (r.0, r.1.as_str(), r.2)) {
                // the app leaves a gap between its blocks; deferred tools show no share
                let (blk, _) = report_rank(name);
                if blk != block {
                    py += if blk == 1 { 24.0 } else { 6.0 };
                    block = blk;
                }
                rt.FillRoundedRectangle(&rrect(rect(x + 18.0, py + 7.0, x + 27.0, py + 16.0), 2.0), &b(colour)?);
                txt(name, &g.small, rect(x + 41.0, py, cw - 130.0, py + 24.0), &soft);
                if matches!(name, "MCP tools" | "Skills" | "MCP server instructions" | "Memory files") {
                    // the app underlines the rows that list their parts with a dotted line
                    let w = measure(g, name);
                    let mut dx = 0.0;
                    while dx < w {
                        rt.FillRectangle(&rect(x + 41.0 + dx, py + 19.0, x + 42.0 + dx, py + 20.0), &dim);
                        dx += 3.0;
                    }
                    // hovering it lists what is in it
                    let k = match name { "Skills" => 0, "Memory files" => 1, "MCP tools" => 2, _ => 3 };
                    hits.push((rect(x + 41.0, py, x + 41.0 + w, py + 24.0), Act::CtxPart(k)));
                }
                let (t, share) = (tokens(n), if blk == 2 { "\u{2014}".to_string() } else { format!("{:.1}%", n / window * 100.0) });
                txt(&t, &g.small, rect(cw - 72.0 - measure(g, &t) - 2.0, py, cw - 64.0, py + 24.0), &soft);
                txt(&share, &g.small, rect(cw - 16.0 - measure(g, &share) - 2.0, py, cw - 8.0, py + 24.0), &white);
                py += 24.0;
            }
            // the app adds "N until auto-compact" and a Compact button once the context is past half full
            // (seen 2026-11-18: shown at 77% used, not at 18%)
            if used / window > 0.5 {
                let left = if report.is_some() { rows.iter().find(|r| r.1 == "Free space").map_or(0.0, |r| r.2) } else { until_compact(used, window) };
                py += 10.0;
                txt(&format!("{} until auto-compact", tokens(left)), &g.small, rect(x + 17.0, py, cw - 130.0, py + 24.0), &soft);
                let label = "Compact session";
                let lw = measure(g, label) + 16.0;
                let br = rect(cw - 16.0 - lw, py, cw - 16.0, py + 24.0);
                rt.FillRoundedRectangle(&rrect(br, 6.0), &b(if hov(Act::Compact) { 0x3A3A3A } else { 0x262626 })?);
                txt(label, &g.small, rect(br.left + 8.0, br.top, br.right, br.bottom), &soft);
                hits.push((br, Act::Compact));
                py += 28.0;
            }
            // the app's foldable list under the rows: "> Memory files  N" (click shows them, a name opens it)
            let mems = memory_files(&set.folder, set.session.as_deref());
            if !mems.is_empty() {
                py += 6.0;
                let r = rect(x + 8.0, py, cw - 8.0, py + 24.0);
                if hov(Act::MemFold) {
                    rt.FillRoundedRectangle(&rrect(r, 4.0), &b(C_HOVER)?);
                }
                let open = MEM_OPEN.load(Relaxed);
                lucide(rt, if open { "chevron-down" } else { "chevron-right" }, rect(x + 14.0, py, x + 30.0, py + 24.0), 12.0, &soft);
                txt("Memory files", &g.small, rect(x + 41.0, py, cw - 60.0, py + 24.0), &soft);
                let n = mems.len().to_string();
                txt(&n, &g.small, rect(cw - 16.0 - measure(g, &n) - 2.0, py, cw - 8.0, py + 24.0), &soft);
                hits.push((r, Act::MemFold));
                py += 24.0;
                if open {
                    for (k, m) in mems.iter().enumerate() {
                        let r = rect(x + 8.0, py, cw - 8.0, py + 24.0);
                        if hov(Act::MemFile(k)) {
                            rt.FillRoundedRectangle(&rrect(r, 4.0), &b(C_HOVER)?);
                        }
                        let name = std::path::Path::new(m).parent().and_then(|d| d.file_name()).map(|d| format!("{}/{}", d.to_string_lossy(), std::path::Path::new(m).file_name().unwrap_or_default().to_string_lossy())).unwrap_or_else(|| m.clone());
                        txt(&name, &g.small, rect(x + 41.0, py, cw - 16.0, py + 24.0), &soft);
                        hits.push((r, Act::MemFile(k)));
                        py += 24.0;
                    }
                }
            }
            py += 10.0;
            let cost = *COST.lock().unwrap();
            if cost > 0.0 {
                txt(&format!("This window's turns: ${cost:.2} at API rates"), &g.small, rect(x + 17.0, py, cw - 16.0, py + 22.0), &soft);
                py += 24.0;
            }
        }
        py += 14.0;

        // Connectors: the MCP servers this folder's sessions get (read when the folder changes)
        {
            static CONN: Mutex<Option<(String, Vec<(String, String)>)>> = Mutex::new(None);
            let mut c = CONN.lock().unwrap();
            if c.as_ref().map(|x| &x.0) != Some(&set.folder) {
                *c = Some((set.folder.clone(), folder_connectors(&set.folder)));
            }
            let mut list = c.as_ref().map(|x| x.1.clone()).unwrap_or_default();
            drop(c);
            // live status from `claude mcp list` (also has claude.ai connectors when signed in)
            if std::env::var_os("SHELLBITS_SNAPSHOT").is_none() {
                fetch_mcp(&set.folder);
            }
            let live = MCP_LIVE.lock().unwrap().clone().filter(|x| x.0 == set.folder).map(|x| x.1);
            if let Some(l) = live.as_ref().filter(|l| !l.is_empty()) {
                list = l.clone();
            }
            let redo = live.as_ref().map_or(0, |l| to_reconnect(l));
            rt.FillRectangle(&rect(x + 16.0, py, cw - 16.0, py + 1.0), &b(C_LINE)?);
            txt("Connectors", &g.small, rect(x + 17.0, py + 12.0, cw - 16.0, py + 34.0), &white);
            // the app's heading: "Connectors >", and how many need signing in again at the right
            let hw = measure(g, "Connectors");
            lucide(rt, "chevron-right", rect(x + 21.0 + hw, py + 13.0, x + 35.0 + hw, py + 33.0), 12.0, &white);
            if redo > 0 {
                let t = format!("{redo} to reconnect");
                txt(&t, &g.small, rect(cw - 16.0 - measure(g, &t) - 2.0, py + 12.0, cw - 8.0, py + 34.0), &soft);
            }
            py += 40.0;
            if list.is_empty() {
                txt("None set up for this folder", &g.small, rect(x + 17.0, py, cw - 16.0, py + 24.0), &soft);
                py += 24.0;
            }
            for (name, kind) in &list {
                lucide(rt, "server", rect(x + 14.0, py, x + 32.0, py + 24.0), 14.0, &soft);
                txt(name, &g.small, rect(x + 41.0, py, cw - 90.0, py + 24.0), &white);
                txt(kind, &g.small, rect(cw - 16.0 - measure(g, kind) - 2.0, py, cw - 8.0, py + 24.0), &soft);
                py += 24.0;
            }
            py += 14.0;
        }

        // Outputs: the files this session wrote, newest first
        // ...those inside the session's own folder (scratch files elsewhere are not its outputs)
        let home = set.folder.replace('/', "\\").to_lowercase();
        let files: Vec<String> = outputs(&LOG.lock().unwrap()).into_iter().filter(|f| f.replace('/', "\\").to_lowercase().starts_with(&home)).collect();
        if !files.is_empty() {
            rt.FillRectangle(&rect(x + 16.0, py, cw - 16.0, py + 1.0), &b(C_LINE)?);
            txt("Outputs", &g.small, rect(x + 17.0, py + 12.0, cw - 16.0, py + 34.0), &white);
            py += 42.0;
            let shown = if ui.more_outputs { files.len() } else { files.len().min(5) };
            for (k, f) in files.iter().take(shown).enumerate() {
                if py + 32.0 > ch - 8.0 {
                    break;
                }
                let r = rect(x + 8.0, py, cw - 8.0, py + 28.0);
                if hov(Act::Output(k)) {
                    rt.FillRoundedRectangle(&rrect(r, 5.0), &b(C_HOVER)?);
                }
                let name = f.rsplit(['\\', '/']).next().unwrap_or(f);
                let code = ["rs", "py", "js", "ts", "tsx", "jsx", "c", "cpp", "h", "go", "java", "cs", "html", "css", "json", "toml"].contains(&name.rsplit('.').next().unwrap_or(""));
                let md = matches!(name.rsplit('.').next().unwrap_or(""), "md" | "markdown" | "txt");
                lucide(rt, if code { "code-xml" } else if md { "file-pen" } else { "file" }, icon(r), 18.0, &soft);
                txt(name, &g.side, label(r), &white);
                hits.push((r, Act::Output(k)));
                py += 32.0;
            }
            if files.len() > 5 {
                let r = rect(x + 8.0, py, x + 120.0, py + 24.0);
                txt(if ui.more_outputs { "Show less" } else { "Show more" }, &g.small, rect(x + 17.0, py, cw - 16.0, py + 24.0), &dim);
                hits.push((r, Act::MoreOutputs));
                py += 32.0;
            }
        }
        outputs_list = files;
        // Changes: lines this session added and removed (the app's "+14,237 -693"); a click opens the diff pane
        // git's count when the session works in a repository (what the app shows), else its edits' count
        let in_git = set.session.as_ref().is_some_and(|id| APP_GIT.lock().unwrap().as_ref().is_some_and(|m| m.contains_key(id)));
        let counted = set.session.as_ref().and_then(|id| if in_git { git_changes(id) } else { changes_for(id) });
        if let Some((a, d)) = counted.filter(|c| c.0 + c.1 > 0) {
            if py + 70.0 < ch {
                rt.FillRectangle(&rect(x + 16.0, py, cw - 16.0, py + 1.0), &b(C_LINE)?);
                txt("Changes", &g.small, rect(x + 17.0, py + 12.0, cw - 16.0, py + 34.0), &white);
                if in_git {
                    // the app's "Create PR" button, right of the heading
                    let label = "Create PR";
                    let lw = measure(g, label) + 16.0;
                    let br = rect(cw - 16.0 - lw, py + 11.0, cw - 16.0, py + 35.0);
                    rt.FillRoundedRectangle(&rrect(br, 6.0), &b(if hov(Act::CreatePr) { 0x3A3A3A } else { 0x262626 })?);
                    txt(label, &g.small, rect(br.left + 8.0, br.top, br.right, br.bottom), &soft);
                    hits.push((br, Act::CreatePr));
                }
                py += 42.0;
                let r = rect(x + 8.0, py, cw - 8.0, py + 28.0);
                if hov(Act::ChangesRow) {
                    rt.FillRoundedRectangle(&rrect(r, 5.0), &b(C_HOVER)?);
                }
                // the app's icon: ± inside a rounded square
                let ir = icon(r);
                let (cx, cy) = ((ir.left + ir.right) / 2.0, (ir.top + ir.bottom) / 2.0);
                rt.DrawRoundedRectangle(&rrect(rect(cx - 7.0, cy - 7.0, cx + 7.0, cy + 7.0), 2.5), &soft, 1.3, None);
                lucide(rt, "diff", rect(cx - 9.0, cy - 9.0, cx + 9.0, cy + 9.0), 9.0, &soft);
                let plus = format!("+{}", thousands(a));
                txt(&plus, &g.small, rect(x + 47.0, py, cw - 16.0, py + 28.0), &b(0x3FB950)?);
                txt(&format!("\u{2212}{}", thousands(d)), &g.small, rect(x + 47.0 + measure(g, &plus) + 8.0, py, cw - 16.0, py + 28.0), &b(0xF85149)?);
                hits.push((r, Act::ChangesRow));
                py += 32.0;
            }
        }
        // Background tasks: what the session left running, then how many finished (the app's section)
        if let Some((run, fin)) = set.session.as_ref().and_then(|id| bg_for(id)).filter(|b| !b.0.is_empty() || b.1 > 0) {
            if py + 60.0 < ch {
                rt.FillRectangle(&rect(x + 16.0, py, cw - 16.0, py + 1.0), &b(C_LINE)?);
                txt("Background tasks", &g.small, rect(x + 17.0, py + 12.0, cw - 16.0, py + 34.0), &white);
                py += 42.0;
                for (d, _) in run.iter().rev().take(5) {
                    if py + 28.0 > ch { break; }
                    let ir = icon(rect(x + 8.0, py, cw - 8.0, py + 28.0));
                    let (cx, cy) = ((ir.left + ir.right) / 2.0, (ir.top + ir.bottom) / 2.0);
                    rt.DrawEllipse(&D2D1_ELLIPSE { point: windows_numerics::Vector2 { X: cx, Y: cy }, radiusX: 5.0, radiusY: 5.0 }, &b(C_ACCENT)?, 1.5, None);
                    txt(d, &g.small, rect(x + 47.0, py, cw - 16.0, py + 28.0), &soft);
                    py += 28.0;
                }
                if fin > 0 && py + 28.0 <= ch {
                    txt("\u{2713}", &g.small, icon(rect(x + 8.0, py, cw - 8.0, py + 28.0)), &soft);
                    txt(&format!("{fin} finished"), &g.small, rect(x + 47.0, py, cw - 16.0, py + 28.0), &dim);
                    py += 28.0;
                }
                py += 4.0;
            }
        }
        let tasks_top = py;
        // the app's panel has no task list (the plan card above the message box shows it)
        let todos: Vec<(String, String)> = Vec::new();
        if !todos.is_empty() {
            rt.FillRectangle(&rect(x + 16.0, tasks_top, cw - 16.0, tasks_top + 1.0), &b(C_LINE)?);
            let done = todos.iter().filter(|t| t.1 == "completed").count();
            txt(&format!("Tasks  {done}/{}", todos.len()), &g.small, rect(x + 17.0, tasks_top + 10.0, cw - 16.0, tasks_top + 32.0), &white);
            for (k, (t, status)) in todos.iter().enumerate() {
                let yy = tasks_top + 40.0 + k as f32 * 26.0;
                if yy + 24.0 > ch {
                    break;
                }
                let (gl, col) = match status.as_str() {
                    "completed" => ("\u{2713}", C_DIM),
                    "in_progress" => ("\u{25CF}", C_ACCENT),
                    _ => ("\u{25CB}", C_DIM),
                };
                txt(gl, &g.small, rect(x + 16.0, yy, x + 34.0, yy + 22.0), &b(col)?);
                txt(t, &g.small, rect(x + 38.0, yy, cw - 16.0, yy + 22.0), &b(if status == "completed" { C_DIM } else { 0xFFFFFF })?);
            }
        }
    }

    // ---- conversation ----
    let main_l = side() + 1.0;
    let main_r = cw - right;
    let width = COL.min(main_r - main_l - 48.0);
    let x0 = col_x(main_l, cw, main_r, width);
    let view_top = TOP;
    let card_h = task_card_h(&TODOS.lock().unwrap());
    // the app shows its status line only while Claude is working
    let status_h = if BUSY.load(Relaxed) { 30.0 } else { 0.0 };
    let view_bot = ch - BOTTOM - 8.0 - card_h - status_h - if card_h > 0.0 { 8.0 } else { 0.0 };
    // Laying the whole conversation out again on every repaint made a long session crawl (85 ms a
    // frame at 4,000 entries): the laid-out items are kept and only rebuilt when something that
    // shapes them changes - the entries, the newest text (streaming), the width, what is expanded.
    let key = {
        let l = LOG.lock().unwrap();
        let tail: usize = l.iter().rev().take(3).map(|e| e.text.len() + e.kind.clone() as usize).sum();
        (l.len(), tail, width.to_bits(), ui.expanded.len(), ui.expanded.iter().sum::<usize>())
    };
    if THUMBS_NEW.swap(false, Relaxed) {
        ui.items_key = None; // a picture finished decoding: lay out again with it
    }
    if ui.items_key != Some(key) {
        let log = LOG.lock().unwrap().clone();
        ui.items = build(g, &log, width, ui);
    }
    let log_is_empty = key.0 == 0;
    // moved out while drawing (so the rest of `ui` stays free to change); the key goes back with them
    let items = std::mem::take(&mut ui.items);
    ui.items_key = None;
    let total: f32 = items.iter().map(|(_, h)| h + 20.0).sum::<f32>() + 40.0;
    let max = (total - (view_bot - view_top)).max(0.0);
    if ui.stick {
        ui.scroll = max;
        // snapshots can look further up: SHELLBITS_SCROLL_UP=<pixels above the end>
        if let Some(up) = std::env::var("SHELLBITS_SCROLL_UP").ok().and_then(|v| v.parse::<f32>().ok()) {
            ui.scroll = max - up;
        }
    }
    // Find in page: which items match, and jump to the current one when asked
    let find = FIND.lock().unwrap().clone();
    let hits_found: Vec<usize> = find.as_ref().map(|f| find_hits(&items.iter().map(|(it, _)| item_text(it)).collect::<Vec<_>>(), &f.0)).unwrap_or_default();
    let cur_hit = find.as_ref().filter(|_| !hits_found.is_empty()).map(|f| hits_found[f.1 % hits_found.len()]);
    if let (Some(f), Some(c)) = (find.as_ref(), cur_hit) {
        if f.2 {
            let top: f32 = items.iter().take(c).map(|(_, h)| h + 20.0).sum();
            ui.scroll = (top - 60.0).clamp(0.0, max);
            ui.stick = false;
            if let Some(x) = FIND.lock().unwrap().as_mut() { x.2 = false; }
        }
    }
    ui.scroll = ui.scroll.clamp(0.0, max);
    rt.PushAxisAlignedClip(&rect(main_l, view_top, main_r, view_bot), D2D1_ANTIALIAS_MODE_ALIASED);
    if log_is_empty {
        txt("\u{2731}", &g.head, rect(x0, view_top + 160.0, x0 + width, view_top + 190.0), &b(C_ACCENT)?);
        txt("What should we work on?", &g.side, rect(x0, view_top + 192.0, x0 + width, view_top + 220.0), &white);
    }
    let mut y = view_top + 24.0 - ui.scroll;
    for (k, (item, h)) in items.iter().enumerate() {
        if hits_found.contains(&k) && !matches!(item, Item::Text(..)) && y + h >= view_top && y <= view_bot {
            // a matching message: a faint accent wash, stronger on the current match
            let a = if cur_hit == Some(k) { 0.22 } else { 0.09 };
            rt.FillRoundedRectangle(&rrect(rect(x0 - 10.0, y - 6.0, x0 + width + 10.0, y + h + 6.0), 8.0), &rt.CreateSolidColorBrush(&D2D1_COLOR_F { r: 0.30, g: 0.76, b: 1.0, a }, None)?);
        }
        if y + h >= view_top && y <= view_bot {
            match item {
                Item::User(l, raw, thumbs) => {
                    let m = metrics(l);
                    let bw = m.widthIncludingTrailingWhitespace + 30.0;
                    let text_h = if raw.trim().is_empty() { 0.0 } else { m.height + 22.0 };
                    let r = rect(x0 + width - bw, y, x0 + width, y + text_h);
                    msgs.push((rect(r.left, y, r.right, y + h), raw.clone()));
                    if text_h > 0.0 {
                        rt.FillRoundedRectangle(&rrect(r, 12.0), &b(C_BUBBLE)?);
                        rt.DrawTextLayout(windows_numerics::Vector2 { X: r.left + 15.0, Y: y + 11.0 }, l, &white, D2D1_DRAW_TEXT_OPTIONS_NONE);
                    }
                    // pictures: right-aligned in a row under the bubble, rounded corners
                    let mut px = x0 + width;
                    let py = y + if text_h > 0.0 { text_h + 8.0 } else { 0.0 };
                    for (bm, tw, th) in thumbs.iter().rev() {
                        let pr = rect(px - tw, py, px, py + th);
                        let Some(bm) = bm else {
                            rt.FillRoundedRectangle(&rrect(pr, 8.0), &b(0x2A2A2A)?);
                            px -= tw + 8.0;
                            continue;
                        };
                        let layer = rt.CreateLayer(None)?;
                        let geo: ID2D1Factory = rt.GetFactory()?;
                        let rr = geo.CreateRoundedRectangleGeometry(&rrect(pr, 8.0))?;
                        let params = D2D1_LAYER_PARAMETERS { contentBounds: pr, geometricMask: std::mem::ManuallyDrop::new(Some(rr.into())), maskAntialiasMode: D2D1_ANTIALIAS_MODE_PER_PRIMITIVE, maskTransform: windows_numerics::Matrix3x2::identity(), opacity: 1.0, opacityBrush: std::mem::ManuallyDrop::new(None), layerOptions: D2D1_LAYER_OPTIONS_NONE };
                        rt.PushLayer(&params, &layer);
                        rt.DrawBitmap(bm, Some(&pr), 1.0, D2D1_BITMAP_INTERPOLATION_MODE_LINEAR, None);
                        rt.PopLayer();
                        px -= tw + 8.0;
                    }
                }
                Item::Text(parts, raw) => {
                    msgs.push((rect(x0, y, x0 + width, y + h), raw.clone()));
                    let mut yy = y;
                    for part in parts {
                        match part {
                            Part::Code(l, code, lang) => {
                                let m = metrics(l);
                                let r = rect(x0, yy, x0 + width, yy + m.height + 28.0);
                                rt.FillRoundedRectangle(&rrect(r, 8.0), &b(0x141414)?);
                                rt.DrawRoundedRectangle(&rrect(rect(r.left + 0.5, r.top + 0.5, r.right - 0.5, r.bottom - 0.5), 8.0), &b(C_LINE)?, 1.0, None);
                                rt.DrawTextLayout(windows_numerics::Vector2 { X: x0 + 14.0, Y: yy + 14.0 }, l, &b(0xE6E6E6)?, D2D1_DRAW_TEXT_OPTIONS_NONE);
                                // copy button in the block's top right corner
                                let k = codes.len();
                                codes.push(code.clone());
                                let cb = rect(r.right - 30.0, r.top + 4.0, r.right - 4.0, r.top + 28.0);
                                if hov(Act::CopyCode(k)) {
                                    rt.FillRoundedRectangle(&rrect(cb, 5.0), &b(C_HOVER)?);
                                }
                                lucide(rt, "copy", cb, 13.0, &dim);
                                if !lang.is_empty() {
                                    // the language, left of the copy button, like the app's code header
                                    let lw = measure(g, lang) + 4.0;
                                    txt(lang, &g.small, rect(cb.left - lw - 6.0, cb.top, cb.left - 4.0, cb.bottom), &dim);
                                }
                                hits.push((cb, Act::CopyCode(k)));
                                yy += m.height + 38.0;
                            }
                            Part::Text(l, part_links, plain, indent, after) => {
                                let x0 = x0 + indent;
                                if *indent > 0.0 {
                                    rt.FillEllipse(&D2D1_ELLIPSE { point: windows_numerics::Vector2 { X: x0 - indent + 14.0, Y: yy + 11.5 }, radiusX: 2.4, radiusY: 2.4 }, &white);
                                }
                                // Find: every match gets its own highlight, the current message's in orange
                                if let Some(q) = find.as_ref().map(|f| f.0.as_str()).filter(|q| !q.is_empty()) {
                                    let col = if cur_hit == Some(k) { 0xFF9632 } else { 0xC9A227 };
                                    for (start, len) in match_ranges(plain, q) {
                                        let mut boxes = [DWRITE_HIT_TEST_METRICS::default(); 4];
                                        let mut n = 0u32;
                                        if l.HitTestTextRange(start, len, x0, yy, Some(&mut boxes), &mut n).is_ok() {
                                            for m in &boxes[..(n as usize).min(4)] {
                                                rt.FillRoundedRectangle(&rrect(rect(m.left - 1.0, m.top + 1.0, m.left + m.width + 1.0, m.top + m.height - 1.0), 3.0), &b(col)?);
                                            }
                                        }
                                    }
                                }
                                // each link becomes a click zone over the boxes its text occupies
                                for (start, len, url) in part_links {
                                    let mut boxes = [DWRITE_HIT_TEST_METRICS::default(); 8];
                                    let mut n = 0u32;
                                    if (safe_link(url) || file_link(url).is_some()) && l.HitTestTextRange(*start, *len, x0, yy, Some(&mut boxes), &mut n).is_ok() {
                                        for m in &boxes[..(n as usize).min(8)] {
                                            hits.push((rect(m.left, m.top, m.left + m.width, m.top + m.height), Act::Link(links.len())));
                                        }
                                        links.push(url.clone());
                                    }
                                }
                                // inline code: the app's #2A2A2A box with 4 px corners behind it
                                for (start, len, _) in part_links.iter().filter(|x| x.2 == CODE_MARK) {
                                    let mut boxes = [DWRITE_HIT_TEST_METRICS::default(); 4];
                                    let mut n = 0u32;
                                    if l.HitTestTextRange(*start, *len, x0, yy, Some(&mut boxes), &mut n).is_ok() {
                                        for m in &boxes[..(n as usize).min(4)] {
                                            rt.FillRoundedRectangle(&rrect(rect(m.left - 3.0, m.top + 1.0, m.left + m.width + 3.0, m.top + m.height - 1.0), 4.0), &b(0x2A2A2A)?);
                                        }
                                    }
                                }
                                rt.DrawTextLayout(windows_numerics::Vector2 { X: x0, Y: yy }, l, &white, D2D1_DRAW_TEXT_OPTIONS_NONE);
                                yy += metrics(l).height + after;
                            }
                            Part::Table { widths, rows } => {
                                // header row, then rows parted by hairlines; no vertical rules
                                let total: f32 = widths.iter().sum();
                                for (r, (rh, cells)) in rows.iter().enumerate() {
                                    let mut cx = x0;
                                    for (c, (l, cell_links)) in cells.iter().enumerate() {
                                        // links in a cell are click zones too
                                        for (start, len, url) in cell_links {
                                            let mut boxes = [DWRITE_HIT_TEST_METRICS::default(); 8];
                                            let mut n = 0u32;
                                            if (safe_link(url) || file_link(url).is_some()) && l.HitTestTextRange(*start, *len, cx + CELL_PAD, yy + 8.0, Some(&mut boxes), &mut n).is_ok() {
                                                for m in &boxes[..(n as usize).min(8)] {
                                                    hits.push((rect(m.left, m.top, m.left + m.width, m.top + m.height), Act::Link(links.len())));
                                                }
                                                links.push(url.clone());
                                            }
                                        }
                                        rt.DrawTextLayout(windows_numerics::Vector2 { X: cx + CELL_PAD, Y: yy + 8.0 }, l, &white, D2D1_DRAW_TEXT_OPTIONS_CLIP);
                                        cx += widths[c];
                                    }
                                    yy += rh;
                                    rt.FillRectangle(&rect(x0, yy - 1.0, x0 + total, yy), &b(if r == 0 { 0x4A4A4A } else { C_LINE })?);
                                }
                                yy += 10.0;
                            }
                        }
                    }
                }
                Item::Group { start, label, target, lines, open, live } => {
                    let r = rect(x0, y, x0 + width, y + 22.0);
                    let col = if hov(Act::Group(*start, *open)) { 0xD0D0D0 } else { C_DIM };
                    let chev = if *open { "\u{02C5}" } else { "\u{203A}" };
                    match target {
                        // "Read" dim, the file name brighter, as the app shows one file step
                        Some(t) => {
                            let lx = x0 + measure_side(g, label) + 8.0;
                            txt(label, &g.side, r, &b(col)?);
                            txt(&format!("{t}  {chev}"), &g.side, rect(lx, r.top, r.right, r.bottom), &white);
                        }
                        None => txt(&format!("{label}  {chev}"), &g.side, r, &b(col)?),
                    }
                    if live.is_some() {
                        // the app's "View live output" link after a background command
                        let lx = x0 + measure_side(g, &format!("{label}  {chev}")) + measure_side(g, target.as_deref().unwrap_or("")) + 14.0;
                        let lr = rect(lx, r.top, lx + measure_side(g, "View live output") + 4.0, r.bottom);
                        txt("View live output", &g.side, lr, &b(if hov(Act::LiveOutput(*start)) { 0xFFFFFF } else { 0xD0D0D0 })?);
                        hits.push((lr, Act::LiveOutput(*start)));
                    }
                    hits.push((rect(r.left, r.top, if live.is_some() { x0 + measure_side(g, label) + 40.0 } else { r.right }, r.bottom), Act::Group(*start, *open)));
                    let mut yy = y + 26.0;
                    for l in lines {
                        let lh = metrics(l).height;
                        rt.FillRectangle(&rect(x0 + 6.0, yy, x0 + 7.0, yy + lh), &b(0x3A3A3A)?);
                        rt.DrawTextLayout(windows_numerics::Vector2 { X: x0 + 18.0, Y: yy }, l, &b(0xA8A8A8)?, D2D1_DRAW_TEXT_OPTIONS_NONE);
                        yy += lh + 6.0;
                    }
                }
                Item::Permission(i, l, buttons, question) => {
                    let r = rect(x0, y, x0 + width, y + h);
                    rt.FillRoundedRectangle(&rrect(r, 10.0), &b(0x232323)?);
                    rt.DrawRoundedRectangle(&rrect(rect(r.left + 0.5, r.top + 0.5, r.right - 0.5, r.bottom - 0.5), 10.0), &b(0x4A4A4A)?, 1.0, None);
                    rt.DrawTextLayout(windows_numerics::Vector2 { X: x0 + 16.0, Y: y + 14.0 }, l, &white, D2D1_DRAW_TEXT_OPTIONS_NONE);
                    if *question {
                        // one row per option, numbered like the app's question card, then Skip
                        let mut by = y + 14.0 + metrics(l).height + 14.0;
                        for (k, label) in buttons.iter().enumerate() {
                            let br = rect(x0 + 16.0, by, x0 + width - 16.0, by + 34.0);
                            rt.FillRoundedRectangle(&rrect(br, 7.0), &b(if hov(Act::Pick(*i, k)) { 0x3A3A3A } else { 0x2C2C2C })?);
                            txt(&format!("{}   {}", k + 1, label), &g.side, rect(br.left + 12.0, br.top, br.right - 8.0, br.bottom), &white);
                            hits.push((br, Act::Pick(*i, k)));
                            by += 40.0;
                        }
                        let sr = rect(x0 + 16.0, by, x0 + 106.0, by + 30.0);
                        rt.FillRoundedRectangle(&rrect(sr, 6.0), &b(if hov(Act::Deny(*i)) { 0x3A3A3A } else { 0x2E2E2E })?);
                        txt("Skip", &g.head, rect(sr.left + 30.0, sr.top, sr.right, sr.bottom), &white);
                        hits.push((sr, Act::Deny(*i)));
                    } else {
                        let by = r.bottom - 44.0;
                        let ar = rect(x0 + 16.0, by, x0 + 136.0, by + 30.0);
                        let dr = rect(x0 + 144.0, by, x0 + 264.0, by + 30.0);
                        rt.FillRoundedRectangle(&rrect(ar, 6.0), &b(if hov(Act::Allow(*i)) { 0xF0F0F0 } else { 0xE6E6E6 })?);
                        txt(&buttons[0], &g.head, rect(ar.left + 14.0, ar.top, ar.right, ar.bottom), &b(0x111111)?);
                        rt.FillRoundedRectangle(&rrect(dr, 6.0), &b(if hov(Act::Deny(*i)) { 0x3A3A3A } else { 0x2E2E2E })?);
                        txt(&buttons[1], &g.head, rect(dr.left + 14.0, dr.top, dr.right, dr.bottom), &white);
                        hits.push((ar, Act::Allow(*i)));
                        hits.push((dr, Act::Deny(*i)));
                    }
                }
                Item::Info(l) => rt.DrawTextLayout(windows_numerics::Vector2 { X: x0, Y: y }, l, &dim, D2D1_DRAW_TEXT_OPTIONS_NONE),
            }
        }
        y += h + 20.0;
    }
    // copy button under the message the mouse is on (a reply: left, your message: right)
    if let Some((r, _)) = ui.hover_msg.and_then(|i| msgs.get(i)).cloned() {
        let i = ui.hover_msg.unwrap_or(0);
        let mine = r.right >= x0 + width - 1.0 && r.left > x0 + 1.0;
        let bx = if mine { r.right - 28.0 } else { r.left };
        let br = rect(bx, r.bottom + 2.0, bx + 28.0, r.bottom + 26.0);
        if hov(Act::CopyMsg(i)) {
            rt.FillRoundedRectangle(&rrect(br, 5.0), &b(C_HOVER)?);
        }
        lucide(rt, "copy", br, 14.0, &dim);
        hits.push((br, Act::CopyMsg(i)));
        // its time, beside the button (messages on screen are the log's prompts and replies, in order)
        let t = LOG.lock().unwrap().iter().filter(|e| matches!(e.kind, Kind::User | Kind::Assistant) && !e.text.trim().is_empty()).nth(i).map(|e| local_time(&e.time)).unwrap_or_default();
        if !t.is_empty() {
            let tw = 70.0;
            let tr = if mine { rect(br.left - tw - 4.0, br.top, br.left - 4.0, br.bottom) } else { rect(br.right + 6.0, br.top, br.right + 6.0 + tw, br.bottom) };
            txt(&t, &g.small, tr, &dim);
        }
    }
    if ui.scroll < max - 120.0 {
        let c = windows_numerics::Vector2 { X: x0 + width / 2.0, Y: view_bot - 30.0 };
        let br = rect(c.X - 17.0, c.Y - 17.0, c.X + 17.0, c.Y + 17.0);
        rt.FillEllipse(&D2D1_ELLIPSE { point: c, radiusX: 17.0, radiusY: 17.0 }, &b(if hov(Act::ToBottom) { 0x3A3A3A } else { 0x2C2C2C })?);
        rt.DrawEllipse(&D2D1_ELLIPSE { point: c, radiusX: 16.5, radiusY: 16.5 }, &b(C_SEL)?, 1.0, None);
        lucide(rt, "arrow-down", br, 16.0, &white);
        hits.push((br, Act::ToBottom));
    }
    rt.PopAxisAlignedClip();
    ui.items = items;
    ui.items_key = Some(key);
    if let Some(f) = find.as_ref() {
        let br = rect(main_r - 336.0, view_top + 8.0, main_r - 16.0, view_top + 44.0);
        rt.FillRoundedRectangle(&rrect(br, 8.0), &b(0x2B2B2B)?);
        rt.DrawRoundedRectangle(&rrect(rect(br.left + 0.5, br.top + 0.5, br.right - 0.5, br.bottom - 0.5), 8.0), &b(C_LINE)?, 1.0, None);
        let fe = HWND(FEDIT.load(Relaxed) as *mut c_void);
        let s = eff_dpi(GetParent(fe).unwrap_or_default()) / 96.0;
        let _ = SetWindowPos(fe, None, ((br.left + 12.0) * s) as i32, ((br.top + 9.0) * s) as i32, (140.0 * s) as i32, (19.0 * s) as i32, SWP_NOZORDER | SWP_NOACTIVATE);
        let count = if f.0.is_empty() { String::new() } else if hits_found.is_empty() { "No results".into() } else { format!("{} of {}", f.1 % hits_found.len() + 1, hits_found.len()) };
        txt(&count, &g.small, rect(br.left + 160.0, br.top, br.right - 88.0, br.bottom), &dim);
        for (k, (gl, act)) in [("chevron-up", Act::FindPrev), ("chevron-down", Act::FindNext), ("x", Act::FindClose)].into_iter().enumerate() {
            let r = rect(br.right - 84.0 + k as f32 * 26.0, br.top + 6.0, br.right - 60.0 + k as f32 * 26.0, br.bottom - 6.0);
            if hov(act) { rt.FillRoundedRectangle(&rrect(r, 4.0), &b(C_HOVER)?); }
            lucide(rt, gl, r, 14.0, &soft);
            hits.push((r, act));
        }
    }

    // ---- task card + status line, pinned above the message box (as in the app) ----
    let todos = TODOS.lock().unwrap().clone();
    let mut sy = ch - BOTTOM - 8.0 - status_h;
    if card_h > 0.0 {
        let top = sy - card_h - 8.0;
        let card = rect(x0 - 1.0, top, x0 + width + 2.0, top + card_h); // measured against the app
        rt.FillRoundedRectangle(&rrect(card, 10.0), &b(0x1F1F1F)?);
        rt.DrawRoundedRectangle(&rrect(rect(card.left + 0.5, card.top + 0.5, card.right - 0.5, card.bottom - 0.5), 10.0), &b(C_LINE)?, 1.0, None);
        // the app's plan card: a dim heading, then each step with its mark
        txt("Plan from before your last message", &g.small, rect(x0 + 14.0, top + 10.0, x0 + width, top + 30.0), &dim);
        for (k, (t, status)) in todos.iter().take(8).enumerate() {
            let yy = top + 32.0 + k as f32 * 28.0;
            let c = windows_numerics::Vector2 { X: x0 + 22.0, Y: yy + 14.0 };
            match status.as_str() {
                "completed" => {
                    rt.DrawEllipse(&D2D1_ELLIPSE { point: c, radiusX: 6.5, radiusY: 6.5 }, &dim, 1.2, None);
                    lucide(rt, "check", rect(c.X - 6.0, c.Y - 6.0, c.X + 6.0, c.Y + 6.0), 9.0, &dim);
                }
                "in_progress" => {
                    // a white ring with three dots inside
                    rt.DrawEllipse(&D2D1_ELLIPSE { point: c, radiusX: 6.5, radiusY: 6.5 }, &white, 1.3, None);
                    for dx in [-3.0f32, 0.0, 3.0] {
                        rt.FillEllipse(&D2D1_ELLIPSE { point: windows_numerics::Vector2 { X: c.X + dx, Y: c.Y }, radiusX: 0.9, radiusY: 0.9 }, &white);
                    }
                }
                _ => {
                    // a dashed ring: twelve short strokes round the circle
                    for s in 0..12 {
                        let a = s as f32 * std::f32::consts::PI / 6.0;
                        let (p0, p1) = (a, a + 0.28);
                        rt.DrawLine(
                            windows_numerics::Vector2 { X: c.X + 6.5 * p0.cos(), Y: c.Y + 6.5 * p0.sin() },
                            windows_numerics::Vector2 { X: c.X + 6.5 * p1.cos(), Y: c.Y + 6.5 * p1.sin() },
                            &dim, 1.2, None,
                        );
                    }
                }
            }
            txt(t, &g.side, rect(x0 + 35.0, yy, x0 + width, yy + 28.0), &if status == "in_progress" { white.clone() } else { dim.clone() });
        }
    }
    if status_h > 0.0 {
        // spinner (a turning asterisk), what is happening, how long, and a chevron
        let busy = BUSY.load(Relaxed);
        let spin = ["\u{2722}", "\u{2733}", "\u{2734}", "\u{2735}"][ui.anim as usize % 4];
        txt(if busy { spin } else { "\u{2713}" }, &g.small, rect(x0 + 2.0, sy, x0 + 20.0, sy + 26.0), &b(C_ACCENT)?);
        let what = todos.iter().find(|t| t.1 == "in_progress").map(|t| t.0.clone());
        let ms = windows::Win32::System::SystemInformation::GetTickCount64().saturating_sub(BUSY_SINCE.load(Relaxed));
        let mut line = match (&what, busy) {
            (Some(w), true) => format!("{w}  {}", status_line(ms).trim_start_matches("Working\u{2026} ")),
            (None, true) => status_line(ms),
            (Some(w), false) => w.clone(),
            (None, false) => String::new(),
        };
        // like the app's "\u{2193} 1.9k tokens" while it writes (about 4 characters a token)
        let streamed = STREAM_CHARS.load(Relaxed);
        if busy && streamed >= 4 {
            line += &format!("  \u{00B7}  \u{2193} {} tokens", tokens((streamed / 4) as f64));
        }
        let queued = QUEUE.lock().unwrap().len();
        if queued > 0 {
            line += &format!("  \u{00B7}  {queued} queued");
        }
        txt(&format!("{line}  \u{203A}"), &g.small, rect(x0 + 24.0, sy, x0 + width, sy + 26.0), &dim);
        sy += status_h;
    }
    let _ = sy;

    // ---- composer ----
    let cr = rect(x0 - 17.0, ch - BOTTOM, x0 + width + 18.0, ch - BOTTOM + COMPOSER_H);
    rt.FillRoundedRectangle(&rrect(cr, 12.0), &b(C_LINE)?);
    rt.DrawRoundedRectangle(&rrect(rect(cr.left + 0.5, cr.top + 0.5, cr.right - 0.5, cr.bottom - 0.5), 12.0), &b(C_SEL)?, 1.0, None);
    let plus = rect(cr.left + 6.0, cr.top + 6.0, cr.left + 38.0, cr.bottom - 6.0);
    if hov(Act::Attach) {
        rt.FillRoundedRectangle(&rrect(plus, 6.0), &b(0x3A3A3A)?);
    }
    lucide(rt, "plus", plus, 21.0, &white); // measured: the app's + is 13 px across
    hits.push((plus, Act::Attach));
    let busy = BUSY.load(Relaxed);
    // the app: mic at the far right, send / stop to its left
    let mr = rect(cr.right - 40.0, cr.top + 6.0, cr.right - 8.0, cr.bottom - 6.0);
    let sr = rect(mr.left - 34.0, mr.top, mr.left - 2.0, mr.bottom);
    if hov(Act::Mic) {
        rt.FillRoundedRectangle(&rrect(mr, 6.0), &b(0x3A3A3A)?);
    }
    lucide(rt, "mic", mr, 19.0, &white);
    hits.push((mr, Act::Mic));
    if hov(Act::Stop) || hov(Act::Send) {
        rt.FillRoundedRectangle(&rrect(sr, 6.0), &b(0x3A3A3A)?);
    }
    if busy {
        rt.FillRoundedRectangle(&rrect(rect(sr.left + 10.0, sr.top + 10.0, sr.right - 10.0, sr.bottom - 10.0), 2.0), &white);
        hits.push((sr, Act::Stop));
    } else {
        lucide(rt, "arrow-up", sr, 18.0, &white);
        hits.push((sr, Act::Send));
    }
    if ui.gfx.is_some() && std::env::var_os("SHELLBITS_SNAPSHOT").is_some() {
        txt("Enter to send, Ctrl+Enter to queue for later", &g.body, rect(cr.left + 43.0, (cr.top + cr.bottom) / 2.0 - 11.0, cr.right - 48.0, cr.bottom), &b(0x8C8C8C)?);
    }
    // model / effort / permissions row
    let model = if set.model.is_empty() { MODEL_SHOWN.lock().unwrap().clone() } else { cap(&set.model) };
    let model = if model.is_empty() { "Default model".to_string() } else { model };
    let effort = cap(&set.effort);
    let mode = match set.mode.as_str() {
        "acceptEdits" => "Accept edits",
        "plan" => "Plan",
        "bypassPermissions" => "Bypass permissions",
        "auto" => "Auto",
        _ => "Manual",
    };
    let row_y = ch - BOTTOM + COMPOSER_H + 8.0;
    let (mw, ew, pw) = (measure(g, &model), measure(g, &effort), measure(g, mode));
    // right-aligned under the box, ending with the meter; gaps measured from the app: 9 px after the
    // model, 16 after the effort, the meter's centre 18 after the mode
    let ring_x = x0 + width - 5.0;
    let mut rx = (ring_x - 23.0 - (mw + ew + pw) - 25.0).round();
    for (label, w_, act, col, gap) in [(model.as_str(), mw, Act::Model, 0xFFFFFF, 9.0), (effort.as_str(), ew, Act::Effort, C_DIM, 16.0), (mode, pw, Act::Mode, 0xFFFFFF, 0.0)] {
        let r = rect(rx - 4.0, row_y, rx + w_ + 4.0, row_y + 24.0);
        if hov(act) {
            rt.FillRoundedRectangle(&rrect(r, 5.0), &b(C_HOVER)?);
        }
        txt(label, &g.small, rect(rx, row_y, rx + w_ + 20.0, row_y + 24.0), &b(col)?);
        hits.push((r, act));
        rx += w_ + gap;
    }
    // the round context meter after the row: blue progress on a grey ring, as the app
    if let Some(p) = *CONTEXT.lock().unwrap() {
        let c = windows_numerics::Vector2 { X: ring_x, Y: row_y + 12.0 };
        rt.DrawEllipse(&D2D1_ELLIPSE { point: c, radiusX: 6.0, radiusY: 6.0 }, &b(0x3A3A3A)?, 2.0, None);
        let f: ID2D1Factory = rt.GetFactory()?;
        let geo = f.CreatePathGeometry()?;
        let sink = geo.Open()?;
        let a = (p.clamp(0.0, 99.9) / 100.0) * std::f32::consts::TAU;
        sink.BeginFigure(windows_numerics::Vector2 { X: c.X, Y: c.Y - 6.0 }, D2D1_FIGURE_BEGIN_HOLLOW);
        sink.AddArc(&D2D1_ARC_SEGMENT { point: windows_numerics::Vector2 { X: c.X + 6.0 * a.sin(), Y: c.Y - 6.0 * a.cos() }, size: D2D_SIZE_F { width: 6.0, height: 6.0 }, rotationAngle: 0.0, sweepDirection: D2D1_SWEEP_DIRECTION_CLOCKWISE, arcSize: if a > std::f32::consts::PI { D2D1_ARC_SIZE_LARGE } else { D2D1_ARC_SIZE_SMALL } });
        sink.EndFigure(D2D1_FIGURE_END_OPEN);
        sink.Close()?;
        rt.DrawGeometry(&geo, &b(if p > 90.0 { 0xF2B04D } else { 0x338CED })?, 2.0, None);
    }
    let page = PAGE.load(Relaxed).max(std::env::var("SHELLBITS_PAGE").ok().and_then(|v| v.parse().ok()).unwrap_or(0)); // the env var: renders only
    if page != 0 {
        draw_page(rt, g, page, rect(side() + 1.0, TOP, cw - right, ch), cw, &mut hits, ui.hover)?;
    }
    ui.hits = hits;
    ui.links = links;
    ui.group_names = group_names;
    ui.outputs = outputs_list;
    ui.msgs = msgs;
    ui.codes = codes;
    Ok(())
}

/// The app centres the column over the whole area right of the sidebar, unless that would run
/// under the right panel.
fn col_x(left: f32, _full_right: f32, visible_right: f32, width: f32) -> f32 {
    // centred between the sidebar and the right panel, as the real app does (measured 2026-11-18:
    // message box 550-1318 = centre 934 = middle of 267..1600)
    let x = ((left + visible_right - width) / 2.0).round();
    x.min(visible_right - 24.0 - width).max(left + 24.0)
}

/// Stroke a Lucide icon (24x24 grid, 2px strokes, round caps) into `r` at `size` DIPs, like the app.
/// An outlined warning triangle with "!" centred on (cx, cy), as the app marks a stuck session.
unsafe fn warn_triangle(rt: &ID2D1DCRenderTarget, cx: f32, cy: f32, br: &ID2D1SolidColorBrush) -> windows::core::Result<()> {
    let p = |x: f32, y: f32| windows_numerics::Vector2 { X: cx + x, Y: cy + y };
    rt.DrawLine(p(0.0, -6.0), p(-6.5, 5.5), br, 1.3, None);
    rt.DrawLine(p(-6.5, 5.5), p(6.5, 5.5), br, 1.3, None);
    rt.DrawLine(p(6.5, 5.5), p(0.0, -6.0), br, 1.3, None);
    rt.DrawLine(p(0.0, -2.0), p(0.0, 1.5), br, 1.3, None);
    rt.FillEllipse(&D2D1_ELLIPSE { point: p(0.0, 3.6), radiusX: 0.8, radiusY: 0.8 }, br);
    Ok(())
}

unsafe fn lucide(rt: &ID2D1DCRenderTarget, name: &str, r: D2D_RECT_F, size: f32, br: &ID2D1SolidColorBrush) {
    let Some((_, ops)) = crate::lucide::ICONS.iter().find(|(n, _)| *n == name) else { return };
    let Ok(f) = rt.GetFactory() else { return };
    let Ok(path) = f.CreatePathGeometry() else { return };
    let Ok(sink) = path.Open() else { return };
    let s = size / 24.0;
    let (ox, oy) = (((r.left + r.right) / 2.0 - size / 2.0).round(), ((r.top + r.bottom) / 2.0 - size / 2.0).round());
    let pt = |x: f32, y: f32| windows_numerics::Vector2 { X: ox + x * s, Y: oy + y * s };
    let (mut i, mut open) = (0, false);
    while i < ops.len() {
        match ops[i] as u32 {
            0 => {
                if open {
                    sink.EndFigure(D2D1_FIGURE_END_OPEN);
                }
                sink.BeginFigure(pt(ops[i + 1], ops[i + 2]), D2D1_FIGURE_BEGIN_HOLLOW);
                open = true;
                i += 3;
            }
            1 => {
                sink.AddLine(pt(ops[i + 1], ops[i + 2]));
                i += 3;
            }
            2 => {
                sink.AddBezier(&D2D1_BEZIER_SEGMENT { point1: pt(ops[i + 1], ops[i + 2]), point2: pt(ops[i + 3], ops[i + 4]), point3: pt(ops[i + 5], ops[i + 6]) });
                i += 7;
            }
            _ => {
                if open {
                    sink.EndFigure(D2D1_FIGURE_END_CLOSED);
                    open = false;
                }
                i += 1;
            }
        }
    }
    if open {
        sink.EndFigure(D2D1_FIGURE_END_OPEN);
    }
    let _ = sink.Close();
    let props = D2D1_STROKE_STYLE_PROPERTIES { startCap: D2D1_CAP_STYLE_ROUND, endCap: D2D1_CAP_STYLE_ROUND, dashCap: D2D1_CAP_STYLE_ROUND, lineJoin: D2D1_LINE_JOIN_ROUND, ..Default::default() };
    let style = f.CreateStrokeStyle(&props, None).ok();
    rt.DrawGeometry(&path, br, 2.0 * s, style.as_ref());
}

fn cap(s: &str) -> String {
    let mut c = s.chars();
    c.next().map(|f| f.to_uppercase().collect::<String>() + c.as_str()).unwrap_or_default()
}

unsafe fn measure_side(g: &Gfx, s: &str) -> f32 {
    g.dw.CreateTextLayout(&utf16(s), &g.side, 2000.0, 30.0).map(|l| metrics(&l).widthIncludingTrailingWhitespace).unwrap_or(100.0)
}

unsafe fn measure(g: &Gfx, s: &str) -> f32 {
    g.dw.CreateTextLayout(&utf16(s), &g.small, 1000.0, 30.0).map(|l| metrics(&l).widthIncludingTrailingWhitespace).unwrap_or(60.0)
}

/// The sidebar's groups, in order: Pinned first (if any), then one per folder; each lists session
/// indexes. Pinned sessions are not repeated under their folder. `filter` keeps titles that contain it.
pub fn grouped(sessions: &[SessionInfo], pins: &[String], filter: &str) -> Vec<(String, Vec<usize>)> {
    let f = filter.to_lowercase();
    let mut groups: Vec<(String, Vec<usize>)> = Vec::new();
    let mut pinned = Vec::new();
    let hidden = archived();
    let mut arch = Vec::new();
    for (i, s) in sessions.iter().enumerate() {
        if !f.is_empty() && !s.title.to_lowercase().contains(&f) {
            continue;
        }
        if hidden.contains(&s.id) {
            if SHOW_ARCHIVED.load(Relaxed) {
                arch.push(i);
            }
            continue;
        }
        if pins.contains(&s.id) {
            pinned.push(i);
            continue;
        }
        // a group you made in the app wins over the folder
        let name = GROUP_OF.lock().unwrap().as_ref().and_then(|m| m.get(&s.id).map(|g| g.0.clone())).unwrap_or_else(|| folder_label(&s.cwd));
        match groups.iter_mut().find(|g| g.0 == name) {
            Some(g) => g.1.push(i),
            None => groups.push((name, vec![i])),
        }
    }
    // a group you made is sorted by recency too (the app's section sortBy "recency"), as `sessions` already is
    let _ = sessions.len();
    // groups you made come first, as in the app; folders after
    if let Some(m) = GROUP_OF.lock().unwrap().as_ref() {
        let mine: std::collections::HashSet<&String> = m.values().map(|v| &v.0).collect();
        groups.sort_by_key(|g| !mine.contains(&g.0));
    }
    if !pinned.is_empty() {
        // the order you dragged them into in the app
        pinned.sort_by_key(|i| pins.iter().position(|p| *p == sessions[*i].id).unwrap_or(usize::MAX));
        groups.insert(0, ("Pinned".into(), pinned));
    }
    if !arch.is_empty() {
        groups.push(("Archived".into(), arch));
    }
    groups
}

/// Session ids pinned to the top of the sidebar (kept by this app; the real app's pins live in its own store).
static PINS: Mutex<Option<Vec<String>>> = Mutex::new(None);
fn pins_file() -> std::path::PathBuf {
    std::path::PathBuf::from(std::env::var("LOCALAPPDATA").unwrap_or_default()).join("shellbits").join("claude-pins.txt")
}
fn pins() -> Vec<String> {
    // the real app's Pinned group is its own starred sessions only; this window's own pins are used
    // only when the app's records are not there
    let mut starred = STARRED.lock().unwrap().clone();
    if !starred.is_empty() {
        // in the app's pinned order (its config's dframe-local-slice.pinnedOrder holds local_<id>s)
        let order = app_pinned_order();
        let lid = APP_LOCAL_IDS.lock().unwrap().clone().unwrap_or_default();
        starred.sort_by_key(|id| lid.get(id).and_then(|l| order.iter().position(|o| o == l)).unwrap_or(usize::MAX));
        return starred;
    }
    let mut all = own_pins();
    all.extend(STARRED.lock().unwrap().iter().filter(|s| !all.contains(s)).cloned().collect::<Vec<_>>());
    all
}
/// CLI session id -> the app's local_<id>, filled with the app's records.
static APP_LOCAL_IDS: Mutex<Option<std::collections::HashMap<String, String>>> = Mutex::new(None);

fn app_pinned_order() -> Vec<String> {
    let f = std::path::PathBuf::from(std::env::var("APPDATA").unwrap_or_default()).join("Claude").join("claude_desktop_config.json");
    pinned_order(&std::fs::read_to_string(f).unwrap_or_default())
}

/// The app's pinned order from its config: ["local_<id>", ...].
pub fn pinned_order(config: &str) -> Vec<String> {
    serde_json::from_str::<serde_json::Value>(config).ok().and_then(|v| v["preferences"]["epitaxyPrefs"]["dframe-local-slice"]["pinnedOrder"].as_array().cloned())
        .unwrap_or_default().iter().filter_map(|x| x.as_str().map(|s| s.trim_start_matches("code:").to_string())).collect()
}

fn own_pins() -> Vec<String> {
    PINS.lock().unwrap().get_or_insert_with(|| std::fs::read_to_string(pins_file()).unwrap_or_default().lines().map(|l| l.trim().to_string()).filter(|l| !l.is_empty()).collect()).clone()
}
fn toggle_pin(id: &str) {
    let mut list = own_pins();
    match list.iter().position(|p| p == id) {
        Some(i) => _ = list.remove(i),
        None => list.push(id.to_string()),
    }
    let f = pins_file();
    if let Some(d) = f.parent() {
        let _ = std::fs::create_dir_all(d);
    }
    let _ = std::fs::write(f, list.join("
"));
    *PINS.lock().unwrap() = Some(list);
}

/// Sessions archived from this window (the app's own archive flag is read with its records).
static ARCHIVED: Mutex<Option<Vec<String>>> = Mutex::new(None);
fn archived_file() -> std::path::PathBuf {
    pins_file().with_file_name("claude-archived.txt")
}
fn archived() -> Vec<String> {
    ARCHIVED.lock().unwrap().get_or_insert_with(|| std::fs::read_to_string(archived_file()).unwrap_or_default().lines().map(|l| l.trim().to_string()).filter(|l| !l.is_empty()).collect()).clone()
}
/// Archived sessions listed in their own group at the end (gear menu > Show archived sessions).
static SHOW_ARCHIVED: AtomicBool = AtomicBool::new(false);

/// Archive, or bring back an archived one.
fn archive(id: &str) {
    let mut list = archived();
    if let Some(k) = list.iter().position(|x| x == id) {
        list.remove(k);
    } else {
        list.push(id.to_string());
    }
    let _ = std::fs::create_dir_all(archived_file().parent().unwrap());
    let _ = std::fs::write(archived_file(), list.join("\n"));
    *ARCHIVED.lock().unwrap() = Some(list);
}

fn folder_label(cwd: &str) -> String {
    let home = std::env::var("USERPROFILE").unwrap_or_default();
    if cwd.contains("scratch-workspaces") {
        return "No folder".into();
    }
    if cwd.eq_ignore_ascii_case(&home) {
        return "Home".into();
    }
    cwd.rsplit(['\\', '/']).next().unwrap_or(cwd).to_string()
}

// ======================= window =======================

unsafe fn paint(hwnd: HWND) {
    let t0 = std::time::Instant::now();
    paint_inner(hwnd);
    crate::flyout::paint_log("claude", t0);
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
        let dpi = eff_dpi(hwnd);
        let maximized = IsZoomed(hwnd).as_bool();
        UI.with(|u| {
            let mut ui = u.borrow_mut();
            if ui.gfx.is_none() {
                ui.gfx = make_gfx().ok();
            }
            let Some(rt) = ui.gfx.as_ref().map(|g| g.rt.clone()) else { return };
            let _ = rt.BindDC(mem, &rc);
            rt.SetDpi(dpi, dpi);
            rt.BeginDraw();
            let _ = draw(&mut ui, rc.right as f32 * 96.0 / dpi, rc.bottom as f32 * 96.0 / dpi, maximized);
            let _ = rt.EndDraw(None, None);
        });
        let _ = BufferedPaintSetAlpha(pb, None, 255);
        let _ = EndBufferedPaint(pb, true);
    }
    let _ = EndPaint(hwnd, &ps);
}

unsafe fn place_edit(hwnd: HWND) {
    let mut rc = RECT::default();
    let _ = GetClientRect(hwnd, &mut rc);
    let s = eff_dpi(hwnd) / 96.0;
    let (cw, ch) = (rc.right as f32 / s, rc.bottom as f32 / s);
    let (right, term) = UI.with(|u| {
        let u = u.borrow();
        (match u.pane { Some(_) => pane_w(cw), None if u.panel => RIGHT, None => 0.0 }, u.pane == Some(Pane::Terminal))
    });
    let files = UI.with(|u| u.borrow().pane == Some(Pane::Files));
    let pe = HWND(PEDIT.load(Relaxed) as *mut c_void);
    if files {
        let x = cw - right;
        let _ = SetWindowPos(pe, None, ((x + 42.0) * s) as i32, ((TOP + 61.0) * s) as i32, ((right - 70.0) * s) as i32, (18.0 * s) as i32, SWP_NOZORDER | SWP_SHOWWINDOW);
    } else {
        let _ = ShowWindow(pe, SW_HIDE);
    }
    let t = HWND(TEDIT.load(Relaxed) as *mut c_void);
    if term {
        let x = cw - right;
        let _ = SetWindowPos(t, None, ((x + 36.0) * s) as i32, ((ch - 8.0 - 30.0) * s) as i32, ((right - 56.0) * s) as i32, (18.0 * s) as i32, SWP_NOZORDER | SWP_SHOWWINDOW);
    } else {
        let _ = ShowWindow(t, SW_HIDE);
    }
    let width = COL.min(cw - right - side() - 49.0);
    let x0 = col_x(side() + 1.0, cw, cw - right, width);
    let e = HWND(EDIT.load(Relaxed) as *mut c_void);
    let top = ch - BOTTOM + 12.0;
    // a page (Scheduled, Plugins) has no message box, as in the app
    let shown = if PAGE.load(Relaxed) != 0 { SWP_HIDEWINDOW } else { SWP_SHOWWINDOW };
    let _ = SetWindowPos(e, None, ((x0 + 26.0) * s) as i32, (top * s) as i32, ((width - 59.0) * s) as i32, ((COMPOSER_H - 22.0) * s) as i32, SWP_NOZORDER | shown);
}

static EDIT_PROC: AtomicIsize = AtomicIsize::new(0);
/// The Files pane's filter box (a child edit, id 7).
static PEDIT: AtomicIsize = AtomicIsize::new(0);

/// Files pane filter: entries under `dir` whose name holds `q` (case-insensitive), as relative paths,
/// folders first; skips build and package folders; at most 400.
pub fn filter_files(dir: &std::path::Path, q: &str) -> Vec<(String, bool)> {
    let q = q.to_lowercase();
    let mut out = Vec::new();
    let mut stack = vec![(dir.to_path_buf(), String::new(), 0)];
    while let Some((d, rel, depth)) = stack.pop() {
        for e in std::fs::read_dir(&d).into_iter().flatten().flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            let is_dir = e.file_type().is_ok_and(|t| t.is_dir());
            let r = if rel.is_empty() { name.clone() } else { format!("{rel}\\{name}") };
            if name.to_lowercase().contains(&q) {
                out.push((r.clone(), is_dir));
            }
            if is_dir && depth < 6 && !matches!(name.as_str(), "target" | "node_modules" | ".git" | "dist" | "build") {
                stack.push((e.path(), r, depth + 1));
            }
        }
        if out.len() >= 400 {
            break;
        }
    }
    out.truncate(400);
    out.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.to_lowercase().cmp(&b.0.to_lowercase())));
    out
}

/// The commands the slash menu offers: Claude Code's own, then the user's skills and commands.
/// How long ago, as the app's sidebar writes it: "now", "5m", "3h", "2d", "4w".
pub fn time_ago(now: u64, then: u64) -> String {
    let d = now.saturating_sub(then);
    match d {
        0..=59 => "now".into(),
        60..=3599 => format!("{}m", d / 60),
        3600..=86_399 => format!("{}h", d / 3600),
        86_400..=604_799 => format!("{}d", d / 86_400),
        _ => format!("{}w", d / 604_800),
    }
}

/// What a built-in slash command does, for the menu's right column.
pub fn slash_help(name: &str) -> &'static str {
    match name {
        "compact" => "Summarise the conversation to free up context",
        "clear" => "Start a new conversation",
        "context" => "Show what fills the context window",
        "cost" => "Show this session's usage",
        "init" => "Write a CLAUDE.md for this project",
        "review" => "Review a pull request",
        "security-review" => "Look for security problems in the changes",
        "memory" => "Edit Claude's memory files",
        "model" => "Choose the model",
        _ => "",
    }
}

pub fn slash_commands(skills: &[String], commands: &[String]) -> Vec<String> {
    let mut v: Vec<String> = ["compact", "clear", "context", "cost", "init", "review", "security-review", "memory", "model"].iter().map(|s| s.to_string()).collect();
    for n in skills.iter().chain(commands) {
        if !v.contains(n) {
            v.push(n.clone());
        }
    }
    v
}

/// Names in ~/.claude/skills (folders) and ~/.claude/commands (*.md files).
fn user_commands() -> (Vec<String>, Vec<String>) {
    let home = std::path::PathBuf::from(std::env::var("USERPROFILE").unwrap_or_default()).join(".claude");
    let project = std::path::PathBuf::from(settings().folder).join(".claude");
    let names = |dir: &str, md: bool| -> Vec<String> {
        let mut v: Vec<String> = [home.join(dir), project.join(dir)].iter().flat_map(|d| std::fs::read_dir(d).into_iter().flatten().flatten())
            .filter_map(|e| {
                let p = e.path();
                if md { if p.extension()? == "md" { Some(p.file_stem()?.to_string_lossy().to_string()) } else { None } } else { p.is_dir().then(|| e.file_name().to_string_lossy().to_string()) }
            })
            .collect();
        v.sort();
        v.dedup();
        v
    };
    (names("skills", false), names("commands", true))
}

/// Typing '/' into an empty box opens the command list, like the app; the pick goes into the box.
unsafe fn slash_menu(edit: HWND) -> bool {
    let (skills, cmds) = user_commands();
    let list = slash_commands(&skills, &cmds);
    let items: Vec<crate::menu::Item> = list.iter().enumerate().map(|(k, n)| {
        let help = slash_help(n);
        crate::menu::Item::new(k as u32 + 1, 0, &if help.is_empty() { format!("/{n}") } else { format!("/{n}\t{help}") })
    }).collect();
    let mut r = RECT::default();
    let _ = GetWindowRect(edit, &mut r);
    let parent = GetParent(edit).unwrap_or(edit);
    let cmd = crate::menu::pick_up(parent, items, r.left, r.top - 8).unwrap_or(0);
    let text = if cmd > 0 { format!("/{} ", list[cmd as usize - 1]) } else { "/".to_string() };
    let _ = SetWindowTextW(edit, &windows::core::HSTRING::from(text.as_str()));
    let n = text.encode_utf16().count();
    SendMessageW(edit, EM_SETSEL, Some(WPARAM(n)), Some(LPARAM(n as isize)));
    true
}

unsafe fn picture_only() -> bool {
    use windows::Win32::System::DataExchange::IsClipboardFormatAvailable;
    IsClipboardFormatAvailable(2).is_ok() && IsClipboardFormatAvailable(13).is_err()
}

/// Files and folders under `dir` for the @ menu: two levels deep, build/dependency folders skipped,
/// paths relative with forward slashes, folders first, at most `max`.
pub fn mention_list(dir: &std::path::Path, max: usize) -> Vec<String> {
    let mut v = Vec::new();
    fn rec(d: &std::path::Path, prefix: &str, depth: usize, v: &mut Vec<String>) {
        const SKIP: [&str; 6] = ["target", "node_modules", ".git", "dist", "build", "__pycache__"];
        let mut es: Vec<(String, bool)> = std::fs::read_dir(d).into_iter().flatten().flatten().map(|e| (e.file_name().to_string_lossy().to_string(), e.path().is_dir())).filter(|(n, _)| !SKIP.contains(&n.as_str())).collect();
        es.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.to_lowercase().cmp(&b.0.to_lowercase())));
        for (n, is_dir) in es {
            let rel = format!("{prefix}{n}{}", if is_dir { "/" } else { "" });
            v.push(rel.clone());
            if is_dir && depth > 0 {
                rec(&d.join(&n), &rel, depth - 1, v);
            }
        }
    }
    rec(dir, "", 1, &mut v);
    v.truncate(max);
    v
}

/// Typing '@' at the start or after a space lists the session folder's files; the pick is inserted.
unsafe fn mention_menu(edit: HWND) -> bool {
    let list = mention_list(std::path::Path::new(&settings().folder), 60);
    if list.is_empty() {
        return false;
    }
    let items: Vec<crate::menu::Item> = list.iter().enumerate().map(|(k, n)| crate::menu::Item::new(k as u32 + 1, if n.ends_with('/') { 0xE8B7 } else { 0xE8A5 }, n)).collect();
    let mut r = RECT::default();
    let _ = GetWindowRect(edit, &mut r);
    let cmd = crate::menu::pick_up(GetParent(edit).unwrap_or(edit), items, r.left, r.top - 8).unwrap_or(0);
    let ins = if cmd > 0 {
        let p = &list[cmd as usize - 1];
        if p.contains(' ') { format!("@\"{p}\" ") } else { format!("@{p} ") }
    } else {
        "@".to_string()
    };
    SendMessageW(edit, EM_REPLACESEL, Some(WPARAM(1)), Some(LPARAM(windows::core::HSTRING::from(ins.as_str()).as_ptr() as isize)));
    true
}

/// Ctrl+V with a picture on the clipboard: save it as a PNG and mention it, so it is sent as an image.
unsafe fn paste_picture(edit: HWND) -> bool {
    use windows::Win32::System::DataExchange::*;
    if IsClipboardFormatAvailable(2).is_err() || IsClipboardFormatAvailable(13).is_ok() {
        return false; // no picture, or text is there too: normal paste
    }
    if OpenClipboard(Some(edit)).is_err() {
        return false;
    }
    let bmp = GetClipboardData(2).map(|h| HBITMAP(h.0));
    let t = windows::Win32::System::SystemInformation::GetLocalTime();
    let path = std::env::temp_dir().join(format!("claude-paste-{:02}{:02}{:02}{:03}.png", t.wHour, t.wMinute, t.wSecond, t.wMilliseconds));
    let ok = bmp.is_ok_and(|b| crate::snip::save_png_at(b, &path).is_ok());
    let _ = CloseClipboard();
    if ok {
        let mention = format!("@\"{}\" ", path.display());
        SendMessageW(edit, EM_REPLACESEL, Some(WPARAM(1)), Some(LPARAM(windows::core::HSTRING::from(mention.as_str()).as_ptr() as isize)));
    }
    ok
}

unsafe extern "system" fn edit_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if msg == WM_CHAR && wp.0 == '/' as usize && GetWindowTextLengthW(hwnd) == 0 && slash_menu(hwnd) {
        return LRESULT(0);
    }
    if msg == WM_CHAR && wp.0 == '@' as usize {
        // only at a word start: not inside an e-mail address
        let t = edit_text(hwnd);
        let mut caret = 0u32;
        SendMessageW(hwnd, EM_GETSEL, Some(WPARAM(&mut caret as *mut _ as usize)), None);
        let before: Vec<u16> = t.encode_utf16().take(caret as usize).collect();
        if before.last().is_none_or(|c| *c == b' ' as u16 || *c == b'\n' as u16) && mention_menu(hwnd) {
            return LRESULT(0);
        }
    }
    let ctrl_only = GetKeyState(VK_CONTROL.0 as i32) < 0 && GetKeyState(VK_SHIFT.0 as i32) >= 0 && GetKeyState(VK_MENU.0 as i32) >= 0;
    if msg == WM_KEYDOWN && ctrl_only && (wp.0 == VK_UP.0 as usize || wp.0 == VK_DOWN.0 as usize) {
        // Ctrl+Up / Ctrl+Down: the session above / below in the list
        let main = GetParent(hwnd).unwrap_or_default();
        let n = SESSIONS.lock().unwrap().len();
        let cur = UI.with(|u| u.borrow().selected);
        let next = match (cur, wp.0 == VK_DOWN.0 as usize) { (None, _) => 0, (Some(c), true) => (c + 1).min(n.saturating_sub(1)), (Some(c), false) => c.saturating_sub(1) };
        if n > 0 && Some(next) != cur {
            click(main, Act::Session(next));
            let _ = InvalidateRect(Some(main), None, false);
        }
        return LRESULT(0);
    }
    if msg == WM_KEYDOWN && ctrl_only && matches!(wp.0, 0xBB | 0xBD | 0x6B | 0x6D | 0x30 | 0x60) {
        // Ctrl+= / Ctrl+- / Ctrl+0: zoom the whole window
        let main = GetParent(hwnd).unwrap_or_default();
        ZOOM.store(zoom_step(ZOOM.load(Relaxed), wp.0), Relaxed);
        UI.with(|u| u.borrow_mut().items_key = None);
        refont(main);
        place_edit(main);
        let _ = InvalidateRect(Some(main), None, false);
        return LRESULT(0);
    }
    if msg == WM_KEYDOWN && ctrl_only && wp.0 == 0x46 {
        // Ctrl+F: Find in page
        open_find(GetParent(hwnd).unwrap_or_default());
        return LRESULT(0);
    }
    if msg == WM_KEYDOWN && ctrl_only && matches!(wp.0, 0x4B | 0x4E | 0xBC) {
        // Ctrl+K: search sessions for what is typed; Ctrl+N: new session; Ctrl+,: the Settings pane
        let main = GetParent(hwnd).unwrap_or_default();
        match wp.0 {
            0x4B => click(main, Act::Search),
            0x4E => click(main, Act::New),
            _ => UI.with(|u| u.borrow_mut().pane = Some(Pane::Settings)),
        }
        let _ = InvalidateRect(Some(main), None, false);
        return LRESULT(0);
    }
    if msg == WM_KEYDOWN && wp.0 == 'N' as usize && GetKeyState(VK_CONTROL.0 as i32) < 0 && GetKeyState(VK_SHIFT.0 as i32) < 0 {
        new_window();
        return LRESULT(0);
    }
    if (msg == WM_PASTE || (msg == WM_KEYDOWN && wp.0 == 'V' as usize && GetKeyState(VK_CONTROL.0 as i32) < 0)) && paste_picture(hwnd) {
        return LRESULT(0);
    }
    if msg == WM_CHAR && wp.0 == 0x16 && picture_only() {
        return LRESULT(0); // the Ctrl+V character after a picture paste
    }
    if msg == WM_KEYDOWN && wp.0 == VK_RETURN.0 as usize && GetKeyState(VK_SHIFT.0 as i32) >= 0 {
        submit(hwnd);
        return LRESULT(0);
    }
    // Shift+Tab cycles the permission mode: ask, accept edits, plan (takes effect on the next message)
    if msg == WM_KEYDOWN && wp.0 == VK_TAB.0 as usize && GetKeyState(VK_SHIFT.0 as i32) < 0 {
        set_settings(|s| s.mode = next_mode(&s.mode).to_string());
        if !BUSY.load(Relaxed) {
            stop_proc(); // the helper is restarted with the new mode, resuming the same session
        }
        if let Ok(p) = GetParent(hwnd) { let _ = InvalidateRect(Some(p), None, false); }
        return LRESULT(0);
    }
    if msg == WM_CHAR && wp.0 == 9 && GetKeyState(VK_SHIFT.0 as i32) < 0 {
        return LRESULT(0);
    }
    // Esc while a reply is being written stops it, like the app
    if msg == WM_KEYDOWN && wp.0 == VK_ESCAPE.0 as usize && BUSY.load(Relaxed) {
        interrupt();
        return LRESULT(0);
    }
    if msg == WM_CHAR && wp.0 == 27 {
        return LRESULT(0); // no beep
    }
    // Up in an empty box brings back your last message to edit
    if msg == WM_KEYDOWN && wp.0 == VK_UP.0 as usize && GetWindowTextLengthW(hwnd) == 0 {
        if let Some(last) = LOG.lock().unwrap().iter().rev().find(|e| e.kind == Kind::User && !e.text.is_empty()).map(|e| e.text.clone()) {
            let _ = SetWindowTextW(hwnd, &windows::core::HSTRING::from(last.replace('\n', "\r\n")));
            SendMessageW(hwnd, EM_SETSEL, Some(WPARAM(usize::MAX)), Some(LPARAM(-1)));
            return LRESULT(0);
        }
    }
    if msg == WM_CHAR && wp.0 == 13 && GetKeyState(VK_SHIFT.0 as i32) >= 0 {
        return LRESULT(0);
    }
    let prev: WNDPROC = std::mem::transmute(EDIT_PROC.load(Relaxed));
    let r = CallWindowProcW(prev, hwnd, msg, wp, lp);
    if msg == WM_PAINT && GetWindowTextLengthW(hwnd) == 0 {
        // the app's placeholder text
        let dc = GetDC(Some(hwnd));
        let font = HFONT(SendMessageW(hwnd, WM_GETFONT, None, None).0 as *mut c_void);
        let old = SelectObject(dc, font.into());
        SetTextColor(dc, COLORREF(0x8C8C8C));
        SetBkMode(dc, TRANSPARENT);
        let mut t: Vec<u16> = "Enter to send, Ctrl+Enter to queue for later".encode_utf16().collect();
        let mut rc = RECT::default();
        let _ = GetClientRect(hwnd, &mut rc);
        DrawTextW(dc, &mut t, &mut rc, DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX);
        SelectObject(dc, old);
        ReleaseDC(Some(hwnd), dc);
    }
    if msg == WM_SETFOCUS || msg == WM_KILLFOCUS || msg == WM_CHAR {
        let _ = InvalidateRect(Some(hwnd), None, true);
    }
    r
}

unsafe fn edit_text(e: HWND) -> String {
    let n = GetWindowTextLengthW(e);
    let mut buf = vec![0u16; n as usize + 1];
    GetWindowTextW(e, &mut buf);
    String::from_utf16_lossy(&buf[..n as usize])
}

/// The permission mode after `mode` in Shift+Tab's cycle.
pub fn next_mode(mode: &str) -> &'static str {
    match mode { "default" => "acceptEdits", "acceptEdits" => "plan", _ => "default" }
}

unsafe fn submit(edit: HWND) {
    let text = edit_text(edit);
    // /clear starts a fresh conversation in the same folder, as the app does
    if text.trim() == "/clear" {
        let _ = SetWindowTextW(edit, w!(""));
        let folder = settings().folder;
        new_session(Some(folder));
        UI.with(|u| u.borrow_mut().selected = None);
        notify();
        return;
    }
    // Ctrl+Enter while a reply is being written: queue it for later, like the app
    if BUSY.load(Relaxed) && GetKeyState(VK_CONTROL.0 as i32) < 0 {
        if !text.trim().is_empty() {
            QUEUE.lock().unwrap().push(text);
            let _ = SetWindowTextW(edit, w!(""));
            notify();
        }
        return;
    }
    let _ = SetWindowTextW(edit, w!(""));
    UI.with(|u| u.borrow_mut().stick = true);
    send(text);
}

/// The account row's settings menu: what the real app offers there that this window can do.
/// Another Claude window: its own process (own session, own helper), like the app's File > New window.
pub fn new_window() {
    if let Ok(exe) = std::env::current_exe() {
        if let Ok(c) = std::process::Command::new(exe).args(["--apps", "97", "--new"]).spawn() {
            unsafe { let _ = windows::Win32::UI::WindowsAndMessaging::AllowSetForegroundWindow(c.id()); }
        }
    }
}

/// The open conversation as Markdown: your messages, Claude's replies, and the steps as quotes.
pub fn conversation_markdown(log: &[Entry]) -> String {
    let mut out = String::new();
    for e in log {
        match e.kind {
            Kind::User if !e.text.is_empty() => out.push_str(&format!("## You\n\n{}\n\n", e.text.trim())),
            Kind::Assistant if !e.text.is_empty() => out.push_str(&format!("## Claude\n\n{}\n\n", e.text.trim())),
            Kind::Tool => out.push_str(&format!("> {}\n\n", e.text.lines().next().unwrap_or(""))),
            Kind::Info => out.push_str(&format!("*{}*\n\n", e.text.trim())),
            _ => {}
        }
    }
    out
}

unsafe fn export_markdown(hwnd: HWND) {
    use windows::Win32::System::Com::*;
    use windows::Win32::UI::Shell::*;
    let Ok(d) = CoCreateInstance::<_, IFileSaveDialog>(&FileSaveDialog, None, CLSCTX_ALL) else { return };
    let title = UI.with(|u| u.borrow().selected).and_then(|i| SESSIONS.lock().unwrap().get(i).map(|s| s.title.clone())).unwrap_or_else(|| "Conversation".into());
    let safe: String = title.chars().map(|c| if r#"\/:*?"<>|"#.contains(c) { '_' } else { c }).collect();
    let _ = d.SetFileName(&windows::core::HSTRING::from(format!("{safe}.md")));
    let spec = [windows::Win32::UI::Shell::Common::COMDLG_FILTERSPEC { pszName: w!("Markdown"), pszSpec: w!("*.md") }];
    let _ = d.SetFileTypes(&spec);
    let _ = d.SetDefaultExtension(w!("md"));
    if d.Show(Some(hwnd)).is_err() { return; }
    let Ok(p) = d.GetResult().and_then(|i| i.GetDisplayName(SIGDN_FILESYSPATH)) else { return };
    let path = p.to_string().unwrap_or_default();
    CoTaskMemFree(Some(p.0 as *const c_void));
    let text = conversation_markdown(&LOG.lock().unwrap());
    let _ = std::fs::write(path, text);
}

/// The page shown over the conversation (0 none, 1 Scheduled tasks, 2 Plugins) and the files its rows open.
static PAGE: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);
static PAGE_FILES: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// Scheduled tasks Claude Code keeps on this PC: (name, what it does, its instructions file), from
/// ~/.claude/scheduled-tasks/<name>/SKILL.md (name: / description: lines).
pub fn scheduled_tasks() -> Vec<(String, String, String)> {
    let dir = std::path::PathBuf::from(std::env::var("USERPROFILE").unwrap_or_default()).join(".claude").join("scheduled-tasks");
    let mut v: Vec<(String, String, String)> = std::fs::read_dir(dir).into_iter().flatten().flatten().filter_map(|e| {
        let f = e.path().join("SKILL.md");
        let text = std::fs::read_to_string(&f).ok()?;
        let field = |k: &str| text.lines().find_map(|l| l.strip_prefix(k)).map(|s| s.trim().to_string());
        Some((field("name:").unwrap_or_else(|| e.file_name().to_string_lossy().into_owned()), field("description:").unwrap_or_default(), f.display().to_string()))
    }).collect();
    v.sort_by(|a, b| a.0.cmp(&b.0));
    v
}

/// What the Plugins page lists: (name, line under it). Plugins installed for Claude Code, the app's
/// desktop extensions, and the MCP servers set up (connectors).
fn plugin_list() -> Vec<(String, String)> {
    let home = std::path::PathBuf::from(std::env::var("USERPROFILE").unwrap_or_default());
    let mut v = Vec::new();
    let ext = std::path::PathBuf::from(std::env::var("APPDATA").unwrap_or_default()).join("Claude").join("Claude Extensions");
    for e in std::fs::read_dir(ext).into_iter().flatten().flatten() {
        let m: serde_json::Value = std::fs::read_to_string(e.path().join("manifest.json")).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default();
        let name = m["display_name"].as_str().or(m["name"].as_str()).map(str::to_string).unwrap_or_else(|| e.file_name().to_string_lossy().into_owned());
        v.push((name, "Desktop extension".to_string()));
    }
    let ip: serde_json::Value = std::fs::read_to_string(home.join(".claude").join("plugins").join("installed_plugins.json")).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default();
    for k in ip["plugins"].as_object().map(|o| o.keys().cloned().collect::<Vec<_>>()).unwrap_or_default() {
        let (name, market) = k.split_once('@').unwrap_or((&k, ""));
        v.push((name.to_string(), format!("Plugin \u{00B7} {market}")));
    }
    for (name, _) in folder_connectors(&settings().folder) {
        v.push((name, "Connector".to_string()));
    }
    v
}

/// Draw the Scheduled tasks or Plugins page over `area`, as the app lays them out (captured 2026-11-18):
/// a serif title, the page's controls on one row, then cards / rows.
unsafe fn draw_page(rt: &ID2D1DCRenderTarget, g: &Gfx, page: u8, area: D2D_RECT_F, cw: f32, hits: &mut Vec<(D2D_RECT_F, Act)>, hover: Option<Act>) -> windows::core::Result<()> {
    let b = |c: u32| rt.CreateSolidColorBrush(&rgb(c), None);
    let (white, soft, dim) = (b(0xF0F0F0)?, b(0xC8C8C8)?, b(C_DIM)?);
    let txt = |s: &str, f: &IDWriteTextFormat, r: D2D_RECT_F, br: &ID2D1SolidColorBrush| rt.DrawText(&utf16(s), f, &r, br, D2D1_DRAW_TEXT_OPTIONS_CLIP, DWRITE_MEASURING_MODE_NATURAL);
    rt.FillRectangle(&area, &b(C_MAIN)?);
    hits.push((area, Act::PageBg));
    let w = (area.right - area.left - 64.0).min(961.0);
    // measured: the column is centred between the sidebar and the window's right edge, its title 54 px down
    let x0 = ((area.left + cw) / 2.0 - w / 2.0).min(area.right - w - 16.0);
    let mut y = area.top + 54.0;
    let title = g.dw.CreateTextFormat(w!("Georgia"), None, DWRITE_FONT_WEIGHT_NORMAL, DWRITE_FONT_STYLE_NORMAL, DWRITE_FONT_STRETCH_NORMAL, 25.0, w!("en-us"))?;
    txt(if page == 1 { "Scheduled tasks" } else { "Plugins" }, &title, rect(x0, y, x0 + w, y + 36.0), &white);
    y += 56.0;
    let mut files = Vec::new();
    if page == 1 {
        // Yours / Templates, then the search, filter, sort icons and "New task"
        rt.FillRoundedRectangle(&rrect(rect(x0, y, x0 + 56.0, y + 28.0), 6.0), &b(0x2E2E2E)?);
        txt("Yours", &g.small, rect(x0 + 11.0, y, x0 + 56.0, y + 28.0), &white);
        txt("Templates", &g.small, rect(x0 + 69.0, y, x0 + 160.0, y + 28.0), &soft);
        let nb = rect(x0 + w - 92.0, y, x0 + w, y + 28.0);
        rt.FillRoundedRectangle(&rrect(nb, 6.0), &b(0xF0F0F0)?);
        txt("New task", &g.small, rect(nb.left + 9.0, nb.top, nb.right, nb.bottom), &b(0x1A1A1A)?);
        lucide(rt, "chevron-down", rect(nb.right - 22.0, nb.top, nb.right - 6.0, nb.bottom), 12.0, &b(0x1A1A1A)?);
        for (k, ic) in ["search", "filter", "arrow-up-down"].iter().enumerate() {
            let cx = nb.left - 108.0 + k as f32 * 32.0;
            lucide(rt, ic, rect(cx, y + 2.0, cx + 24.0, y + 26.0), 16.0, &white);
        }
        y += 56.0;
        let tasks = scheduled_tasks();
        if tasks.is_empty() {
            txt("No scheduled tasks on this PC yet.", &g.side, rect(x0, y, x0 + w, y + 30.0), &dim);
        }
        for (k, (name, desc, file)) in tasks.iter().enumerate() {
            let r = rect(x0, y, x0 + 468.0, y + 96.0);
            rt.FillRoundedRectangle(&rrect(r, 10.0), &b(if hover == Some(Act::PageItem(k)) { 0x2A2A2A } else { 0x222222 })?);
            txt(name, &g.side, rect(r.left + 16.0, r.top + 14.0, r.right - 30.0, r.top + 38.0), &white);
            let first = desc.split(':').next().unwrap_or(desc);
            txt(desc, &g.small, rect(r.left + 16.0, r.top + 38.0, r.right - 16.0, r.top + 60.0), &soft);
            txt(&format!("Active \u{00B7} {first}"), &g.small, rect(r.left + 16.0, r.top + 62.0, r.right - 16.0, r.top + 84.0), &soft);
            rt.FillEllipse(&D2D1_ELLIPSE { point: windows_numerics::Vector2 { X: r.right - 26.0, Y: r.top + 25.0 }, radiusX: 3.5, radiusY: 3.5 }, &b(0x4A9CF0)?);
            hits.push((r, Act::PageItem(k)));
            files.push(file.clone());
            y += 108.0;
            if y > area.bottom - 100.0 {
                break;
            }
        }
    } else {
        // search box, All / Connectors / Skills, filter, Add
        let add = rect(x0 + w - 60.0, y, x0 + w, y + 28.0);
        rt.FillRoundedRectangle(&rrect(add, 6.0), &b(0xF0F0F0)?);
        txt("Add", &g.small, rect(add.left + 9.0, add.top, add.right, add.bottom), &b(0x1A1A1A)?);
        lucide(rt, "chevron-down", rect(add.right - 22.0, add.top, add.right - 6.0, add.bottom), 12.0, &b(0x1A1A1A)?);
        lucide(rt, "filter", rect(add.left - 36.0, y + 2.0, add.left - 12.0, y + 26.0), 16.0, &white);
        let seg = rect(add.left - 236.0, y, add.left - 44.0, y + 28.0);
        rt.FillRoundedRectangle(&rrect(seg, 7.0), &b(0x2A2A2A)?);
        rt.FillRoundedRectangle(&rrect(rect(seg.left + 2.0, seg.top + 2.0, seg.left + 40.0, seg.bottom - 2.0), 5.0), &b(0x3E3E3E)?);
        txt("All", &g.small, rect(seg.left + 13.0, seg.top, seg.left + 40.0, seg.bottom), &white);
        txt("Connectors", &g.small, rect(seg.left + 52.0, seg.top, seg.right, seg.bottom), &white);
        txt("Skills", &g.small, rect(seg.left + 146.0, seg.top, seg.right, seg.bottom), &white);
        let sr = rect(x0, y, seg.left - 10.0, y + 28.0);
        rt.FillRoundedRectangle(&rrect(sr, 7.0), &b(0x2A2A2A)?);
        lucide(rt, "search", rect(sr.left + 8.0, sr.top, sr.left + 26.0, sr.bottom), 14.0, &dim);
        txt("Search", &g.small, rect(sr.left + 35.0, sr.top, sr.right, sr.bottom), &dim);
        y += 62.0;
        txt("Your plugins", &g.side, rect(x0, y, x0 + w, y + 24.0), &white);
        y += 30.0;
        for (name, sub) in plugin_list().iter() {
            rt.FillRoundedRectangle(&rrect(rect(x0, y + 10.0, x0 + 28.0, y + 38.0), 6.0), &b(0x2E2E2E)?);
            txt(name, &g.side, rect(x0 + 44.0, y + 4.0, x0 + w - 60.0, y + 26.0), &white);
            txt(sub, &g.small, rect(x0 + 44.0, y + 26.0, x0 + w - 60.0, y + 46.0), &soft);
            lucide(rt, "ellipsis", rect(x0 + w - 24.0, y + 12.0, x0 + w, y + 36.0), 15.0, &soft);
            y += 61.0;
            rt.FillRectangle(&rect(x0 + 44.0, y - 1.0, x0 + w, y), &b(C_LINE)?);
            if y > area.bottom - 60.0 {
                break;
            }
        }
        let skills = std::fs::read_dir(std::path::PathBuf::from(std::env::var("USERPROFILE").unwrap_or_default()).join(".claude").join("skills")).map_or(0, |d| d.count());
        txt(&format!("{skills} skills in ~/.claude/skills"), &g.small, rect(x0 + 44.0, y + 12.0, x0 + w, y + 34.0), &dim);
    }
    *PAGE_FILES.lock().unwrap() = files;
    Ok(())
}

/// Keep computer awake (the "..." menu), for as long as this window runs.
static AWAKE: AtomicBool = AtomicBool::new(false);
static UNREAD: Mutex<Option<Vec<String>>> = Mutex::new(None);

fn unread_file() -> std::path::PathBuf {
    std::path::PathBuf::from(std::env::var("LOCALAPPDATA").unwrap_or_default()).join("shellbits").join("claude-unread.txt")
}
/// Sessions marked unread from the session menu (this window's own list): a blue dot until opened.
fn unread() -> Vec<String> {
    UNREAD.lock().unwrap().get_or_insert_with(|| std::fs::read_to_string(unread_file()).unwrap_or_default().lines().map(|l| l.trim().to_string()).filter(|l| !l.is_empty()).collect()).clone()
}
fn set_unread(id: &str, on: bool) {
    let mut v = unread();
    let had = v.iter().any(|x| x == id);
    if had == on {
        return;
    }
    if on { v.push(id.to_string()) } else { v.retain(|x| x != id) }
    let _ = std::fs::write(unread_file(), v.join("\n"));
    *UNREAD.lock().unwrap() = Some(v);
}

/// When each session was last opened in this window (unix seconds), kept in claude-seen.txt.
static SEEN: Mutex<Option<std::collections::HashMap<String, u64>>> = Mutex::new(None);
fn seen_file() -> std::path::PathBuf {
    unread_file().with_file_name("claude-seen.txt")
}
fn seen_map() -> std::collections::HashMap<String, u64> {
    SEEN.lock().unwrap().get_or_insert_with(|| parse_seen(&std::fs::read_to_string(seen_file()).unwrap_or_default())).clone()
}
/// "id time" lines -> map.
pub fn parse_seen(text: &str) -> std::collections::HashMap<String, u64> {
    text.lines().filter_map(|l| { let (a, b) = l.split_once(' ')?; Some((a.to_string(), b.trim().parse().ok()?)) }).collect()
}
fn seen_at(id: &str) -> Option<u64> {
    seen_map().get(id).copied()
}
fn mark_seen(id: &str) {
    let mut m = seen_map();
    m.insert(id.to_string(), std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs()));
    let _ = std::fs::write(seen_file(), m.iter().map(|(k, v)| format!("{k} {v}")).collect::<Vec<_>>().join("\n"));
    *SEEN.lock().unwrap() = Some(m);
}

/// A new random session id, in the CLI's uuid form.
fn new_session_id() -> String {
    let mut b = [0u8; 16];
    let n = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
    let mix = n ^ ((std::process::id() as u128) << 64) ^ (&b as *const _ as u128).rotate_left(17);
    for (k, x) in b.iter_mut().enumerate() {
        *x = (mix.wrapping_mul(0x9E37_79B9_7F4A_7C15_F39C_C060_5CED_C835).rotate_left(k as u32 * 8) >> 120) as u8 ^ (k as u8).wrapping_mul(97);
    }
    b[6] = (b[6] & 0x0F) | 0x40;
    b[8] = (b[8] & 0x3F) | 0x80;
    let h: String = b.iter().map(|x| format!("{x:02x}")).collect();
    format!("{}-{}-{}-{}-{}", &h[0..8], &h[8..12], &h[12..16], &h[16..20], &h[20..32])
}

/// Fork: a copy of the session's history under a new id (every line's sessionId rewritten), beside it.
pub fn fork_text(text: &str, old: &str, new: &str) -> String {
    text.replace(&format!("\"sessionId\":\"{old}\""), &format!("\"sessionId\":\"{new}\""))
}

/// The app's session menu (row "...", right-click, and the title's chevron; captured 2026-11-18):
/// Open in >, Pin / Unpin, Mark as unread, Rename, Fork, Archive, Delete (+ Transcript > export in the title's).
unsafe fn session_menu(hwnd: HWND, i: usize, title: bool, x: i32, y: i32) {
    use crate::menu::Item;
    let Some(s) = SESSIONS.lock().unwrap().get(i).cloned() else { return };
    let pinned = pins().contains(&s.id);
    let is_unread = unread().contains(&s.id);
    let mut items = vec![
        Item { sub: vec![Item::new(11, 0xEC50, "File Explorer"), Item::new(12, 0xE756, "Terminal")], ..Item::new(1, 0, "Open in") },
        Item::sep(),
    ];
    if !title {
        items.push(Item::new(2, 0, if pinned { "Unpin\tP" } else { "Pin\tP" }));
        items.push(Item::new(3, 0, if is_unread { "Mark as read\tU" } else { "Mark as unread\tU" }));
    }
    items.push(Item::new(4, 0, if title { "Rename" } else { "Rename\tR" }));
    items.push(Item::new(5, 0, if title { "Fork" } else { "Fork\tF" }));
    if title {
        items.push(Item::sep());
        items.push(Item { sub: vec![Item::new(13, 0xE792, "Export to Markdown..."), Item::new(14, 0xE8C8, "Copy session ID")], ..Item::new(6, 0, "Transcript") });
    } else {
        items.push(Item::new(14, 0, "Copy session ID"));
    }
    items.push(Item::sep());
    let arch = archived().contains(&s.id);
    items.push(Item::new(7, 0, &format!("{}{}", if arch { "Unarchive" } else { "Archive" }, if title { "" } else { "\tA" })));
    items.push(Item::new(8, 0, if title { "Delete" } else { "Delete\tD" }));
    let Some(id) = crate::menu::pick(hwnd, items, x, y) else { return };
    match id {
        11 => {
            crate::files::request(&s.cwd);
            if let Ok(a) = FindWindowW(w!("shellbits_apps"), None) {
                let _ = PostMessageW(Some(a), WM_HOTKEY, WPARAM(crate::FILES_ID as usize), LPARAM(0));
            }
        }
        12 => {
            windows::Win32::UI::Shell::ShellExecuteW(None, w!("open"), w!("cmd.exe"), PCWSTR::null(), &windows::core::HSTRING::from(s.cwd.as_str()), SW_SHOWNORMAL);
        }
        2 => toggle_pin(&s.id),
        3 => set_unread(&s.id, !is_unread),
        4 => {
            if let Some(name) = crate::dialog::ask_text(Some(hwnd), "Rename session", "", &s.title, "Rename") {
                let name = name.trim().to_string();
                if !name.is_empty() && session_file(&s.id).is_some_and(|p| rename_in(&p, &s.id, &name).is_ok()) {
                    if let Some(x) = SESSIONS.lock().unwrap().get_mut(i) {
                        x.title = name;
                    }
                }
            }
        }
        5 => {
            if let Some(p) = session_file(&s.id) {
                let new = new_session_id();
                if let Ok(text) = std::fs::read_to_string(&p) {
                    let to = p.with_file_name(format!("{new}.jsonl"));
                    if std::fs::write(&to, fork_text(&text, &s.id, &new)).is_ok() {
                        let _ = rename_in(&to, &new, &format!("{} (fork)", s.title));
                        std::thread::spawn(|| { *SESSIONS.lock().unwrap() = scan_sessions(); notify(); });
                    }
                }
            }
        }
        13 => export_markdown(hwnd),
        14 => crate::settings::copy_text(&s.id),
        7 => {
            archive(&s.id);
            UI.with(|u| u.borrow_mut().items_key = None);
        }
        8 => {
            // to the Recycle Bin after asking, so it can be brought back
            if crate::dialog::ask(Some(hwnd), "Delete session?", &format!("\u{201c}{}\u{201d} goes to the Recycle Bin. The Claude app will no longer list it.", s.title), &["Delete", "Cancel"], 1) == Some(0) {
                if let Some(p) = session_file(&s.id) {
                    use windows::Win32::UI::Shell::*;
                    let mut from: Vec<u16> = p.display().to_string().encode_utf16().collect();
                    from.extend([0, 0]);
                    let mut op = SHFILEOPSTRUCTW { hwnd, wFunc: FO_DELETE, pFrom: PCWSTR(from.as_ptr()), fFlags: (FOF_ALLOWUNDO | FOF_NOCONFIRMATION | FOF_SILENT).0 as u16, ..Default::default() };
                    if SHFileOperationW(&mut op) == 0 {
                        std::thread::spawn(|| { *SESSIONS.lock().unwrap() = scan_sessions(); notify(); });
                    }
                }
            }
        }
        _ => {}
    }
    let _ = InvalidateRect(Some(hwnd), None, false);
}

/// The model menu's named models, as the app lists them (label, id passed to --model).
pub fn model_choices() -> [(&'static str, &'static str); 4] {
    [("Opus 5.5", "claude-opus-5-5"), ("Fable 5.2", "claude-fable-5-2"), ("Sonnet 5.5\u{1}Default", "claude-sonnet-5-5"), ("Haiku 5.5", "claude-haiku-5-5")]
}

/// The Mode menu as the app has it (label, its line of help, the CLI's --permission-mode value).
pub fn mode_choices() -> [(&'static str, &'static str, &'static str); 5] {
    [
        ("Auto\u{1}Recommended", "Claude handles permission decisions", "auto"),
        ("Manual", "Always ask before making changes", "default"),
        ("Accept edits", "Automatically accept all file edits", "acceptEdits"),
        ("Plan", "Create a plan before making changes", "plan"),
        ("Bypass permissions\u{1}Default", "Accepts all permissions", "bypassPermissions"),
    ]
}

/// The account name and plan word the app shows in its footer, from ~/.claude.json (read once a minute).
fn account_footer() -> (String, Option<String>) {
    static C: Mutex<Option<(std::time::Instant, (String, Option<String>))>> = Mutex::new(None);
    let mut c = C.lock().unwrap();
    if let Some((at, v)) = c.as_ref().filter(|x| x.0.elapsed().as_secs() < 60) {
        let _ = at;
        return v.clone();
    }
    let f = std::path::PathBuf::from(std::env::var("USERPROFILE").unwrap_or_default()).join(".claude.json");
    let v = std::fs::read_to_string(f).ok().and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok()).map(|v| footer_of(&v["oauthAccount"])).unwrap_or_default();
    *c = Some((std::time::Instant::now(), v.clone()));
    v
}

/// oauthAccount -> (display name, plan word): organizationType claude_max -> "Max", claude_pro -> "Pro".
pub fn footer_of(a: &serde_json::Value) -> (String, Option<String>) {
    let name = a["displayName"].as_str().or(a["fullName"].as_str()).unwrap_or("").to_string();
    let plan = match a["organizationType"].as_str().unwrap_or("") {
        "claude_max" => Some("Max"),
        "claude_pro" => Some("Pro"),
        "claude_team" => Some("Team"),
        "claude_enterprise" => Some("Enterprise"),
        _ => None,
    };
    (name, plan.map(str::to_string))
}

/// The signed-in account's email, as the app shows at the top of its account menu (~/.claude.json).
fn account_email() -> String {
    let f = std::path::PathBuf::from(std::env::var("USERPROFILE").unwrap_or_default()).join(".claude.json");
    std::fs::read_to_string(f).ok().and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok()).and_then(|v| v["oauthAccount"]["emailAddress"].as_str().map(str::to_string)).unwrap_or_default()
}

unsafe fn gear_menu(hwnd: HWND) {
    use crate::menu::Item;
    let creds = std::path::PathBuf::from(std::env::var("USERPROFILE").unwrap_or_default()).join(".claude").join(".credentials.json");
    let signed_in = plan_signed_in(&std::fs::read_to_string(&creds).unwrap_or_default());
    // the app's account menu (captured 2026-11-18): email, Settings, Usage, Language, Get help, Send feedback,
    // Learn more >, plan, View changelog, Get API keys, Log out; this window's own extras sit under Learn more
    let email = account_email();
    let mut items = Vec::new();
    if !email.is_empty() {
        items.push(Item { enabled: false, ..Item::new(99, 0, &email) });
    }
    items.extend([
        Item::new(1, 0xE713, "Settings\tCtrl+,"),
        Item::new(2, 0xE9D2, "Usage"),
        Item::new(3, 0xE774, "Language"),
        Item::new(4, 0xE897, "Get help"),
        Item::new(5, 0xED15, "Send feedback"),
        Item { sub: vec![
            Item::new(20, 0xE736, "Documentation"),
            Item::new(21, 0xE765, "Keyboard shortcuts"),
            Item::new(22, 0xE946, "About this window"),
            Item::sep(),
            Item::new(23, 0xE7C4, if SHOW_ARCHIVED.load(Relaxed) { "Hide archived sessions" } else { "Show archived sessions" }),
            Item::new(24, 0xE78B, "New window\tCtrl+Shift+N"),
            Item::new(25, 0xE756, if crate::term::uses_powershell() { "Terminal pane: use Command Prompt" } else { "Terminal pane: use PowerShell" }),
            Item::new(26, 0xE8A5, "Open Claude Code settings file"),
        ], ..Item::new(6, 0xE946, "Learn more") },
        Item::sep(),
        Item::new(7, 0xE72C, if signed_in { "Manage plan" } else { "Sign in with your Claude plan..." }),
        Item::new(8, 0xE81C, "View changelog"),
        Item::sep(),
        Item::new(9, 0xE8D7, "Get API keys\t\u{2197}"),
        Item::sep(),
        Item::new(10, 0xF3B1, "Log out"),
    ]);
    let mut pt = POINT::default();
    let _ = GetCursorPos(&mut pt);
    let Some(id) = crate::menu::pick_up(hwnd, items, pt.x - 12, pt.y - 10) else { return };
    let pick = match id {
        1 => "settings", 2 => "usage", 3 => "language", 4 => "help", 5 => "feedback", 7 => "login", 8 => "changelog", 9 => "keys_api", 10 => "logout",
        20 => "learn", 21 => "keys", 22 => "about", 23 => "arch", 24 => "new", 25 => "shell", 26 => "file", _ => return,
    };
    let open = |what: &str, args: &str| {
        windows::Win32::UI::Shell::ShellExecuteW(None, w!("open"), &windows::core::HSTRING::from(what), &windows::core::HSTRING::from(args), PCWSTR::null(), SW_SHOWNORMAL);
    };
    let say = |title: &str, text: &str| {
        crate::dialog::ask(Some(hwnd), &title, &text, &["OK"], 0);
    };
    match pick {
        "usage" => open("https://claude.ai/settings/usage", ""),
        "language" => open("ms-settings:regionlanguage", ""),
        "feedback" => open("https://github.com/anthropics/claude-code/issues", ""),
        "changelog" => open("https://github.com/anthropics/claude-code/blob/main/CHANGELOG.md", ""),
        "keys_api" => open("https://console.anthropic.com/settings/keys", ""),
        "login" if signed_in => open("https://claude.ai/settings/billing", ""),
        "logout" => {
            // signing the claude tool out is the user's choice: ask first, then run its own command
            if crate::dialog::ask(Some(hwnd), "Log out?", "This signs the claude tool on this PC out of your Claude account. The Claude app keeps its own sign-in.", &["Log out", "Cancel"], 1) == Some(0) {
                use std::os::windows::process::CommandExt;
                let _ = std::process::Command::new(claude_exe()).args(["auth", "logout"]).creation_flags(0x0800_0000).spawn();
            }
        }
        "new" => new_window(),
        "arch" => {
            SHOW_ARCHIVED.fetch_xor(true, Relaxed);
            UI.with(|u| u.borrow_mut().items_key = None);
            let _ = InvalidateRect(Some(hwnd), None, false);
        }
        "shell" => {
            crate::term::set_powershell(!crate::term::uses_powershell());
            *CONSOLE.lock().unwrap() = None; // the next keystroke in the pane starts the chosen shell
        }
        "settings" => {
            // a docked Settings pane, like the app's settings page
            UI.with(|u| u.borrow_mut().pane = Some(Pane::Settings));
            place_edit(hwnd);
            let _ = InvalidateRect(Some(hwnd), None, false);
        }
        // signing in is the user's own step: it opens a terminal with Claude Code's own sign-in, which asks in the browser
        "login" if !signed_in => open("cmd.exe", &format!("/k \"{}\" auth login", claude_exe())),
        "login" => say("Claude plan", "The claude tool is signed in to a Claude account, so this window uses your plan."),
        "file" => {
            let f = std::path::PathBuf::from(std::env::var("USERPROFILE").unwrap_or_default()).join(".claude").join("settings.json");
            crate::notepad::request(&f.display().to_string());
            if let Ok(fly) = FindWindowW(w!("shellbits_flyout"), None) {
                let _ = PostMessageW(Some(fly), WM_HOTKEY, WPARAM(crate::NOTEPAD_ID as usize), LPARAM(0));
            }
        }
        "keys" => say("Keyboard shortcuts", "Enter  send\nShift+Enter  new line\nCtrl+Enter  queue while Claude is working\nEsc  stop the reply\nUp (empty box)  edit your last message\nShift+Tab  switch permission mode\nCtrl+K  search sessions\nCtrl+N  new session\nCtrl+Shift+N  new window\nCtrl+,  settings\nCtrl+= / Ctrl+- / Ctrl+0  zoom\nCtrl+Alt+C  open this window\nRight-click a session  pin, rename, archive\nRight-click a message  copy"),
        "help" => open("https://support.claude.com", ""),
        "learn" => open("https://docs.claude.com/en/docs/claude-code/overview", ""),
        _ => {
            use std::os::windows::process::CommandExt;
            let v = std::process::Command::new(claude_exe()).arg("--version").creation_flags(0x0800_0000).output().map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string()).unwrap_or_default();
            say("About", &format!("Claude Code window from Rusty Windows {}\nclaude tool: {}\n{}\n\nIt runs the official claude tool; your sessions are shared with the Claude app.", env!("CARGO_PKG_VERSION"), if v.is_empty() { "not found".into() } else { v }, claude_exe()));
        }
    }
}

/// One of the window's menus, in the Windows 11 / app style (crate::menu); a label's text after a tab
/// shows dim at the right. It opens upward from the pointer, like the app's pickers.
unsafe fn menu(hwnd: HWND, items: &[(&str, &str)], current: &str) -> Option<String> {
    let list: Vec<crate::menu::Item> = items.iter().enumerate().map(|(k, (label, value))| {
        if label.is_empty() && value.is_empty() { crate::menu::Item::sep() } else { crate::menu::Item::new(k as u32 + 1, 0, label).checked(*value == current && !current.is_empty()) }
    }).collect();
    let mut pt = POINT::default();
    let _ = GetCursorPos(&mut pt);
    let cmd = crate::menu::pick_up(hwnd, list, pt.x - 12, pt.y - 6)?;
    Some(items[cmd as usize - 1].1.to_string())
}

unsafe fn pick(hwnd: HWND, folder: bool) -> Option<String> {
    use windows::Win32::System::Com::*;
    use windows::Win32::UI::Shell::*;
    let d = CoCreateInstance::<_, IFileOpenDialog>(&FileOpenDialog, None, CLSCTX_ALL).ok()?;
    if folder {
        let _ = d.SetOptions(FOS_PICKFOLDERS | FOS_FORCEFILESYSTEM);
    }
    d.Show(Some(hwnd)).ok()?;
    let p = d.GetResult().and_then(|i| i.GetDisplayName(SIGDN_FILESYSPATH)).ok()?;
    let s = p.to_string().unwrap_or_default();
    CoTaskMemFree(Some(p.0 as *const c_void));
    Some(s)
}

fn new_session(folder: Option<String>) {
    stop_proc();
    *COST.lock().unwrap() = 0.0;
    LOG.lock().unwrap().clear();
    *LIVE.lock().unwrap() = None;
    *CONTEXT.lock().unwrap() = None;
    *WINDOW.lock().unwrap() = None;
    *CONTEXT_TOKENS.lock().unwrap() = None;
    MODEL_SHOWN.lock().unwrap().clear();
    set_settings(|s| {
        s.session = None;
        if let Some(f) = folder {
            s.folder = f;
        }
    });
}

fn folded_file() -> std::path::PathBuf {
    std::path::PathBuf::from(std::env::var("LOCALAPPDATA").unwrap_or_default()).join("shellbits").join("claude-folded.txt")
}
/// The app shows folder groups folded until opened; Pinned starts open. The set holds explicit choices:
/// a name = folded by the user, "+name" = opened by the user.
pub fn is_folded(set: &std::collections::HashSet<String>, name: &str) -> bool {
    if set.contains(name) {
        true
    } else if set.contains(&format!("+{name}")) {
        false
    } else {
        // Pinned and the groups you made start open (the app's manual sections are open unless folded)
        name != "Pinned" && !GROUP_OF.lock().unwrap().as_ref().is_some_and(|m| m.values().any(|g| g.0 == name))
    }
}

fn saved_folded() -> std::collections::HashSet<String> {
    std::fs::read_to_string(folded_file()).unwrap_or_default().lines().filter(|l| !l.is_empty()).map(String::from).collect()
}

unsafe fn click(hwnd: HWND, act: Act) {
    let pane_before = UI.with(|u| u.borrow().pane);
    click_inner(hwnd, act);
    let pane_now = UI.with(|u| u.borrow().pane);
    if pane_now.is_some() && pane_now != pane_before && pane_before.is_none() {
        // the pane widens from the panel's width to its own
        *PANE_T0.lock().unwrap() = Some(std::time::Instant::now());
        SetTimer(Some(hwnd), T_PANE, 15, None);
    }
}

unsafe fn click_inner(hwnd: HWND, act: Act) {
    match act {
        Act::New => {
            PAGE.store(0, Relaxed);
            if let Some(f) = pick(hwnd, true) {
                new_session(Some(f));
                UI.with(|u| u.borrow_mut().selected = None);
            }
        }
        Act::Search => {
            // type in the box, then click Search to filter the sessions (empty box clears it)
            let e = HWND(EDIT.load(Relaxed) as *mut c_void);
            let q = edit_text(e);
            let _ = SetWindowTextW(e, w!(""));
            UI.with(|u| u.borrow_mut().filter = q);
        }
        Act::Session(i) => {
            let Some(info) = SESSIONS.lock().unwrap().get(i).cloned() else { return };
            set_unread(&info.id, false);
            PAGE.store(0, Relaxed);
            mark_seen(&info.id);
            // each session keeps its own unsent text
            let e = HWND(EDIT.load(Relaxed) as *mut c_void);
            if let Some(old) = settings().session {
                DRAFTS.lock().unwrap().insert(old, edit_text(e));
            }
            let draft = DRAFTS.lock().unwrap().remove(&info.id).unwrap_or_default();
            *COST.lock().unwrap() = 0.0;
            let _ = SetWindowTextW(e, &windows::core::HSTRING::from(draft));
            stop_proc();
            *LOG.lock().unwrap() = load_history(&info);
            *LIVE.lock().unwrap() = None;
            // the effort and permission mode the app last used for this session come with it
            let modes = APP_MODES.lock().unwrap().as_ref().and_then(|m| m.get(&info.id).cloned());
            set_settings(|s| {
                s.folder = info.cwd.clone();
                s.session = Some(info.id.clone());
                if let Some((effort, mode)) = &modes {
                    if matches!(effort.as_str(), "low" | "medium" | "high" | "xhigh" | "max") {
                        s.effort = effort.clone();
                    }
                    if matches!(mode.as_str(), "default" | "acceptEdits" | "plan" | "bypassPermissions" | "auto" | "dontAsk") {
                        s.mode = mode.clone();
                    }
                }
            });
            UI.with(|u| {
                let mut u = u.borrow_mut();
                u.selected = Some(i);
                u.stick = true;
                u.expanded.clear();
            });
        }
        Act::Group(start, open) => UI.with(|u| {
            let mut u = u.borrow_mut();
            if open {
                u.expanded.remove(&start);
            } else {
                u.expanded.insert(start);
            }
            u.stick = false;
        }),
        Act::Allow(i) => answer(i, true),
        Act::Pick(i, k) => pick_option(i, k),
        Act::Deny(i) => answer(i, false),
        Act::Send => submit(HWND(EDIT.load(Relaxed) as *mut c_void)),
        Act::Stop => interrupt(),
        Act::Mic => {
            // Windows' own voice typing (Win+H) types into the message box
            let e = HWND(EDIT.load(Relaxed) as *mut c_void);
            let _ = SetFocus(Some(e));
            let k = |vk: VIRTUAL_KEY, up: bool| INPUT { r#type: INPUT_KEYBOARD, Anonymous: INPUT_0 { ki: KEYBDINPUT { wVk: vk, dwFlags: if up { KEYEVENTF_KEYUP } else { KEYBD_EVENT_FLAGS(0) }, ..Default::default() } } };
            SendInput(&[k(VK_LWIN, false), k(VK_H, false), k(VK_H, true), k(VK_LWIN, true)], size_of::<INPUT>() as i32);
        }
        Act::Compact => send("/compact".into()),
        Act::CreatePr => send("Create a pull request for the changes in this session: commit them on a new branch, push it, and open the PR with a clear title and description.".into()),
        Act::Remote => {
            // takes effect on the helper's next start: stop it now when idle (the session resumes by id)
            REMOTE.fetch_xor(true, Relaxed);
            if !BUSY.load(Relaxed) {
                stop_proc();
            }
            let _ = InvalidateRect(Some(hwnd), None, false);
        }
        Act::SettingsAct(k) => {
            let open = |what: &str, args: &str| {
                windows::Win32::UI::Shell::ShellExecuteW(None, w!("open"), &windows::core::HSTRING::from(what), &windows::core::HSTRING::from(args), PCWSTR::null(), SW_SHOWNORMAL);
            };
            match k {
                // signing in is the user's own step, in Claude Code's own sign-in
                0 => open("cmd.exe", &format!("/k \"{}\" auth login", claude_exe())),
                1 => {
                    let f = std::path::PathBuf::from(std::env::var("USERPROFILE").unwrap_or_default()).join(".claude").join("settings.json");
                    crate::notepad::request(&f.display().to_string());
                    if let Ok(fly) = FindWindowW(w!("shellbits_flyout"), None) {
                        let _ = PostMessageW(Some(fly), WM_HOTKEY, WPARAM(crate::NOTEPAD_ID as usize), LPARAM(0));
                    }
                }
                _ => open("https://claude.ai/settings", ""),
            }
        }
        Act::CopyCode(k) => {
            if let Some(t) = UI.with(|u| u.borrow().codes.get(k).cloned()) {
                crate::settings::copy_text(&t);
            }
        }
        Act::ToBottom => UI.with(|u| u.borrow_mut().stick = true),
        Act::CopyMsg(i) => {
            if let Some(t) = UI.with(|u| u.borrow().msgs.get(i).map(|m| m.1.clone())) {
                crate::settings::copy_text(&t);
            }
        }
        Act::Attach => {
            // the app's + menu (captured 2026-11-18): Add files or photos, Add folder, Slash commands, Plugins
            use crate::menu::Item;
            let items = vec![
                Item::new(1, 0xE723, "Add files or photos\tCtrl+U"),
                Item::new(2, 0xE8B7, "Add folder"),
                Item::new(3, 0xE943, "Slash commands"),
                Item::new(4, 0xEA86, "Plugins"),
            ];
            let mut pt = POINT::default();
            let _ = GetCursorPos(&mut pt);
            let e = HWND(EDIT.load(Relaxed) as *mut c_void);
            let insert = |f: &str| {
                // quoted when the path has spaces, so the whole of it is taken as one mention
                let t = utf16(&if f.contains(' ') { format!("@\"{f}\" \0") } else { format!("@{f} \0") });
                SendMessageW(e, EM_REPLACESEL, Some(WPARAM(1)), Some(LPARAM(t.as_ptr() as isize)));
            };
            match crate::menu::pick_up(hwnd, items, pt.x - 12, pt.y - 14) {
                Some(1) => if let Some(f) = pick(hwnd, false) { insert(&f) },
                Some(2) => if let Some(f) = pick(hwnd, true) { insert(&f) },
                Some(3) => {
                    // an empty box starting with "/" opens the command list
                    let _ = SetWindowTextW(e, w!(""));
                    let _ = SetFocus(Some(e));
                    SendMessageW(e, WM_CHAR, Some(WPARAM('/' as usize)), Some(LPARAM(0)));
                }
                Some(4) => {
                    windows::Win32::UI::Shell::ShellExecuteW(None, w!("open"), w!("https://claude.ai/settings"), PCWSTR::null(), PCWSTR::null(), SW_SHOWNORMAL);
                }
                _ => {}
            }
        }
        Act::Model | Act::Effort => {
            // the app's model menu: its models with 1-4, Effort >, More models >
            use crate::menu::Item;
            let set = settings();
            let models = model_choices();
            let mut items: Vec<Item> = models.iter().enumerate().map(|(k, (label, id))| Item::new(k as u32 + 1, 0, &format!("{label}\t{}", k + 1)).checked(set.model == *id)).collect();
            items.push(Item::sep());
            let efforts = [("Low", "low"), ("Medium", "medium"), ("High", "high"), ("Max", "max")];
            let cur_effort = efforts.iter().find(|e| e.1 == set.effort).map_or("Medium", |e| e.0);
            items.push(Item { sub: efforts.iter().enumerate().map(|(k, (l, v))| Item::new(20 + k as u32, 0, l).checked(set.effort == *v)).collect(), ..Item::new(10, 0, &format!("Effort\t{cur_effort}")) });
            let more = [("Default\tYour Claude Code setting", ""), ("Opus (newest)", "opus"), ("Sonnet (newest)", "sonnet"), ("Haiku (newest)", "haiku")];
            items.push(Item { sub: more.iter().enumerate().map(|(k, (l, v))| Item::new(30 + k as u32, 0, l).checked(set.model == *v)).collect(), ..Item::new(11, 0, "More models") });
            let mut pt = POINT::default();
            let _ = GetCursorPos(&mut pt);
            match crate::menu::pick_up(hwnd, items, pt.x - 12, pt.y - 14) {
                Some(k @ 1..=9) => {
                    let id = models[k as usize - 1].1.to_string();
                    set_settings(|s| s.model = id);
                    stop_proc(); // the next message resumes this session with the new model
                }
                Some(k @ 20..=23) => {
                    let v = efforts[k as usize - 20].1.to_string();
                    set_settings(|s| s.effort = v);
                    stop_proc();
                }
                Some(k @ 30..=33) => {
                    let v = more[k as usize - 30].1.to_string();
                    set_settings(|s| s.model = v);
                    stop_proc();
                }
                _ => {}
            }
        }
        Act::Mode => {
            // the app's Mode menu: Auto (recommended), Manual, Accept edits, Plan, Bypass permissions, keys 1-5
            use crate::menu::Item;
            let cur = settings().mode;
            let modes = mode_choices();
            let mut items = vec![Item { enabled: false, ..Item::new(99, 0, "Mode") }];
            items.extend(modes.iter().enumerate().map(|(k, (l, help, v))| Item::new(k as u32 + 1, 0, &format!("{l}\t{help}   {}", k + 1)).checked(cur == *v || (cur.is_empty() && *v == "default"))));
            let mut pt = POINT::default();
            let _ = GetCursorPos(&mut pt);
            if let Some(k) = crate::menu::pick_up(hwnd, items, pt.x - 12, pt.y - 14).filter(|k| (1..=5).contains(k)) {
                let v = modes[k as usize - 1].2.to_string();
                set_settings(|s| s.mode = v);
                stop_proc();
            }
        }
        Act::Folder => {
            if let Some(f) = pick(hwnd, true) {
                new_session(Some(f));
            }
        }
        Act::Panel => {
            UI.with(|u| {
                let mut u = u.borrow_mut();
                u.panel = !u.panel;
            });
            place_edit(hwnd);
        }
        Act::Output(i) => {
            // open the file with whatever Windows opens it with (only a file that still exists)
            if let Some(f) = UI.with(|u| u.borrow().outputs.get(i).cloned()).filter(|f| std::path::Path::new(f).is_file()) {
                windows::Win32::UI::Shell::ShellExecuteW(None, w!("open"), &windows::core::HSTRING::from(f), PCWSTR::null(), PCWSTR::null(), SW_SHOWNORMAL);
            }
        }
        Act::PaneFull => {
            PANE_FULL.fetch_xor(true, Relaxed);
            UI.with(|u| u.borrow_mut().items_key = None);
        }
        Act::PaneClose => {
            PANE_FULL.store(false, Relaxed);
            UI.with(|u| u.borrow_mut().pane = None);
            place_edit(hwnd);
        }
        Act::PaneUp if UI.with(|u| u.borrow().pane == Some(Pane::Preview)) => {
            DETECTED.store(true, Relaxed);
            load_servers();
        }
        Act::PaneUp => UI.with(|u| {
            let u = &mut *u.borrow_mut();
            if let Some(parent) = std::path::Path::new(&u.pane_dir).parent().map(|p| p.to_string_lossy().into_owned()).filter(|p| !p.is_empty()) {
                u.pane_files = list_dir(&parent);
                u.pane_dir = parent;
                u.pane_scroll = 0.0;
            }
        }),
        Act::PaneRow(i) if UI.with(|u| u.borrow().pane == Some(Pane::Preview)) => {
            if let Some((port, _)) = SERVERS.lock().unwrap().get(i).cloned() {
                windows::Win32::UI::Shell::ShellExecuteW(None, w!("open"), &windows::core::HSTRING::from(format!("http://localhost:{port}")), PCWSTR::null(), PCWSTR::null(), SW_SHOWNORMAL);
            }
        }
        Act::PaneRow(i) if UI.with(|u| u.borrow().pane == Some(Pane::Files)) => {
            // a folder opens or closes in place (its entries under it, indented); a file opens with its app
            let file = UI.with(|u| {
                let u = &mut *u.borrow_mut();
                let (rel, is_dir) = u.pane_files.get(i)?.clone();
                let full = std::path::Path::new(&u.pane_dir).join(&rel).to_string_lossy().into_owned();
                if !is_dir {
                    return Some(full);
                }
                u.pane_files = tree_toggle(std::mem::take(&mut u.pane_files), i, list_dir(&full));
                None
            });
            if let Some(f) = file {
                windows::Win32::UI::Shell::ShellExecuteW(None, w!("open"), &windows::core::HSTRING::from(f), PCWSTR::null(), PCWSTR::null(), SW_SHOWNORMAL);
            }
        }
        Act::MemFold => _ = MEM_OPEN.fetch_xor(true, Relaxed),
        Act::CtxPart(_) => {}
        Act::MemFile(k) => {
            if let Some(f) = MEM_LIST.lock().unwrap().get(k).cloned() {
                windows::Win32::UI::Shell::ShellExecuteW(None, w!("open"), &windows::core::HSTRING::from(f), PCWSTR::null(), PCWSTR::null(), SW_SHOWNORMAL);
            }
        }
        Act::ChangesRow => {
            UI.with(|u| u.borrow_mut().pane = Some(Pane::Diff));
            load_diff(settings().folder);
        }
        Act::DiffOpen(k) => {
            let (repo, _) = DIFF_REPO.lock().unwrap().clone();
            if let Some(f) = DIFF_FILES.lock().unwrap().get(k).map(|f| std::path::Path::new(&repo).join(&f.0)).filter(|f| f.is_file()) {
                windows::Win32::UI::Shell::ShellExecuteW(None, w!("open"), &windows::core::HSTRING::from(f.as_os_str()), PCWSTR::null(), PCWSTR::null(), SW_SHOWNORMAL);
            }
        }
        Act::PaneRow(k) => {
            // open the file's diff under its row, or close it again
            let shut = DIFF_OPEN.lock().unwrap().as_ref().is_some_and(|o| o.0 == k);
            if shut {
                *DIFF_OPEN.lock().unwrap() = None;
            } else if let Some((path, _, _, new)) = DIFF_FILES.lock().unwrap().get(k).cloned() {
                use std::os::windows::process::CommandExt;
                let (repo, _) = DIFF_REPO.lock().unwrap().clone();
                let lines: Vec<String> = if new {
                    std::fs::read_to_string(std::path::Path::new(&repo).join(&path)).unwrap_or_default().lines().take(1500).map(|l| format!("+{}", l.replace('\t', "    "))).collect()
                } else {
                    let o = std::process::Command::new("git").arg("-C").arg(&repo).args(["diff", DIFF_BASE.lock().unwrap().as_str(), "--", &path]).creation_flags(0x0800_0000).output();
                    // the hunks only: the file headers repeat what the row says
                    o.map(|o| String::from_utf8_lossy(&o.stdout).lines().skip_while(|l| !l.starts_with("@@")).take(1500).map(|l| l.replace('\t', "    ")).collect()).unwrap_or_default()
                };
                *DIFF_OPEN.lock().unwrap() = Some((k, lines));
            }
        }
        Act::FindPrev | Act::FindNext => {
            if let Some(f) = FIND.lock().unwrap().as_mut() {
                f.1 = if act == Act::FindPrev { f.1.wrapping_sub(1) } else { f.1 + 1 };
                f.2 = true;
            }
        }
        Act::FindClose => close_find(hwnd),
        Act::MoreOutputs => UI.with(|u| {
            let u = &mut *u.borrow_mut();
            u.more_outputs = !u.more_outputs;
        }),
        Act::Fold(i) => UI.with(|u| {
            let u = &mut *u.borrow_mut();
            if let Some(name) = u.group_names.get(i).cloned() {
                if is_folded(&u.folded, &name) {
                    u.folded.remove(&name);
                    u.folded.insert(format!("+{name}"));
                } else {
                    u.folded.remove(&format!("+{name}"));
                    u.folded.insert(name);
                }
                // kept for next time, one group name per line
                let mut names: Vec<&String> = u.folded.iter().collect();
                names.sort();
                let _ = std::fs::write(folded_file(), names.into_iter().cloned().collect::<Vec<_>>().join("\n"));
            }
        }),
        Act::Link(i) => {
            let url = UI.with(|u| u.borrow().links.get(i).cloned()).unwrap_or_default();
            // a web address, or a file of the session (the app opens those too); nothing else
            let target = if safe_link(&url) { Some(url) } else { file_link(&url) };
            if let Some(target) = target {
                windows::Win32::UI::Shell::ShellExecuteW(None, w!("open"), &windows::core::HSTRING::from(target), PCWSTR::null(), PCWSTR::null(), SW_SHOWNORMAL);
            }
        }
        Act::Gear => gear_menu(hwnd),
        Act::TitleMenu => {
            if let Some(i) = UI.with(|u| u.borrow().selected) {
                let s = eff_dpi(hwnd) / 96.0;
                let tw = UI.with(|u| u.borrow().selected).and_then(|i| SESSIONS.lock().unwrap().get(i).map(|s| s.title.clone())).unwrap_or_default();
                let _ = tw;
                let mut pt = POINT { x: 0, y: (TOP * s) as i32 };
                let mut cur = POINT::default();
                let _ = GetCursorPos(&mut cur);
                let _ = ClientToScreen(hwnd, &mut pt);
                session_menu(hwnd, i, true, cur.x - (12.0 * s) as i32, pt.y + 2);
            }
        }
        Act::RowMenu(i) => {
            let mut cur = POINT::default();
            let _ = GetCursorPos(&mut cur);
            session_menu(hwnd, i, false, cur.x - 8, cur.y + 14);
        }
        Act::SideToggle => {
            SIDE_HIDDEN.fetch_xor(true, Relaxed);
            UI.with(|u| u.borrow_mut().items_key = None); // the conversation is laid out for the new width
            let _ = InvalidateRect(Some(hwnd), None, false);
        }
        // Scheduled and Plugins are pages inside the window, as in the app; the others live on claude.ai
        Act::Web(1) => PAGE.store(1, Relaxed),
        Act::Web(2) => PAGE.store(2, Relaxed),
        Act::Web(k) => {
            let url = ["https://claude.ai/artifacts", "https://claude.ai/code/scheduled", "https://claude.ai/settings", "https://claude.ai/projects"][k as usize % 4];
            windows::Win32::UI::Shell::ShellExecuteW(None, w!("open"), &windows::core::HSTRING::from(url), PCWSTR::null(), PCWSTR::null(), SW_SHOWNORMAL);
        }
        Act::PageItem(k) => {
            // a scheduled task opens its instructions in the Rust Notepad
            if let Some(f) = PAGE_FILES.lock().unwrap().get(k).cloned().filter(|f| !f.is_empty()) {
                crate::notepad::request(&f);
                if let Ok(fly) = FindWindowW(w!("shellbits_flyout"), None) {
                    let _ = PostMessageW(Some(fly), WM_HOTKEY, WPARAM(crate::NOTEPAD_ID as usize), LPARAM(0));
                }
            }
        }
        Act::LiveOutput(start) => {
            let f = UI.with(|u| u.try_borrow().ok().and_then(|u| u.items.iter().find_map(|(it, _)| match it { Item::Group { start: s, live, .. } if *s == start => live.clone(), _ => None })));
            if let Some(f) = f {
                crate::notepad::request(&f);
                if let Ok(fly) = FindWindowW(w!("shellbits_flyout"), None) {
                    let _ = PostMessageW(Some(fly), WM_HOTKEY, WPARAM(crate::NOTEPAD_ID as usize), LPARAM(0));
                }
            }
        }
        Act::PageBg => {}
        Act::Tool(k) => {
            let folder = settings().folder;
            let run = |file: &str, args: &str| {
                windows::Win32::UI::Shell::ShellExecuteW(None, w!("open"), &windows::core::HSTRING::from(file), &windows::core::HSTRING::from(args), &windows::core::HSTRING::from(folder.as_str()), SW_SHOWNORMAL);
            };
            match k {
                0 | 2 => {
                    // Terminal / Preview pane, docked on the right (click again to close)
                    let want = if k == 0 { Pane::Terminal } else { Pane::Preview };
                    let open = UI.with(|u| {
                        let u = &mut *u.borrow_mut();
                        u.pane = if u.pane == Some(want) { None } else { Some(want) };
                        u.pane_scroll = f32::MAX;
                        u.pane.is_some()
                    });
                    if open && k == 0 {
                        if CONSOLE.lock().unwrap().is_none() {
                            *TERM_DIR.lock().unwrap() = folder.clone();
                            term_send(""); // start it so the prompt shows
                        }
                        place_edit(hwnd);
                        let _ = SetFocus(Some(HWND(TEDIT.load(Relaxed) as *mut c_void)));
                    } else {
                        place_edit(hwnd);
                    }
                    if open && k == 2 {
                        DETECTED.store(false, Relaxed);
                        load_servers();
                    }
                }
                1 => {
                    // the Diff pane, docked on the right (click again to close)
                    let open = UI.with(|u| {
                        let u = &mut *u.borrow_mut();
                        u.pane = if u.pane == Some(Pane::Diff) { None } else { Some(Pane::Diff) };
                        u.pane_scroll = 0.0;
                        u.pane.is_some()
                    });
                    if open {
                        load_diff(folder.clone());
                    }
                }
                3 => UI.with(|u| {
                    // the Files pane, docked on the right (click again to close)
                    let u = &mut *u.borrow_mut();
                    u.pane = if u.pane == Some(Pane::Files) { None } else { Some(Pane::Files) };
                    u.pane_scroll = 0.0;
                    u.pane_files = list_dir(&folder);
                    u.pane_dir = folder.clone();
                    let _ = SetWindowTextW(HWND(PEDIT.load(Relaxed) as *mut c_void), w!(""));
                }),
                _ => {
                    use crate::menu::Item;
                    let awake = AWAKE.load(Relaxed);
                    let plan = settings().mode == "plan";
                    let tasks = if BUSY.load(Relaxed) { "Background tasks\t1" } else { "Background tasks" };
                    let items = vec![
                        Item::new(1, 0xE8F2, tasks),
                        Item::new(2, 0xE9D5, "Plan").checked(plan),
                        Item::sep(),
                        Item::new(3, 0xE7E8, "Keep computer awake\tOnly for this session").checked(awake),
                        Item::sep(),
                        Item::new(4, 0xE72C, "Reload sessions"),
                        Item::new(5, 0xE8B7, "Open session file folder"),
                    ];
                    let mut pt = POINT::default();
                    let _ = GetCursorPos(&mut pt);
                    let sc = eff_dpi(hwnd) / 96.0;
                    match crate::menu::pick(hwnd, items, pt.x - (200.0 * sc) as i32, pt.y + (16.0 * sc) as i32) {
                        Some(1) => UI.with(|u| u.borrow_mut().pane = Some(Pane::Terminal)),
                        Some(2) => set_settings(|s| s.mode = if plan { "default".into() } else { "plan".into() }),
                        Some(3) => {
                            // Windows stays awake (the screen may still turn off) while this window runs
                            AWAKE.store(!awake, Relaxed);
                            let flags = if awake { windows::Win32::System::Power::ES_CONTINUOUS } else { windows::Win32::System::Power::ES_CONTINUOUS | windows::Win32::System::Power::ES_SYSTEM_REQUIRED };
                            let _ = windows::Win32::System::Power::SetThreadExecutionState(flags);
                        }
                        Some(4) => _ = std::thread::spawn(|| { *SESSIONS.lock().unwrap() = scan_sessions(); notify(); }),
                        Some(5) => run("explorer.exe", &format!("\"{}\"", projects_dir().display())),
                        _ => {}
                    }
                }
            }
        }
        Act::Min => {
            let _ = ShowWindow(hwnd, SW_MINIMIZE);
        }
        Act::Max => {
            let _ = ShowWindow(hwnd, if IsZoomed(hwnd).as_bool() { SW_RESTORE } else { SW_MAXIMIZE });
        }
        Act::Close => {
            let _ = ShowWindow(hwnd, SW_HIDE);
        }
    }
    place_edit(hwnd); // a pane may have opened or closed: its child boxes follow
    let _ = InvalidateRect(Some(hwnd), None, false);
}

fn hit(x: f32, y: f32) -> Option<Act> {
    UI.with(|u| u.try_borrow().ok().and_then(|ui| ui.hits.iter().rev().find(|(r, _)| x >= r.left && x < r.right && y >= r.top && y < r.bottom).map(|(_, a)| *a)))
}

pub unsafe extern "system" fn proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    // Re-entered while the window's state is in use: a handler called into Windows (a shell call, a
    // menu, a dialog) and that ran a message loop. Touching the state again would panic and close the
    // window, so this message gets default handling instead.
    if UI.with(|u| u.try_borrow_mut().is_err()) && !matches!(msg, WM_NCCREATE | WM_CREATE | WM_NCDESTROY | WM_DESTROY) {
        return DefWindowProcW(hwnd, msg, wp, lp);
    }
    let s = eff_dpi(hwnd) / 96.0;
    let dips = |lp: LPARAM| ((lp.0 & 0xFFFF) as i16 as f32 / s, ((lp.0 >> 16) & 0xFFFF) as i16 as f32 / s);
    match msg {
        WM_CREATE => {
            let inst = windows::Win32::System::LibraryLoader::GetModuleHandleW(None).map(|m| HINSTANCE(m.0)).ok();
            let e = CreateWindowExW(WINDOW_EX_STYLE(0), w!("EDIT"), w!(""), WS_CHILD | WS_VISIBLE | WINDOW_STYLE((ES_MULTILINE | ES_AUTOVSCROLL | ES_WANTRETURN) as u32), 0, 0, 10, 10, Some(hwnd), None, inst, None).unwrap_or_default();
            EDIT_PROC.store(SetWindowLongPtrW(e, GWLP_WNDPROC, edit_proc as *const () as usize as isize), Relaxed);
            EDIT.store(e.0 as isize, Relaxed);
            windows::Win32::UI::Shell::DragAcceptFiles(hwnd, true); // files dropped on the window are attached
            let t = CreateWindowExW(WINDOW_EX_STYLE(0), w!("EDIT"), w!(""), WS_CHILD | WINDOW_STYLE(ES_AUTOHSCROLL as u32), 0, 0, 10, 10, Some(hwnd), None, inst, None).unwrap_or_default();
            TERM_PROC.store(SetWindowLongPtrW(t, GWLP_WNDPROC, term_proc as *const () as usize as isize), Relaxed);
            TEDIT.store(t.0 as isize, Relaxed);
            let pe = CreateWindowExW(WINDOW_EX_STYLE(0), w!("EDIT"), w!(""), WS_CHILD | WINDOW_STYLE(ES_AUTOHSCROLL as u32), 0, 0, 10, 10, Some(hwnd), Some(HMENU(7 as *mut c_void)), inst, None).unwrap_or_default();
            PEDIT.store(pe.0 as isize, Relaxed);
            refont(hwnd);
            SendMessageW(pe, WM_SETFONT, Some(WPARAM(SendMessageW(e, WM_GETFONT, None, None).0 as usize)), Some(LPARAM(1)));
            SetTimer(Some(hwnd), T_ANIM, 380, None);
            fetch_plan();
            // PR badges: the folders of listed sessions that are git checkouts
            std::thread::spawn(|| {
                std::thread::sleep(std::time::Duration::from_secs(3));
                let mut f: Vec<String> = SESSIONS.lock().unwrap().iter().map(|s| s.cwd.clone()).filter(|c| std::path::Path::new(c).join(".git").exists()).collect();
                f.sort();
                f.dedup();
                fetch_prs(f);
            });
            std::thread::spawn(|| {
                *SESSIONS.lock().unwrap() = scan_sessions();
                notify();
            });
        }
        // our own title bar: the whole window is client area, with resize edges and a drag strip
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
                let (l, t, r, b) = (pt.x < e, pt.y < e, pt.x >= rc.right - e, pt.y >= rc.bottom - e);
                let code = match (l, t, r, b) {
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
            if y < TOP && x > side() && hit(x, y).is_none() {
                return LRESULT(HTCAPTION as isize);
            }
            return LRESULT(HTCLIENT as isize);
        }
        WM_SIZE => {
            place_edit(hwnd);
            let _ = InvalidateRect(Some(hwnd), None, false);
        }
        WM_DROPFILES => {
            // each dropped file becomes an @mention in the message box (pictures are sent as images)
            use windows::Win32::UI::Shell::*;
            let drop = HDROP(wp.0 as *mut c_void);
            let n = DragQueryFileW(drop, u32::MAX, None);
            let mut add = String::new();
            for i in 0..n {
                let mut buf = [0u16; 1024];
                let len = DragQueryFileW(drop, i, Some(&mut buf)) as usize;
                let p = String::from_utf16_lossy(&buf[..len]);
                add.push_str(&if p.contains(' ') { format!("@\"{p}\" ") } else { format!("@{p} ") });
            }
            DragFinish(drop);
            let e = HWND(EDIT.load(Relaxed) as *mut c_void);
            let w: Vec<u16> = add.encode_utf16().chain([0]).collect();
            SendMessageW(e, EM_REPLACESEL, Some(WPARAM(1)), Some(LPARAM(w.as_ptr() as isize)));
            let _ = SetFocus(Some(e));
            return LRESULT(0);
        }
        WM_TIMER if wp.0 == T_PANE => {
            if PANE_T0.lock().unwrap().is_none_or(|t0| t0.elapsed().as_millis() as f32 >= PANE_MS) {
                *PANE_T0.lock().unwrap() = None;
                let _ = KillTimer(Some(hwnd), T_PANE);
            }
            place_edit(hwnd);
            let _ = InvalidateRect(Some(hwnd), None, false);
        }
        WM_TIMER if wp.0 == T_GLIDE => {
            let more = UI.with(|u| {
                let mut u = u.borrow_mut();
                let Some((goal, last)) = u.glide else { return false };
                if (u.scroll - last).abs() > 0.5 {
                    u.glide = None; // the conversation's end stopped it
                    return false;
                }
                let (next, done) = crate::files::glide(u.scroll, goal);
                u.scroll = next;
                u.glide = if done { None } else { Some((goal, next)) };
                !done
            });
            if !more { let _ = KillTimer(Some(hwnd), T_GLIDE); }
            let _ = InvalidateRect(Some(hwnd), None, false);
            return LRESULT(0);
        }
        WM_TIMER if wp.0 == T_ANIM => {
            // the session list follows new sessions made elsewhere (the app, the CLI) every 30 s
            static LAST_SCAN: Mutex<Option<std::time::Instant>> = Mutex::new(None);
            let due = LAST_SCAN.lock().unwrap().is_none_or(|t| t.elapsed().as_secs() >= 30);
            if due {
                *LAST_SCAN.lock().unwrap() = Some(std::time::Instant::now());
                std::thread::spawn(|| { let list = scan_sessions(); *SCANNED.lock().unwrap() = Some(list); });
            }
            // a fresh list replaces the old one here, on the window's thread, keeping the open session selected
            if let Some(list) = SCANNED.lock().unwrap().take() {
                let open = settings().session;
                let sel = open.as_ref().and_then(|id| list.iter().position(|x| &x.id == id));
                *SESSIONS.lock().unwrap() = list;
                UI.with(|u| { if let Ok(mut u) = u.try_borrow_mut() { if sel.is_some() { u.selected = sel; } } });
                let _ = InvalidateRect(Some(hwnd), None, false);
            }
            let busy = BUSY.load(Relaxed);
            if busy {
                UI.with(|u| u.borrow_mut().anim += 1);
                let _ = InvalidateRect(Some(hwnd), None, false);
            }
            // the CLI helper is ~540 MB: let it go once the session has sat idle long enough
            let mut since = IDLE_SINCE.lock().unwrap();
            let idle = since.get_or_insert_with(std::time::Instant::now).elapsed().as_secs();
            if busy {
                *since = Some(std::time::Instant::now());
            } else if release_helper(busy, PROC.lock().unwrap().is_some(), idle, idle_limit()) {
                drop(since);
                stop_proc();
            }
        }
        WM_CTLCOLOREDIT => {
            let dc = HDC(wp.0 as *mut c_void);
            SetTextColor(dc, COLORREF(0xFFFFFF));
            if lp.0 == PEDIT.load(Relaxed) {
                // the Files filter sits in its own darker box
                SetBkColor(dc, COLORREF(0x232323));
                thread_local! { static BRF: HBRUSH = unsafe { CreateSolidBrush(COLORREF(0x232323)) }; }
                return LRESULT(BRF.with(|b| b.0 as isize));
            }
            SetBkColor(dc, COLORREF(C_LINE));
            thread_local! { static BR: HBRUSH = unsafe { CreateSolidBrush(COLORREF(0x303030)) }; }
            return LRESULT(BR.with(|b| b.0 as isize));
        }
        WM_CC_DATA => {
            let _ = InvalidateRect(Some(hwnd), None, false);
        }
        WM_MOUSEWHEEL => {
            let d = ((wp.0 >> 16) & 0xFFFF) as i16 as f32 / 120.0;
            // the wheel scrolls whatever is under the mouse: the session list or the conversation
            let mut pt = POINT { x: (lp.0 & 0xFFFF) as i16 as i32, y: ((lp.0 >> 16) & 0xFFFF) as i16 as i32 };
            let _ = ScreenToClient(hwnd, &mut pt);
            let scale = eff_dpi(hwnd) / 96.0;
            let over_list = (pt.x as f32) < side() * scale;
            let mut rc = RECT::default();
            let _ = GetClientRect(hwnd, &mut rc);
            let over_pane = UI.with(|u| u.borrow().pane.is_some()) && pt.x as f32 >= rc.right as f32 - pane_w(rc.right as f32 / scale) * scale;
            UI.with(|u| {
                let mut u = u.borrow_mut();
                if over_pane {
                    u.pane_scroll -= d * 84.0; // clamped when drawn
                } else if over_list {
                    u.side_scroll -= d * 68.0; // two rows a notch; clamped when drawn
                } else {
                    // glide there (~100 ms) instead of jumping 72 px a notch
                    let goal = u.glide.map_or(u.scroll, |g| g.0) - d * 72.0;
                    let at = u.scroll;
                    u.glide = Some((goal, at));
                    u.stick = d < 0.0 && u.stick;
                }
            });
            SetTimer(Some(hwnd), T_GLIDE, 8, None);
            let _ = InvalidateRect(Some(hwnd), None, false);
        }
        WM_MOUSEMOVE => {
            let (x, y) = dips(lp);
            let h = hit(x, y);
            let m = UI.with(|u| u.borrow().msgs.iter().position(|(r, _)| x >= r.left && x < r.right && y >= r.top && y < r.bottom + 28.0));
            if UI.with(|u| std::mem::replace(&mut u.borrow_mut().hover_msg, m) != m) {
                let _ = InvalidateRect(Some(hwnd), None, false);
            }
            if UI.with(|u| std::mem::replace(&mut u.borrow_mut().hover, h) != h) {
                let mut tme = TRACKMOUSEEVENT { cbSize: size_of::<TRACKMOUSEEVENT>() as u32, dwFlags: TME_LEAVE, hwndTrack: hwnd, dwHoverTime: 0 };
                let _ = TrackMouseEvent(&mut tme);
                let _ = InvalidateRect(Some(hwnd), None, false);
                // what a button does, or where a link goes, as the app shows on hover
                let tip = match h {
                    Some(Act::Link(i)) => UI.with(|u| u.borrow().links.get(i).cloned()),
                    Some(Act::CtxPart(k)) => ctx_tip(k),
                    Some(a) => tip_for(a).map(String::from),
                    None => None,
                };
                crate::flyout::tooltip(hwnd, tip, false);
            }
        }
        WM_MOUSELEAVE => {
            crate::flyout::tooltip(hwnd, None, false);
            UI.with(|u| u.borrow_mut().hover = None);
            let _ = InvalidateRect(Some(hwnd), None, false);
        }
        WM_LBUTTONUP => {
            let (x, y) = dips(lp);
            match hit(x, y) {
                Some(a) => click(hwnd, a),
                None => {
                    let _ = SetFocus(Some(HWND(EDIT.load(Relaxed) as *mut c_void)));
                }
            }
        }
        WM_RBUTTONUP => {
            // right-click on a session: pin it to the top, or open its folder
            let (x, y) = dips(lp);
            if let Some(Act::Session(i) | Act::RowMenu(i)) = hit(x, y) {
                let mut cur = POINT::default();
                let _ = GetCursorPos(&mut cur);
                session_menu(hwnd, i, false, cur.x, cur.y);
                let _ = InvalidateRect(Some(hwnd), None, false);
            } else if let Some(text) = UI.with(|u| u.borrow().msgs.iter().find(|(r, _)| x >= r.left && x < r.right && y >= r.top && y < r.bottom).map(|(_, t)| t.clone())) {
                // right-click on a message: copy it, put it back in the box to change and send, or ask again
                match menu(hwnd, &[("Copy", "copy"), ("Edit in message box", "edit"), ("Ask again", "again")], "").as_deref() {
                    Some("copy") => crate::settings::copy_text(&text),
                    Some("edit") => {
                        let e = HWND(EDIT.load(Relaxed) as *mut c_void);
                        let _ = SetWindowTextW(e, &windows::core::HSTRING::from(text.replace('\n', "\r\n")));
                        let _ = SetFocus(Some(e));
                    }
                    Some("again") => {
                        // the last thing you asked, sent once more
                        let last = LOG.lock().unwrap().iter().rev().find(|e| e.kind == Kind::User && !e.text.is_empty()).map(|e| e.text.clone());
                        if let Some(t) = last {
                            UI.with(|u| u.borrow_mut().stick = true);
                            send(t);
                        }
                    }
                    _ => {}
                }
            }
        }
        WM_COMMAND if lp.0 == PEDIT.load(Relaxed) && (wp.0 >> 16) as u32 == 0x0300 => {
            // EN_CHANGE in the Files filter: matching entries anywhere below, or the plain listing again
            let q = edit_text(HWND(lp.0 as *mut c_void)).trim().to_string();
            UI.with(|u| {
                let u = &mut *u.borrow_mut();
                u.pane_files = if q.is_empty() { list_dir(&u.pane_dir) } else { filter_files(std::path::Path::new(&u.pane_dir), &q) };
                u.pane_scroll = 0.0;
            });
            let _ = InvalidateRect(Some(hwnd), None, false);
        }
        WM_SETFOCUS => {
            let _ = SetFocus(Some(HWND(EDIT.load(Relaxed) as *mut c_void)));
        }
        WM_ERASEBKGND => return LRESULT(1),
        WM_PAINT => paint(hwnd),
        WM_CLOSE => {
            let mut wpl = WINDOWPLACEMENT { length: size_of::<WINDOWPLACEMENT>() as u32, ..Default::default() };
            if GetWindowPlacement(hwnd, &mut wpl).is_ok() {
                let r = wpl.rcNormalPosition;
                let _ = std::fs::write(place_file(), format!("{} {} {} {} {}", r.left, r.top, r.right - r.left, r.bottom - r.top, (wpl.showCmd == SW_SHOWMAXIMIZED.0 as u32) as i32));
            }
            let _ = ShowWindow(hwnd, SW_HIDE);
            // an idle session's CLI process is let go with the window (it is hundreds of MB); the session
            // is resumed by id on the next message. A reply still being written keeps running.
            if !BUSY.load(Relaxed) {
                stop_proc();
            }
        }
        _ => return DefWindowProcW(hwnd, msg, wp, lp),
    }
    LRESULT(0)
}

fn place_file() -> std::path::PathBuf {
    std::path::PathBuf::from(std::env::var("LOCALAPPDATA").unwrap_or_default()).join("shellbits").join("claude-place.txt")
}

pub unsafe fn show(inst: HINSTANCE) {
    let mut h = HWND(WIN.load(Relaxed) as *mut c_void);
    if h.is_invalid() {
        let wc = WNDCLASSW { lpfnWndProc: Some(proc), hInstance: inst, lpszClassName: w!("shellbits_claude"), hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(), ..Default::default() };
        RegisterClassW(&wc);
        let Ok(w_) = CreateWindowExW(WINDOW_EX_STYLE(0), w!("shellbits_claude"), w!("Claude Code"), WS_OVERLAPPEDWINDOW, CW_USEDEFAULT, CW_USEDEFAULT, 1400, 900, None, None, Some(inst), None) else { return };
        h = w_;
        WIN.store(h.0 as isize, Relaxed);
        // where you left it last time
        if let Some((x, y, cw, ch, max)) = crate::photos::parse_place(&std::fs::read_to_string(place_file()).unwrap_or_default()) {
            let wpl = WINDOWPLACEMENT { length: size_of::<WINDOWPLACEMENT>() as u32, showCmd: if max { SW_SHOWMAXIMIZED.0 as u32 } else { SW_HIDE.0 as u32 }, rcNormalPosition: RECT { left: x, top: y, right: x + cw, bottom: y + ch }, ..Default::default() };
            let _ = SetWindowPlacement(h, &wpl);
        }
        let dark = 1u32;
        let _ = DwmSetWindowAttribute(h, DWMWA_USE_IMMERSIVE_DARK_MODE, &dark as *const _ as *const c_void, 4);
        let _ = DwmExtendFrameIntoClientArea(h, &MARGINS { cxLeftWidth: 0, cxRightWidth: 0, cyTopHeight: 1, cyBottomHeight: 0 });
        let _ = SetWindowPos(h, None, 0, 0, 0, 0, SWP_FRAMECHANGED | SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER);
        place_edit(h);
    }
    crate::flyout::show_painted(h, SW_SHOW); // painted before it appears: never an empty frame
    crate::flyout::force_foreground(h);
    let _ = SetFocus(Some(HWND(EDIT.load(Relaxed) as *mut c_void)));
}

/// `shellbits --snapshot-claude out.bmp`: the window drawn off-screen at 1920x1032 with your newest
/// session open, for side-by-side comparison with the desktop app.
pub unsafe fn snapshot(path: &str) -> windows::core::Result<()> {
    std::env::set_var("SHELLBITS_SNAPSHOT", "1");
    let (w, h) = (1920, 1032);
    let t0 = std::time::Instant::now();
    let sessions = scan_sessions();
    let t_scan = t0.elapsed();
    // SHELLBITS_SESSION picks a session by title (to compare against a capture of the real app)
    let want = std::env::var("SHELLBITS_SESSION").unwrap_or_default().to_lowercase();
    let pick = sessions.iter().position(|s| !want.is_empty() && s.title.to_lowercase().contains(&want)).unwrap_or(0);
    let t1 = std::time::Instant::now();
    if let Some(first) = sessions.get(pick).cloned() {
        *LOG.lock().unwrap() = load_history(&first);
        let modes = APP_MODES.lock().unwrap().as_ref().and_then(|m| m.get(&first.id).cloned());
        set_settings(|s| {
            s.folder = first.cwd.clone();
            s.session = Some(first.id.clone());
            if let Some((effort, mode)) = &modes {
                if !effort.is_empty() { s.effort = effort.clone(); }
                if !mode.is_empty() { s.mode = mode.clone(); }
            }
        });
        UI.with(|u| u.borrow_mut().selected = Some(pick));
        // SHELLBITS_FIND="text": show Find in page with that query (renders only)
        if let Ok(q) = std::env::var("SHELLBITS_FIND") {
            *FIND.lock().unwrap() = Some((q, 0, true));
        }
        // SHELLBITS_CONTEXT_REPORT=1: wait for the CLI's own context report (a local command, no model call)
        if std::env::var_os("SHELLBITS_CONTEXT_REPORT").is_some() {
            fetch_report(&first.id, &first.cwd);
            for _ in 0..150 {
                if REPORT.lock().unwrap().is_some() { break; }
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
        }
        // SHELLBITS_PANE=files|diff: show that docked pane in the snapshot
        // SHELLBITS_TODOS="text|status;...": a task list to show in the snapshot
        if let Ok(t) = std::env::var("SHELLBITS_TODOS") {
            *TODOS.lock().unwrap() = t.split(';').filter_map(|x| x.split_once('|')).map(|(a, b)| (a.to_string(), b.to_string())).collect();
        }
        if std::env::var_os("SHELLBITS_BUSY").is_some() {
            BUSY.store(true, Relaxed);
            BUSY_SINCE.store(windows::Win32::System::SystemInformation::GetTickCount64() - 11_000, Relaxed);
        }
        match std::env::var("SHELLBITS_PANE").unwrap_or_default().as_str() {
            "files" => UI.with(|u| {
                let u = &mut *u.borrow_mut();
                (u.pane, u.pane_files, u.pane_dir) = (Some(Pane::Files), list_dir(&first.cwd), first.cwd.clone());
            }),
            "terminal" => {
                *TERM_DIR.lock().unwrap() = first.cwd.clone();
                term_send("echo 'hello from the terminal pane'\r");
                term_send("Get-Location\r");
                term_send("powershell -nop -c \"Write-Host 'an error line' -ForegroundColor Red; Write-Host 'done' -ForegroundColor Green\"\r");
                std::thread::sleep(std::time::Duration::from_millis(3500));
                UI.with(|u| { let u = &mut *u.borrow_mut(); u.pane = Some(Pane::Terminal); u.pane_scroll = f32::MAX; });
            }
            "settings" => UI.with(|u| u.borrow_mut().pane = Some(Pane::Settings)),
            "preview" => {
                load_servers();
                std::thread::sleep(std::time::Duration::from_millis(2500));
                UI.with(|u| u.borrow_mut().pane = Some(Pane::Preview));
            }
            "diff" => {
                UI.with(|u| u.borrow_mut().pane = Some(Pane::Diff));
                load_diff(first.cwd.clone());
                std::thread::sleep(std::time::Duration::from_millis(1500)); // let git answer
            }
            _ => {}
        }
    }
    *SESSIONS.lock().unwrap() = sessions;
    UI.with(|u| -> windows::core::Result<()> {
        let mut ui = u.borrow_mut();
        ui.gfx = Some(make_gfx()?);
        let bi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER { biSize: size_of::<BITMAPINFOHEADER>() as u32, biWidth: w, biHeight: -h, biPlanes: 1, biBitCount: 32, ..Default::default() },
            ..Default::default()
        };
        let mut bits = std::ptr::null_mut();
        let dib = CreateDIBSection(None, &bi, DIB_RGB_COLORS, &mut bits, None, 0)?;
        let dc = CreateCompatibleDC(None);
        let old = SelectObject(dc, dib.into());
        let rt = ui.gfx.as_ref().unwrap().rt.clone();
        rt.BindDC(dc, &RECT { left: 0, top: 0, right: w, bottom: h })?;
        rt.SetDpi(96.0, 96.0);
        let t_load = t1.elapsed();
        rt.BeginDraw();
        let t2 = std::time::Instant::now();
        draw(&mut ui, w as f32, h as f32, true)?;
        let t_draw = t2.elapsed();
        // a second frame: what every repaint (scrolling, hovering) costs once things are warm
        let t3 = std::time::Instant::now();
        draw(&mut ui, w as f32, h as f32, true)?;
        let t_again = t3.elapsed();
        rt.EndDraw(None, None)?;
        let _ = GdiFlush();
        // where the time goes, for tuning: %TEMP%\shellbits-claude-timing.txt
        let _ = std::fs::write(
            std::env::temp_dir().join("shellbits-claude-timing.txt"),
            format!("sessions listed: {} in {} ms\nhistory loaded: {} entries in {} ms\nfirst frame: {} ms\nnext frame: {} ms", SESSIONS.lock().unwrap().len(), t_scan.as_millis(), LOG.lock().unwrap().len(), t_load.as_millis(), t_draw.as_millis(), t_again.as_millis()),
        );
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
        SelectObject(dc, old);
        let _ = DeleteDC(dc);
        let _ = DeleteObject(dib.into());
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    #[test]
    fn live_output_path() {
        assert_eq!(super::live_output("Command running in background with ID: b1. Output is being written to: C:\\t\\b1.output\nmore"), Some("C:\\t\\b1.output".to_string()));
        assert_eq!(super::live_output("done"), None);
    }
    #[test]
    fn background_tasks_listed() {
        let t = concat!(
            r#"{"message":{"content":[{"type":"tool_use","id":"t1","name":"Bash","input":{"command":"a","description":"Render clip","run_in_background":true}}]}}"#, "\n",
            r#"{"message":{"content":[{"type":"tool_result","tool_use_id":"t1","content":"Command running in background with ID: b1x"}]}}"#, "\n",
            r#"{"message":{"content":[{"type":"tool_use","id":"t2","name":"Bash","input":{"command":"sleep 9","run_in_background":true}}]}}"#, "\n",
            r#"{"message":{"content":[{"type":"tool_result","tool_use_id":"t2","content":"Command running in background with ID: b2y"}]}}"#, "\n",
            r#"{"message":{"content":"<task-notification><task-id>b1x</task-id><status>completed</status></task-notification>"}}"#, "\n");
        let (run, fin) = super::background_tasks(t);
        assert_eq!(run, vec![("sleep 9".to_string(), true)]);
        assert_eq!(fin, 1);
    }
    #[test]
    fn scheduled_tasks_read_their_skill_files() {
        // reads whatever this PC has; every entry must have a name and point at a SKILL.md
        for (name, _, file) in scheduled_tasks() {
            assert!(!name.is_empty());
            assert!(file.ends_with("SKILL.md"));
        }
    }

    #[test]
    fn bullets_split_out() {
        let b = bullet_blocks("Intro\n\n- one\n  - nested\n- two\n\nAfter");
        assert_eq!(b, vec![(false, "Intro".into()), (true, "one\n  - nested".into()), (true, "two".into()), (false, "After".into())]);
        assert_eq!(bullet_blocks("plain"), vec![(false, "plain".into())]);
    }

    #[test]
    fn huge_text_is_cut_for_display() {
        assert_eq!(shown_text("short".into()), "short");
        let big = "\u{e9}".repeat(SHOWN_MAX + 5);
        let s = shown_text(big);
        assert!(s.ends_with("(5 more characters not shown)"));
        assert_eq!(s.chars().filter(|c| *c == '\u{e9}').count(), SHOWN_MAX);
    }

    #[test]
    fn png_header_size_and_fit() {
        let mut png = vec![0x89, b'P', b'N', b'G', 13, 10, 26, 10, 0, 0, 0, 13, b'I', b'H', b'D', b'R'];
        png.extend(1920u32.to_be_bytes());
        png.extend(1080u32.to_be_bytes());
        assert_eq!(png_size(&png), Some((1920, 1080)));
        assert_eq!(fit_thumb(1920, 1080), (240, 135));
        assert_eq!(fit_thumb(100, 50), (100, 50));
        assert_eq!(png_size(b"GIF89a.................."), None);
    }

    #[test]
    fn app_plan_steps() {
        let l = apply_plan(vec![], &serde_json::json!({"items": [{"content": "a", "status": "in_progress"}, {"content": "b", "status": "pending"}]}));
        let l = apply_plan(l, &serde_json::json!({"advance": true}));
        assert_eq!(l[0].1, "completed");
        assert_eq!(l[1].1, "in_progress");
        let l = apply_plan(l, &serde_json::json!({"done": [2]}));
        assert_eq!(l[1].1, "completed");
    }

    #[test]
    fn reads_seen_times() {
        let m = parse_seen("a 10\nb x\nc 20");
        assert_eq!(m.get("a"), Some(&10));
        assert_eq!(m.get("b"), None);
        assert_eq!(m.len(), 2);
    }

    #[test]
    fn pane_slide_eases_out() {
        assert_eq!(pane_ease(0.0), 0.0);
        assert_eq!(pane_ease(1.0), 1.0);
        assert_eq!(pane_ease(2.0), 1.0);
        assert!(pane_ease(0.5) > 0.8);
    }

    #[test]
    fn reads_the_apps_pinned_order() {
        let c = r#"{"preferences":{"epitaxyPrefs":{"dframe-local-slice":{"pinnedOrder":["code:local_b","code:local_a"]}}}}"#;
        assert_eq!(pinned_order(c), vec!["local_b".to_string(), "local_a".to_string()]);
        assert!(pinned_order("{}").is_empty());
    }

    #[test]
    fn numstat_follows_renames() {
        assert_eq!(renamed_to("{ => res}/app.manifest"), "res/app.manifest");
        assert_eq!(renamed_to("src/{a.rs => b.rs}"), "src/b.rs");
        assert_eq!(renamed_to("old.txt => new.txt"), "new.txt");
        assert_eq!(renamed_to("plain.rs"), "plain.rs");
    }

    #[test]
    fn files_filter_searches_below() {
        let d = std::env::temp_dir().join(format!("sb-filter-{}", std::process::id()));
        let _ = std::fs::create_dir_all(d.join("src").join("deep"));
        let _ = std::fs::create_dir_all(d.join("target"));
        let _ = std::fs::write(d.join("src").join("deep").join("Main.rs"), "");
        let _ = std::fs::write(d.join("target").join("main.o"), "");
        let _ = std::fs::write(d.join("readme.md"), "");
        let f = filter_files(&d, "MAIN");
        assert_eq!(f, vec![("src\\deep\\Main.rs".to_string(), false)]);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn footer_name_and_plan() {
        let a = serde_json::json!({"displayName": "chole bhature", "organizationType": "claude_max"});
        assert_eq!(footer_of(&a), ("chole bhature".into(), Some("Max".into())));
        assert_eq!(footer_of(&serde_json::json!({})), (String::new(), None));
    }

    #[test]
    fn context_rows_in_the_apps_order() {
        let mut v = vec!["Free space", "System tools (deferred)", "System prompt", "Messages", "Autocompact buffer", "MCP tools (deferred)", "Skills"];
        v.sort_by_key(|n| report_rank(n));
        assert_eq!(v, ["Messages", "System prompt", "Skills", "Autocompact buffer", "Free space", "MCP tools (deferred)", "System tools (deferred)"]);
    }

    #[test]
    fn find_ranges_are_utf16() {
        assert_eq!(match_ranges("Hello hello", "HELLO"), vec![(0, 5), (6, 5)]);
        assert_eq!(match_ranges("\u{1F600}ab", "ab"), vec![(2, 2)]);
        assert!(match_ranges("abc", "").is_empty());
    }

    #[test]
    fn files_tree_opens_and_closes_in_place() {
        let rows = vec![("a".to_string(), true), ("b.txt".to_string(), false)];
        let open = tree_toggle(rows.clone(), 0, vec![("c".into(), true), ("d.rs".into(), false)]);
        assert_eq!(open.iter().map(|r| r.0.as_str()).collect::<Vec<_>>(), ["a", "a\\c", "a\\d.rs", "b.txt"]);
        let deeper = tree_toggle(open.clone(), 1, vec![("e".into(), false)]);
        assert_eq!(deeper[2].0, "a\\c\\e");
        assert_eq!(tree_toggle(deeper, 0, vec![]), rows);
    }

    #[test]
    fn numstat_reads_git_lines() {
        assert_eq!(numstat("17\t0\tCargo.toml\n-\t-\tpic.png\n5\t3\tsrc/a b.rs"), vec![("Cargo.toml".into(), 17, 0), ("pic.png".into(), 0, 0), ("src/a b.rs".into(), 5, 3)]);
    }

    #[test]
    fn fork_rewrites_only_the_session_id() {
        let log = "{\"sessionId\":\"a\",\"text\":\"sessionId a\"}";
        assert_eq!(fork_text(log, "a", "b"), "{\"sessionId\":\"b\",\"text\":\"sessionId a\"}");
        let id = new_session_id();
        assert_eq!(id.len(), 36);
        assert_eq!(&id[14..15], "4");
    }

    #[test]
    fn find_matches_items_case_insensitively() {
        let t: Vec<String> = ["Hello there", "nothing", "say HELLO"].iter().map(|s| s.to_string()).collect();
        assert_eq!(find_hits(&t, "hello"), vec![0, 2]);
        assert!(find_hits(&t, "").is_empty());
    }

    #[test]
    fn changes_count_lines_like_a_diff() {
        assert_eq!(line_delta("a\nb\nc", "a\nB\nc\nd"), (2, 1));
        assert_eq!(line_delta("", "x\ny"), (2, 0));
        let log = r#"{"type":"assistant","message":{"content":[{"type":"tool_use","name":"Write","input":{"file_path":"f","content":"1\n2\n3"}}]}}
{"type":"assistant","message":{"content":[{"type":"tool_use","name":"Edit","input":{"file_path":"f","old_string":"2","new_string":"two\nzwei"}}]}}"#;
        assert_eq!(session_changes(log), (5, 1));
        assert_eq!(thousands(14237), "14,237");
        assert_eq!(thousands(693), "693");
    }

    #[test]
    fn status_line_counts_up() {
        assert_eq!(super::status_line(12_400), "Working\u{2026} 12s");
        assert_eq!(super::status_line(75_000), "Working\u{2026} 1m 15s");
    }

    #[test]
    fn listening_ports() {
        let ns = "  TCP    0.0.0.0:135     0.0.0.0:0   LISTENING   1100\n  TCP    127.0.0.1:5173  0.0.0.0:0   LISTENING   42\n  TCP    [::]:5173       [::]:0      LISTENING   42\n  TCP    192.168.1.5:3000  0.0.0.0:0  LISTENING   7\n  TCP    127.0.0.1:8080  1.2.3.4:5  ESTABLISHED  9\n";
        assert_eq!(super::listening(ns), vec![(5173, 42)]);
    }

    #[test]
    fn context_rows_add_up() {
        let rows = super::breakdown(100_000.0, 200_000.0, 2_000.0, 3_000.0);
        assert_eq!(rows.iter().map(|r| r.2).sum::<f64>(), 200_000.0);
        assert_eq!(rows[0].2, 95_000.0);
        assert_eq!(rows[3].2, 6_600.0);
        // estimates never exceed what is in use
        let small = super::breakdown(1_000.0, 200_000.0, 5_000.0, 5_000.0);
        assert_eq!((small[2].2, small[1].2, small[0].2), (1_000.0, 0.0, 0.0));
    }

    #[test]
    fn connectors_global_then_folder() {
        let cfg = serde_json::json!({"mcpServers": {"a": {"command": "x"}}, "projects": {"C:/Work/app": {"mcpServers": {"kaggle": {"type": "http"}, "a": {}}}}});
        assert_eq!(super::connectors(&cfg, r"C:\work\app\"), vec![("a".to_string(), "stdio".to_string()), ("kaggle".to_string(), "http".to_string())]);
        assert_eq!(super::connectors(&cfg, "D:/other").len(), 1);
    }

    #[test]
    fn task_card_and_compact_room() {
        let t = |s: &str| (String::from("x"), s.to_string());
        assert_eq!(super::task_card_h(&[]), 0.0);
        assert_eq!(super::task_card_h(&[t("completed"), t("completed")]), 0.0);
        assert_eq!(super::task_card_h(&[t("completed"), t("pending")]), 96.0); // heading row + two 28 px steps
        assert_eq!(super::until_compact(918_300.0, 1_000_000.0).round(), 48_700.0); // the app showed "48k" here
        assert_eq!(super::until_compact(990_000.0, 1_000_000.0), 0.0);
    }

    #[test]
    fn mentions_list_folders_first_and_skip_build_dirs() {
        let d = std::env::temp_dir().join("shellbits-mention-test");
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("src")).unwrap();
        std::fs::create_dir_all(d.join("target")).unwrap();
        std::fs::write(d.join("src").join("main.rs"), "").unwrap();
        std::fs::write(d.join("a b.txt"), "").unwrap();
        assert_eq!(super::mention_list(&d, 10), vec!["src/", "src/main.rs", "a b.txt"]);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn base64_round_trip() {
        for data in [&b""[..], b"a", b"ab", b"abc", b"abcd", &(0u8..=255).collect::<Vec<_>>()] {
            assert_eq!(super::unbase64(&super::base64(data)).unwrap(), data);
        }
        assert!(super::unbase64("ab$c").is_none());
    }

    #[test]
    fn user_groups_from_app_config() {
        let cfg = r#"{"preferences":{"epitaxyPrefs":{"dframe-group-scopes":{"a/b":{"groups":[{"id":"cg-1","name":"cracking tutti","mode":"code"}],"assignments":{"code:local_x":"cg-1","code:local_y":"cg-gone","chat:z":"cg-1"}}}}}}"#;
        let g = super::user_groups(cfg, "");
        assert!(super::user_groups(cfg, "other-account").is_empty());
        assert_eq!(g.get("local_x"), Some(&("cracking tutti".to_string(), usize::MAX)));
        let g2 = super::user_groups(r#"{"preferences":{"epitaxyPrefs":{"dframe-group-scopes":{"s":{"groups":[{"id":"g","name":"n"}],"assignments":{"code:local_a":"g","code:local_b":"g"},"order":{"g":["code:local_b","code:local_a"]}}}}}}"#, "s");
        assert_eq!(g2["local_b"].1, 0);
        assert_eq!(g2["local_a"].1, 1);
        assert_eq!(g.len(), 1);
        assert!(super::user_groups("not json", "").is_empty());
    }

    #[test]
    fn settings_pane_hides_secrets() {
        let l = super::settings_lines(r#"{"model":"sonnet","env":{"ANTHROPIC_AUTH_TOKEN":"secret-123","X":"1"},"permissions":{"allow":["a","b"],"defaultMode":"plan"}}"#, "{}");
        let all = format!("{l:?}");
        assert!(!all.contains("secret-123"));
        assert!(all.contains("ANTHROPIC_AUTH_TOKEN"));
        assert_eq!(l[1].1, "sonnet");
        assert_eq!(l[2].1, "Plan mode");
        assert_eq!(l[3].1, "2 / 0");
        assert!(l[0].1.starts_with("Not signed in"));
    }

    #[test]
    fn question_cards() {
        let input = serde_json::json!({"questions":[{"question":"Which?","options":[{"label":"A","description":"first"},{"label":"B"}]},{"question":"Sure?","options":[{"label":"Yes"}]}]});
        let (t, o) = super::question_card(&input, &[]).unwrap();
        assert!(t.contains("Question 1 of 2") && t.contains("Which?"));
        assert_eq!(o, vec!["A \u{2014} first".to_string(), "B".into()]);
        assert!(super::question_card(&input, &["B".into()]).unwrap().0.contains("Sure?"));
        let picks = vec!["B".to_string(), "Yes".into()];
        assert!(super::question_card(&input, &picks).is_none());
        let a = super::question_answer(&input, &picks);
        assert_eq!(a["answers"]["Which?"], "B");
        assert_eq!(a["answers"]["Sure?"], "Yes");
        assert!(a["questions"].is_array());
    }

    #[test]
    fn one_file_step() {
        assert_eq!(super::single_step("Read", r"Read  C:\x\b2cb20eie.output"), Some(("Read", "b2cb20eie.output".to_string())));
        assert_eq!(super::single_step("Edit", "Edit  src/main.rs"), Some(("Edited", "main.rs".to_string())));
        assert_eq!(super::single_step("Bash", "Bash  ls"), None);
    }

    #[test]
    fn reads_context_report() {
        let md = "## Context Usage\n\n**Model:** x  \n**Tokens:** 159.7k / 200k (80%)\n\n### Estimated usage by category\n\n| Category | Tokens | Percentage |\n|----------|--------|------------|\n| System prompt | 10.6k | 5.3% |\n| Memory files | 382 | 0.2% |\n| Free space | 7.3k | 3.7% |\n\n### Skills\n\n| Skill | Source | Tokens |\n|---|---|---|\n| a | User | < 20 |\n";
        let (rows, used, window) = super::context_report(md).unwrap();
        assert_eq!((used, window), (159_700.0, 200_000.0));
        assert_eq!(rows, vec![("System prompt".to_string(), 10_600.0), ("Memory files".to_string(), 382.0), ("Free space".to_string(), 7_300.0)]);
        assert_eq!(super::parse_tokens("< 20"), Some(20.0));
        assert_eq!(super::parse_tokens("1.2M"), Some(1_200_000.0));
        assert!(super::context_report("nothing").is_none());
    }

    #[test]
    fn plan_word() {
        assert_eq!(super::plan_label(r#"{"loggedIn":false,"authMethod":"none"}"#), None);
        assert_eq!(super::plan_label(r#"{"loggedIn":true,"subscriptionType":"max"}"#), Some("Max".into()));
        assert_eq!(super::plan_label(r#"{"loggedIn":true}"#), Some("Signed in".into()));
    }

    #[test]
    fn reads_mcp_list() {
        let l = super::mcp_status("Checking MCP server health...\n\ngithub: npx gh - \u{2713} Connected\nclaude.ai Gmail: https://x - ! Needs authentication\nbad: foo - \u{2717} Failed to connect\n");
        assert_eq!(l.len(), 3);
        assert_eq!(l[1], ("claude.ai Gmail".to_string(), "Needs sign-in".to_string()));
        assert_eq!(super::to_reconnect(&l), 2);
    }

    #[test]
    fn pr_badge_only_when_open() {
        assert_eq!(super::open_pr(r#"{"number":12,"state":"OPEN"}"#), Some(12));
        assert_eq!(super::open_pr(r#"{"number":12,"state":"MERGED"}"#), None);
        assert_eq!(super::open_pr("not json"), None);
    }

    #[test]
    fn code_colours_and_markdown() {
        let h = super::highlight("let x = \"hi\"; // note\n42", "rust");
        assert_eq!(h[0], (0, 3, super::Tok::Keyword));
        assert!(h.contains(&(8, 4, super::Tok::Str)));
        assert!(h.contains(&(14, 7, super::Tok::Comment)));
        assert!(h.contains(&(22, 2, super::Tok::Number)));
        assert_eq!(super::blocks_lang("a\n```python\nx=1\n```")[1].2, "python");
        assert!(super::lines("- [ ] todo\n- [x] done").contains('\u{2611}'));
        let (t, runs) = super::inline("a ~~b~~ c");
        assert_eq!((t.as_str(), runs[0].2), ("a b c", super::Style::Strike));
    }

    #[test]
    fn step_details() {
        let v = serde_json::json!({"file_path": "a.rs", "old_string": "x = 1", "new_string": "x = 2"});
        assert_eq!(super::tool_detail("Edit", &v), "- x = 1\n+ x = 2");
        assert_eq!(super::tool_detail("Read", &serde_json::json!({"offset": 10, "limit": 5})), "  lines 10-15");
        assert_eq!(super::tool_detail("Bash", &serde_json::json!({"command": "ls"})), "");
    }

    #[test]
    fn mode_cycle() {
        assert_eq!(super::next_mode("default"), "acceptEdits");
        assert_eq!(super::next_mode("acceptEdits"), "plan");
        assert_eq!(super::next_mode("plan"), "default");
        assert_eq!(super::next_mode("bypassPermissions"), "default");
    }

    #[test]
    fn markdown_export() {
        let log = vec![super::Entry::new(super::Kind::User, "hi"), super::Entry::new(super::Kind::Assistant, "hello"), super::Entry::new(super::Kind::Tool, "Bash  ls\n- x")];
        assert_eq!(super::conversation_markdown(&log), "## You\n\nhi\n\n## Claude\n\nhello\n\n> Bash  ls\n\n");
    }

    #[test]
    fn sidebar_time_and_images() {
        assert_eq!(super::time_ago(1000, 990), "now");
        assert_eq!(super::time_ago(10_000, 10_000 - 300), "5m");
        assert_eq!(super::time_ago(200_000, 200_000 - 7200), "2h");
        assert_eq!(super::time_ago(10_000_000, 10_000_000 - 3 * 86_400), "3d");
        let (t, runs) = super::inline("see ![chart](https://x/y.png) here");
        assert_eq!((t.as_str(), runs[0].2), ("see [image: chart] here", super::Style::Link));
        assert_eq!(super::slash_help("compact"), "Summarise the conversation to free up context");
    }

    #[test]
    fn slash_list_has_builtins_then_user_ones_once() {
        let v = super::slash_commands(&["ponytail".into(), "compact".into()], &["deploy".into()]);
        assert_eq!(v[0], "compact");
        assert_eq!(v.iter().filter(|n| *n == "compact").count(), 1);
        assert!(v.ends_with(&["ponytail".to_string(), "deploy".to_string()]));
    }

    use super::*;
    use serde_json::json;

    #[test]
    fn streams_then_finalises_one_reply() {
        let (mut log, mut live) = (Vec::new(), None);
        apply(&json!({"type":"stream_event","event":{"type":"content_block_delta","delta":{"type":"text_delta","text":"Hel"}}}), &mut log, &mut live, false);
        apply(&json!({"type":"stream_event","event":{"type":"content_block_delta","delta":{"type":"text_delta","text":"lo"}}}), &mut log, &mut live, false);
        assert_eq!(log[0].text, "Hello");
        apply(&json!({"type":"assistant","message":{"content":[{"type":"text","text":"Hello!"}]}}), &mut log, &mut live, false);
        assert_eq!(log.len(), 1);
        assert_eq!(log[0].text, "Hello!");
    }

    #[test]
    fn tool_summary_like_the_app() {
        assert_eq!(summary(&["Bash", "Read", "Read", "Edit"]), "Ran a command, read 2 files, edited a file");
        assert_eq!(summary(&["Grep"]), "Searched");
    }

    #[test]
    fn permission_request_becomes_a_prompt() {
        let (mut log, mut live) = (Vec::new(), None);
        apply(&json!({"type":"control_request","request_id":"r1","request":{"subtype":"can_use_tool","tool_name":"Bash","input":{"command":"rm x"}}}), &mut log, &mut live, false);
        assert_eq!(log[0].kind, Kind::Permission);
        assert_eq!(log[0].request_id, "r1");
        assert!(log[0].text.contains("Bash  rm x"));
    }

    #[test]
    fn markdown_blocks_and_inline() {
        // tables are split out of the prose around them
        let t = tables("Before\n\n| Area | Match |\n|---|---|\n| Display | 100% |\n| Keypad | 99.4% |\n\nAfter");
        assert_eq!(t.len(), 3);
        assert_eq!(t[0], Seg::Text("Before".into()));
        assert_eq!(t[1], Seg::Table(vec![vec!["Area".into(), "Match".into()], vec!["Display".into(), "100%".into()], vec!["Keypad".into(), "99.4%".into()]], vec![Align::Left, Align::Left]));
        assert_eq!(aligns("|:--|:-:|--:|---|"), vec![Align::Left, Align::Center, Align::Right, Align::Left]);
        assert_eq!(t[2], Seg::Text("\nAfter".into()));
        assert_eq!(tables("a | b is not a table\n| nor is this alone |"), vec![Seg::Text("a | b is not a table\n| nor is this alone |".into())]);
        assert_eq!(column_widths(&[100.0, 200.0], 400.0), vec![100.0, 200.0]);
        assert_eq!(column_widths(&[400.0, 400.0], 400.0), vec![200.0, 200.0]);
        let b = blocks("Hi\n```\ncode\n```\nbye");
        assert_eq!(b, vec![(false, "Hi".to_string()), (true, "code".to_string()), (false, "bye".to_string())]);
        let (t, runs) = inline("a **b** `c`");
        assert_eq!(t, "a b c");
        assert_eq!(runs, vec![(2, 1, Style::Bold), (4, 1, Style::Code)]);
        // links show their text, italics need to hug the words, stray asterisks stay
        assert_eq!(inline("see [the docs](https://x.y/z) now"), ("see the docs now".to_string(), vec![(4, 8, Style::Link)]));
        assert_eq!(inline("an *important* point"), ("an important point".to_string(), vec![(3, 9, Style::Italic)]));
        assert_eq!(inline("2 * 3 * 4"), ("2 * 3 * 4".to_string(), vec![]));
        assert_eq!(inline("[not a link] at all"), ("[not a link] at all".to_string(), vec![]));
        assert_eq!(inline_links("a [b](https://x.y) and [c]( http://z )").2, vec!["https://x.y".to_string(), "http://z".to_string()]);
        assert!(safe_link("https://claude.com/x") && safe_link("HTTP://a.b"));
        assert!(!safe_link("file:///C:/Windows/system32/calc.exe") && !safe_link("C:/x.exe") && !safe_link("javascript:alert(1)") && !safe_link("ms-settings:"));
        // line level: headings by size, nested bullets, quotes, rules
        assert_eq!(inline(&lines("# Top\n## Mid **x**\n#### Deep")), ("Top\nMid x\nDeep".to_string(), vec![(0, 3, Style::H1), (4, 5, Style::H2), (10, 4, Style::H3)]));
        assert_eq!(lines("- a\n  - b\n1. c"), "\u{2022} a\n\u{a0}\u{a0}\u{a0}\u{a0}\u{25e6} b\n1. c");
        assert_eq!(inline(&lines("> quoted")), ("quoted".to_string(), vec![(0, 6, Style::Quote)]));
        assert_eq!(lines("---"), "\u{2500}".repeat(24));
    }

    #[test]
    fn untitled_sessions_take_their_first_message() {
        assert_eq!(prompt_title(&json!("Fix the login page\nand the footer")).as_deref(), Some("Fix the login page"));
        assert_eq!(prompt_title(&json!([{"type":"text","text":"<system-reminder>ignore</system-reminder>"},{"type":"text","text":"  What is the capital of France?"}])).as_deref(), Some("What is the capital of France?"));
        assert_eq!(prompt_title(&json!([{"type":"tool_result","content":"output"}])), None);
        assert_eq!(prompt_title(&json!("<command-name>/loop</command-name>")), None);
        assert_eq!(prompt_title(&json!("x".repeat(100))).map(|t| t.len()), Some(60));
    }

    #[test]
    fn session_list_cache_round_trips() {
        let list = vec![
            SessionInfo { id: "a1".into(), title: "Fix the\tlogin page".into(), cwd: r"C:\work\site".into(), modified: 1700000000 },
            SessionInfo { id: "b2".into(), title: "New session".into(), cwd: "C:/x y".into(), modified: 5 },
        ];
        let back = sessions_from_text(&sessions_to_text(&list));
        assert_eq!(back.len(), 2);
        assert_eq!((back[0].id.as_str(), back[0].title.as_str(), back[0].cwd.as_str(), back[0].modified), ("a1", "Fix the login page", r"C:\work\site", 1700000000));
        assert_eq!((back[1].cwd.as_str(), back[1].modified), ("C:/x y", 5));
        assert!(sessions_from_text("garbage\nnot\ta\tnumber\tx").is_empty());
    }

    #[test]
    fn renaming_sessions() {
        let v: serde_json::Value = serde_json::from_str(&title_line("abc", "My \"quoted\" name")).unwrap();
        assert_eq!((v["type"].as_str(), v["customTitle"].as_str(), v["sessionId"].as_str()), (Some("custom-title"), Some("My \"quoted\" name"), Some("abc")));
        let lines = [r#"{"type":"ai-title","aiTitle":"Auto"}"#, r#"{"type":"custom-title","customTitle":"First"}"#, r#"{"type":"user"}"#, r#"{"type":"custom-title","customTitle":"Second"}"#, r#"{"type":"ai-title","aiTitle":"Later auto"}"#].join("\n");
        assert_eq!(last_title(&lines).as_deref(), Some("Second")); // your newest name, not a later automatic one
        assert_eq!(last_title(r#"{"type":"ai-title","aiTitle":"Auto"}"#).as_deref(), Some("Auto"));
        assert_eq!(last_title(r#"{"type":"user"}"#), None);
        // on a real file: the line is appended on its own line and read back, the old content untouched
        let p = std::env::temp_dir().join(format!("shellbits-rename-test-{}.jsonl", std::process::id()));
        std::fs::write(&p, r#"{"type":"user","cwd":"C:/x"}"#).unwrap(); // no newline at the end
        rename_in(&p, "abc", "Renamed here").unwrap();
        let text = std::fs::read_to_string(&p).unwrap();
        assert!(text.starts_with("{\"type\":\"user\",\"cwd\":\"C:/x\"}\n{"));
        assert!(text.ends_with('\n'));
        assert_eq!(tail_title(&p).as_deref(), Some("Renamed here"));
        let _ = std::fs::remove_file(&p);
    }

    #[test]
    fn pictures_in_messages() {
        assert_eq!(base64(b""), "");
        assert_eq!(base64(b"f"), "Zg==");
        assert_eq!(base64(b"fo"), "Zm8=");
        assert_eq!(base64(b"foobar"), "Zm9vYmFy");
        assert_eq!(base64(&(0..=255u8).collect::<Vec<u8>>()), "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8gISIjJCUmJygpKissLS4vMDEyMzQ1Njc4OTo7PD0+P0BBQkNERUZHSElKS0xNTk9QUVJTVFVWV1hZWltcXV5fYGFiY2RlZmdoaWprbG1ub3BxcnN0dXZ3eHl6e3x9fn+AgYKDhIWGh4iJiouMjY6PkJGSk5SVlpeYmZqbnJ2en6ChoqOkpaanqKmqq6ytrq+wsbKztLW2t7i5uru8vb6/wMHCw8TFxsfIycrLzM3Oz9DR0tPU1dbX2Nna29zd3t/g4eLj5OXm5+jp6uvs7e7v8PHy8/T19vf4+fr7/P3+/w=="); // every byte value
        let read = |p: &str| (p.ends_with("a.png") || p.ends_with("my shot.jpg")).then(|| b"hi".to_vec());
        // a picture becomes an image block and a label; the words around it stay
        let (shown, content) = message_content("look @C:/pics/a.png please", read);
        assert_eq!(shown, "look [image: a.png] please");
        assert_eq!(content[0]["source"]["media_type"], "image/png");
        assert_eq!(content[0]["source"]["data"], "aGk=");
        assert_eq!(content[1]["text"], "look [image: a.png] please");
        // quoted paths with spaces; files that are not pictures, or cannot be read, stay as typed
        let (shown, content) = message_content("@\"C:/x/my shot.jpg\" and @src/main.rs and @gone.png", read);
        assert_eq!(shown, "[image: my shot.jpg] and @src/main.rs and @gone.png");
        assert_eq!(content.as_array().unwrap().len(), 2);
        assert_eq!(message_content("mail me@example.com", read).0, "mail me@example.com");
    }

    #[test]
    fn nested_session_variables() {
        let v = |names: &[&str]| names.iter().map(|n| n.to_string()).collect::<Vec<_>>();
        assert_eq!(inherited_session_vars(&v(&["PATH", "ANTHROPIC_API_KEY", "CLAUDE_CONFIG_DIR"])), Vec::<&str>::new()); // not inside a session
        assert_eq!(inherited_session_vars(&v(&["PATH", "CLAUDECODE", "CLAUDE_CODE_SESSION_ID", "ANTHROPIC_BASE_URL", "TEMP"])), vec!["CLAUDECODE", "CLAUDE_CODE_SESSION_ID", "ANTHROPIC_BASE_URL"]);
    }

    #[test]
    fn idle_helper_is_released() {
        assert!(release_helper(false, true, 600, 600));
        assert!(!release_helper(false, true, 599, 600)); // not yet
        assert!(!release_helper(true, true, 9999, 600)); // never while it is working
        assert!(!release_helper(false, false, 9999, 600)); // nothing to stop
    }

    #[test]
    fn model_names() {
        assert_eq!(model_name("claude-opus-5-5").as_deref(), Some("Opus 5.5"));
        assert_eq!(model_name("claude-fable-5-2").as_deref(), Some("Fable 5.2"));
        assert_eq!(model_name("claude-sonnet-4-5-20250929").as_deref(), Some("Sonnet 4.5"));
        assert_eq!(model_name("claude-haiku-5-5[1m]").as_deref(), Some("Haiku 5.5 (1M)"));
        assert_eq!(model_name("claude-opus").as_deref(), Some("Opus"));
        assert_eq!(model_name("<synthetic>"), None);
        assert_eq!(model_name(""), None);
    }

    #[test]
    fn panes() {
        assert_eq!(diff_colour("+added line"), 0x6CCB8E);
        assert_eq!(diff_colour("-removed line"), 0xF0806F);
        assert_eq!(diff_colour("+++ b/src/main.rs"), 0x9B9B9B); // a file header, not an addition
        assert_eq!(diff_colour("@@ -1,4 +1,6 @@"), 0x6CB4EE);
        assert_eq!(diff_colour(" context"), 0xD8D8D8);
        let e = |n: &str, d: bool| (n.to_string(), d);
        assert_eq!(sorted_entries(vec![e("b.txt", false), e("src", true), e("A.md", false), e(".git", true), e("Zed", true)]), vec![e(".git", true), e("src", true), e("Zed", true), e("A.md", false), e("b.txt", false)]);
    }

    #[test]
    fn panel_numbers_and_outputs() {
        assert_eq!(tokens(273.0), "273");
        assert_eq!(tokens(1700.0), "1.7k");
        assert_eq!(tokens(10_000.0), "10k");
        assert_eq!(tokens(918_300.0), "918.3k");
        assert_eq!(tokens(1_000_000.0), "1M");
        assert_eq!(tokens(999_960.0), "1M");
        assert_eq!(context_tokens(&json!({"input_tokens": 50000}), "m", Some(500_000.0)), Some((50000.0, 500000.0)));
        // files written or edited, newest first, each once; other tools do not count
        let (mut log, mut live) = (Vec::new(), None);
        for (tool, path) in [("Write", "C:/p/b.txt"), ("Read", "C:/p/zzz.rs"), ("Edit", "C:/p/edited-only.txt"), ("Write", "C:/p/a.rs"), ("Write", "C:/p/b.txt")] {
            apply(&json!({"type":"assistant","message":{"content":[{"type":"tool_use","name":tool,"input":{"file_path":path}}]}}), &mut log, &mut live, true);
        }
        assert_eq!(outputs(&log), vec!["C:/p/b.txt".to_string(), "C:/p/a.rs".to_string()]);
    }

    #[test]
    fn context_meter() {
        let u = json!({"input_tokens": 4, "cache_creation_input_tokens": 3609, "cache_read_input_tokens": 708490, "output_tokens": 765});
        assert_eq!(context_percent(&u, "claude-x", None).map(|p| p.round()), Some(71.0)); // over 200k: a 1M window
        assert_eq!(context_percent(&json!({"input_tokens": 50000, "output_tokens": 0}), "claude-x", None), Some(25.0));
        assert_eq!(context_percent(&json!({"input_tokens": 50000}), "claude-x[1m]", None), Some(5.0));
        assert_eq!(context_percent(&json!({"input_tokens": 50000}), "claude-x", Some(500_000.0)), Some(10.0)); // the reported window wins
        assert_eq!(context_percent(&json!({}), "claude-x", None), None);
        // history lines carry it too
        let (mut log, mut live) = (Vec::new(), None);
        *CONTEXT.lock().unwrap() = None;
        apply(&json!({"type":"assistant","message":{"model":"m","usage":{"input_tokens":100000},"content":[{"type":"text","text":"hi"}]}}), &mut log, &mut live, true);
        assert_eq!(*CONTEXT.lock().unwrap(), Some(50.0));
    }

    #[test]
    fn sidebar_groups() {
        assert!(plan_signed_in(r#"{"claudeAiOauth":{"accessToken":"x","subscriptionType":"max"},"mcpOAuth":{}}"#));
        assert!(!plan_signed_in(r#"{"mcpOAuth":{"a":{"accessToken":"x"}}}"#)); // only connector sign-ins: not a Claude plan
        assert!(!plan_signed_in(""));
        // the real app's record of a session, and what it does to our list
        let rec = r#"{"sessionId":"local_1","cliSessionId":"abc","title":"Part 1","isStarred":true,"isArchived":false,"lastActivityAt":5000000,"folderPlace":{"cwd":"C:/Users/me/Desktop/proj"},"postTurnSummary":{"status_category":"review_ready"}}"#;
        let (id, a) = parse_app_session(rec).unwrap();
        assert_eq!((id.as_str(), a.title.as_str(), a.folder.as_str(), a.starred, a.status.as_str(), a.last), ("abc", "Part 1", "C:/Users/me/Desktop/proj", true, "review_ready", 5000));
        assert_eq!(parse_app_session("{}"), None);
        let mut app = std::collections::HashMap::new();
        app.insert(id, a);
        app.insert("gone".to_string(), AppInfo { archived: true, ..Default::default() });
        let si = |id: &str, m: u64| SessionInfo { id: id.into(), title: "old".into(), cwd: "C:/scratch".into(), modified: m };
        let (list, starred) = overlay(vec![si("other", 9000), si("abc", 10), si("gone", 99), si("stale", 100)], &app, 9500);
        // the app's session first with the app's title and folder; the archived one is gone; the recent unknown one
        // after; the stale unknown one is not listed (the real sidebar does not show it)
        assert_eq!(list.iter().map(|s| (s.id.as_str(), s.title.as_str())).collect::<Vec<_>>(), [("abc", "Part 1"), ("other", "old")]);
        assert_eq!(list[0].cwd, "C:/Users/me/Desktop/proj");
        assert_eq!(starred, ["abc"]);
        assert_eq!(status_dot("review_ready"), Some(0x257DE0));
        assert_eq!(status_dot("blocked"), Some(0xF2B04D));
        assert_eq!(status_dot("completed"), None);
        // the newest folder wins; lines without one, or broken ones, are skipped
        let log = "{\"type\":\"user\",\"cwd\":\"C:/scratch\"}
{\"type\":\"assistant\"}
{\"cwd\":\"C:/proj/site\",\"type\":\"user\"}
not json \"cwd\"
";
        assert_eq!(last_cwd(log).as_deref(), Some("C:/proj/site"));
        assert_eq!(last_cwd("{\"type\":\"user\"}"), None);
        let s = |id: &str, title: &str, cwd: &str| SessionInfo { id: id.into(), title: title.into(), cwd: cwd.into(), modified: 0 };
        let all = [s("a", "Alpha", "C:/work/one"), s("b", "Beta", "C:/work/two"), s("c", "Gamma ray", "C:/work/one")];
        assert_eq!(grouped(&all, &[], ""), vec![("one".to_string(), vec![0, 2]), ("two".to_string(), vec![1])]);
        // a pinned session moves to the Pinned group at the top and leaves its folder
        assert_eq!(grouped(&all, &["c".to_string()], ""), vec![("Pinned".to_string(), vec![2]), ("one".to_string(), vec![0]), ("two".to_string(), vec![1])]);
        // the filter applies to pinned ones too; empty groups disappear
        assert_eq!(grouped(&all, &["c".to_string()], "BET"), vec![("two".to_string(), vec![1])]);
    }

    #[test]
    fn history_keeps_typed_prompts_only() {
        let (mut log, mut live) = (Vec::new(), None);
        apply(&json!({"type":"user","message":{"content":"fix the bug"}}), &mut log, &mut live, true);
        apply(&json!({"type":"user","message":{"content":"<command-name>/clear</command-name>"}}), &mut log, &mut live, true);
        apply(&json!({"type":"user","isMeta":true,"message":{"content":"meta"}}), &mut log, &mut live, true);
        assert_eq!(log.len(), 1);
        assert_eq!(log[0].kind, Kind::User);
    }
}

#[cfg(test)]
mod branch_tests {
    #[test]
    fn reads_branch_and_worktree() {
        let root = std::env::temp_dir().join(format!("sb-git-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("repo/.git")).unwrap();
        std::fs::create_dir_all(root.join("repo/src/deep")).unwrap();
        std::fs::write(root.join("repo/.git/HEAD"), "ref: refs/heads/feature/x\n").unwrap();
        assert_eq!(super::git_branch(root.join("repo/src/deep").to_str().unwrap()).as_deref(), Some("feature/x"));
        std::fs::create_dir_all(root.join("wt")).unwrap();
        std::fs::create_dir_all(root.join("gd")).unwrap();
        std::fs::write(root.join("gd/HEAD"), "0123456789abcdef\n").unwrap();
        std::fs::write(root.join("wt/.git"), format!("gitdir: {}\n", root.join("gd").display())).unwrap();
        assert_eq!(super::git_branch(root.join("wt").to_str().unwrap()).as_deref(), Some("0123456"));
        let _ = std::fs::remove_dir_all(&root);
    }
}

#[cfg(test)]
mod zoom_tests {
    #[test]
    fn zoom_steps() {
        assert_eq!(super::zoom_step(100, 0xBB), 110);
        assert_eq!(super::zoom_step(100, 0xBD), 90);
        assert_eq!(super::zoom_step(150, 0xBB), 175);
        assert_eq!(super::zoom_step(200, 0xBB), 200);
        assert_eq!(super::zoom_step(50, 0xBD), 50);
        assert_eq!(super::zoom_step(125, 0x30), 100);
    }
}

#[cfg(test)]
mod time_tests {
    #[test]
    fn reads_iso_times() {
        assert_eq!(super::local_time("garbage"), "");
        let t = super::local_time("2026-11-14T00:35:12.123Z");
        assert!(t.ends_with("AM") || t.ends_with("PM"), "{t}");
    }
}
