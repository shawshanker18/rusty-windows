//! Mistral Code: a native Rust window for Mistral Vibe (`shellbits --mistral [folder]`, or this
//! program renamed mistral-code.exe), built from the Claude Code window (claude.rs) and laid out
//! the same way: session sidebar grouped by folder, the centred conversation, the composer with the
//! model / thinking / mode pickers, the Environment and Context panel, docked Terminal, Changes,
//! Preview and Files panes.
//! It drives `vibe-acp` over the Agent Client Protocol (JSON-RPC on stdio): one Vibe process for the
//! window, streaming replies and thinking, steps, permission prompts and questions, stop, the session
//! list (open, fork, rename, delete), and the models, thinking levels and modes Vibe offers.

use std::cell::RefCell;
use std::ffi::c_void;
use std::io::{BufRead, Write};
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering::Relaxed};
use std::sync::Mutex;

use windows::core::{w, Interface, PCWSTR};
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
    let font = CreateFontW(-(15.0 * s) as i32, 0, 0, 0, 400, 0, 0, 0, DEFAULT_CHARSET, OUT_DEFAULT_PRECIS, CLIP_DEFAULT_PRECIS, ANTIALIASED_QUALITY, 0, w!("Segoe UI Variable Text"));
    let mono = CreateFontW(-(13.0 * s) as i32, 0, 0, 0, 400, 0, 0, 0, DEFAULT_CHARSET, OUT_DEFAULT_PRECIS, CLIP_DEFAULT_PRECIS, ANTIALIASED_QUALITY, 0, w!("Cascadia Mono"));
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
/// The widths the dividers were dragged to (f32 bits; 0 = the default), and the pane's share of the window.
static SIDE_PX: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
static RIGHT_PX: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
static PANE_FRAC: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
/// The divider being dragged (0 sidebar, 1 panel, 2 pane; -1 none).
static DRAG: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(-1);
/// The sidebar sliding in or out: (start, from width, to width).
static SIDE_ANIM: Mutex<Option<(std::time::Instant, f32, f32)>> = Mutex::new(None);

fn px_or(a: &std::sync::atomic::AtomicU32, d: f32) -> f32 {
    let v = f32::from_bits(a.load(Relaxed));
    if v > 0.0 { v } else { d }
}
fn side_full() -> f32 {
    px_or(&SIDE_PX, SIDE_W)
}
fn side() -> f32 {
    if let Some((t0, a, b)) = *SIDE_ANIM.lock().unwrap() {
        let k = t0.elapsed().as_secs_f32() / 0.2;
        if k < 1.0 {
            return a + (b - a) * pane_ease(k);
        }
    }
    if SIDE_HIDDEN.load(Relaxed) { 0.0 } else { side_full() }
}
fn right_w() -> f32 {
    px_or(&RIGHT_PX, 320.0)
}
fn pane_frac() -> f32 {
    px_or(&PANE_FRAC, 0.5)
}
/// Where a divider dragged to `x` (of a `cw` wide window) leaves its widths, kept within reason.
pub fn drag_to(k: i32, x: f32, cw: f32) -> f32 {
    match k {
        0 => x.clamp(200.0, 440.0),
        1 => (cw - x).clamp(260.0, 600.0),
        _ => ((cw - x) / cw).clamp(0.25, 0.8),
    }
}
fn save_layout() {
    let _ = std::fs::write(state_file("mistral-layout.txt"), format!("{} {} {}", side_full(), right_w(), pane_frac()));
}
fn load_layout() {
    let t = std::fs::read_to_string(state_file("mistral-layout.txt")).unwrap_or_default();
    let v: Vec<f32> = t.split_whitespace().filter_map(|x| x.parse().ok()).collect();
    if let [a, b, c] = v[..] {
        SIDE_PX.store(a.clamp(200.0, 440.0).to_bits(), Relaxed);
        RIGHT_PX.store(b.clamp(260.0, 600.0).to_bits(), Relaxed);
        PANE_FRAC.store(c.clamp(0.25, 0.8).to_bits(), Relaxed);
    }
}

/// Frames for an animation: the window repaints every 16 ms until `ms` from now.
static ANIM_UNTIL: Mutex<Option<std::time::Instant>> = Mutex::new(None);
const T_FRAME: usize = 0xF4A;
/// Seconds on a running clock, for motion that is smooth whatever the frame rate.
fn phase() -> f32 {
    static START: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
    START.get_or_init(std::time::Instant::now).elapsed().as_secs_f32() % 3600.0
}
fn animate(ms: u64) {
    let until = std::time::Instant::now() + std::time::Duration::from_millis(ms);
    let mut a = ANIM_UNTIL.lock().unwrap();
    if a.is_none_or(|t| t < until) {
        *a = Some(until);
    }
    unsafe {
        let h = HWND(WIN.load(Relaxed) as *mut c_void);
        if !h.is_invalid() {
            SetTimer(Some(h), T_FRAME, 16, None);
        }
    }
}
const COL: f32 = 900.0;
const COMPOSER_H: f32 = 112.0; // the message box: text on top, its controls in a row under it
const BOTTOM: f32 = 128.0; // the box and the space under it
const C_COMPOSER: u32 = 0x181818;
const C_MAIN: u32 = 0x0B0B0B;
const C_SIDE: u32 = 0x111111;
const C_LINE: u32 = 0x242424;
const C_TOPLINE: u32 = 0x282828;
const C_BUBBLE: u32 = 0x1A1A1A;
const C_SEL: u32 = 0x2C2C2C;
const C_HOVER: u32 = 0x1D1D1D;
const C_DIM: u32 = 0x9B9B9B;
const C_ACCENT: u32 = 0xFFFFFF;
const C_BLUE: u32 = 0xD0D0D0;


// ======================= model =======================

#[derive(Clone, Debug, PartialEq, Default)]
pub enum Kind {
    #[default]
    User,
    Assistant,
    Tool,
    ToolResult,
    Info,
    Permission, // waiting for your answer: a permission prompt or a question
}

#[derive(Clone, Debug, Default)]
pub struct Entry {
    pub kind: Kind,
    pub text: String,
    pub tool: String,        // Tool: the step's kind (execute, read, edit, search, ... or "Thinking"); Permission: "permission" / "question"
    pub request_id: String,  // Tool: its toolCallId; a message: its messageId; Permission: the request's JSON-RPC id, as JSON
    pub input: String,       // Tool: the file it touched; Permission: the request's params, as JSON
    pub images: Vec<String>, // User: pictures sent with the message (base64), shown as thumbnails
    pub picks: Vec<String>,  // Permission (question): answers chosen so far, one per question
    pub time: String,        // when it was written (ISO 8601, UTC), when known
    pub result: String,      // Tool: the start of what it returned
    pub failed: bool,        // Tool: it failed
    pub changes: (usize, usize), // Tool: lines an edit added and removed
    pub agent: String,       // Tool: the subagent a task step runs ("" for other steps)
    pub task: String,        // ...what it was asked to do
    pub status: String,      // Tool: pending / in_progress / completed / failed
    pub turns: u64,          // ...how many turns the subagent took
    pub child: String,       // ...its own session (where its steps are kept)
}

impl Entry {
    fn new(kind: Kind, text: impl Into<String>) -> Self {
        Entry { kind, text: shown_text(text.into()), time: now_iso(), ..Default::default() }
    }
}

#[derive(Clone, Debug, Default)]
pub struct SessionInfo {
    pub id: String,
    pub title: String,
    pub cwd: String,
    pub modified: u64,
}

#[derive(Clone)]
struct Settings {
    folder: String,
    session: Option<String>, // the open session; None: a new one starts with the next message
}

static LOG: Mutex<Vec<Entry>> = Mutex::new(Vec::new());
static SET: Mutex<Option<Settings>> = Mutex::new(None);
static SESSIONS: Mutex<Vec<SessionInfo>> = Mutex::new(Vec::new());
/// Vibe's options for the open session (its configOptions: mode, model, thinking). Kept on disk, so
/// the pickers show the last choices before a new session's first message.
static CONFIG: Mutex<serde_json::Value> = Mutex::new(serde_json::Value::Null);
/// Picks made before the session exists: sent right after Vibe starts it.
static PENDING_CFG: Mutex<Vec<(String, String)>> = Mutex::new(Vec::new());
/// Vibe's slash commands and skills for the open session: (name, what it does).
static COMMANDS: Mutex<Vec<(String, String)>> = Mutex::new(Vec::new());
static CONTEXT: Mutex<Option<f32>> = Mutex::new(None);
static CONTEXT_TOKENS: Mutex<Option<(f64, f64)>> = Mutex::new(None); // tokens in use, window size
static BUSY: AtomicBool = AtomicBool::new(false);
static BUSY_SINCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0); // tick count when the reply was asked for
/// The open session's history is being read from Vibe.
static LOADING: AtomicBool = AtomicBool::new(false);
/// Vibe does not trust the open session's folder (it ignores the folder's AGENTS.md, skills, config).
static UNTRUSTED: AtomicBool = AtomicBool::new(false);
/// MCP servers Vibe reported as failing to connect.
static MCP_FAILED: Mutex<Vec<String>> = Mutex::new(Vec::new());
/// Why Vibe is not available (not installed, crashed), shown in the empty conversation.
static VIBE_ERR: Mutex<Option<String>> = Mutex::new(None);

/// The status line under a reply being written: "Working... 12s", minutes once past a minute.
pub fn status_line(ms: u64) -> String {
    let s = ms / 1000;
    if s < 60 { format!("Working\u{2026} {s}s") } else { format!("Working\u{2026} {}m {}s", s / 60, s % 60) }
}
/// Characters streamed in the reply being written (text and thinking), for the status line's token count.
static STREAM_CHARS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
/// Vibe's plan for the session (its plan updates): (step, status).
static TODOS: Mutex<Vec<(String, String)>> = Mutex::new(Vec::new());
/// Messages typed with Ctrl+Enter while a reply was being written: sent, in order, once it ends.
static QUEUE: Mutex<Vec<String>> = Mutex::new(Vec::new());
/// What the open session has cost so far, as Vibe reports it (USD; 0 when the model is unpriced).
static COST: Mutex<f64> = Mutex::new(0.0);
/// A session list read in the background, waiting to be shown.
static SCANNED: Mutex<Option<Vec<SessionInfo>>> = Mutex::new(None);
/// Unsent text per session, kept while you look at other sessions.
static DRAFTS: Mutex<std::collections::BTreeMap<String, String>> = Mutex::new(std::collections::BTreeMap::new());

/// Height of the task card pinned above the message box: none once every task is done.
pub fn task_card_h(todos: &[(String, String)]) -> f32 {
    if todos.is_empty() || todos.iter().all(|t| t.1 == "completed") { 0.0 } else { 40.0 + todos.len().min(8) as f32 * 28.0 }
}

/// "Pro", "Free" ... from Vibe's account cache, when signed in.
static PLAN_LABEL: Mutex<Option<String>> = Mutex::new(None);

/// Vibe's own folder (~/.vibe, or VIBE_HOME).
fn vibe_home() -> std::path::PathBuf {
    std::env::var_os("VIBE_HOME").map(std::path::PathBuf::from).unwrap_or_else(|| std::path::PathBuf::from(std::env::var("USERPROFILE").unwrap_or_default()).join(".vibe"))
}

/// This window's own small files (pins, folds, window place), beside the other Rust apps'.
fn state_file(name: &str) -> std::path::PathBuf {
    let d = std::path::PathBuf::from(std::env::var("LOCALAPPDATA").unwrap_or_default()).join("shellbits");
    let _ = std::fs::create_dir_all(&d);
    d.join(name)
}

/// The plan name in Vibe's whoami cache (its newest entry), e.g. "Pro".
pub fn plan_from_cache(json: &str) -> Option<String> {
    let v: serde_json::Value = serde_json::from_str(json).ok()?;
    let newest = v.as_object()?.values().max_by(|a, b| a["stored_at_timestamp"].as_f64().unwrap_or(0.0).total_cmp(&b["stored_at_timestamp"].as_f64().unwrap_or(0.0)))?;
    newest["payload"]["plan_name"].as_str().filter(|s| !s.is_empty()).map(cap)
}

fn fetch_plan() {
    std::thread::spawn(|| {
        *PLAN_LABEL.lock().unwrap() = plan_from_cache(&std::fs::read_to_string(vibe_home().join("whoami_cache.json")).unwrap_or_default());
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
    SET.lock().unwrap().clone().unwrap_or_else(|| Settings { folder: std::env::var("USERPROFILE").unwrap_or_else(|_| "C:\\".into()), session: None })
}

fn set_settings(f: impl FnOnce(&mut Settings)) {
    let mut s = settings();
    f(&mut s);
    *SET.lock().unwrap() = Some(s);
}

fn notify() {
    unsafe {
        let _ = PostMessageW(Some(HWND(WIN.load(Relaxed) as *mut c_void)), WM_CC_DATA, WPARAM(0), LPARAM(0));
    }
}

/// Now, as ISO 8601 UTC ("2026-11-28T14:49:08Z"), for the time shown beside a message.
fn now_iso() -> String {
    let t = unsafe { windows::Win32::System::SystemInformation::GetSystemTime() };
    format!("{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z", t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond)
}

/// "2026-11-28T07:07:51.376000+00:00" -> seconds since 1970 (0 if it does not read).
pub fn iso_secs(iso: &str) -> u64 {
    let n = |a: usize, b: usize| iso.get(a..b).and_then(|x| x.parse::<i64>().ok());
    let (Some(y), Some(mo), Some(d), Some(h), Some(mi), Some(s)) = (n(0, 4), n(5, 7), n(8, 10), n(11, 13), n(14, 16), n(17, 19)) else { return 0 };
    // days since 1970-01-01 (Howard Hinnant's days_from_civil)
    let y2 = if mo <= 2 { y - 1 } else { y };
    let era = y2.div_euclid(400);
    let yoe = y2 - era * 400;
    let doy = (153 * (if mo > 2 { mo - 3 } else { mo + 9 }) + 2) / 5 + d - 1;
    let days = era * 146_097 + yoe * 365 + yoe / 4 - yoe / 100 + doy - 719_468;
    // an offset after the time ("+05:30", "-04:00"); "Z" or none is UTC
    let tail = iso.get(19..).unwrap_or("");
    let off = tail.rfind(['+', '-']).and_then(|k| {
        let t = &tail[k..];
        let sign = if t.starts_with('-') { -1 } else { 1 };
        Some(sign * (t.get(1..3)?.parse::<i64>().ok()? * 3600 + t.get(4..6)?.parse::<i64>().ok()? * 60))
    }).unwrap_or(0);
    (days * 86_400 + h * 3600 + mi * 60 + s - off).max(0) as u64
}

/// A session title as the sidebar shows it: Vibe titles new sessions with their first prompt, so the
/// first non-empty line, at most 80 characters.
pub fn clean_title(t: &str) -> String {
    let line = t.trim_start_matches('\u{feff}').lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or("");
    let s: String = line.chars().take(80).collect();
    if s.is_empty() { "New session".into() } else { s }
}

// ======================= Vibe's session options =======================

/// What two rows of an option list are compared by: the name's letters and digits ("GLM-5.3" and
/// "GLM 5.3" are one model), or the value when there is no name.
fn name_key(name: &str, value: &str) -> String {
    let k: String = name.chars().filter(|c| c.is_alphanumeric()).flat_map(char::to_lowercase).collect();
    if k.is_empty() { value.to_string() } else { k }
}

/// The other values Vibe lists under the same name as `value`: what to try when it refuses `value`
/// (it lists a catalog model's id that its own configuration then calls unknown).
pub fn same_named(cfg: &serde_json::Value, id: &str, value: &str) -> Vec<String> {
    let s = |v: &serde_json::Value| v.as_str().unwrap_or("").to_string();
    let all: Vec<(String, String)> = cfg.as_array().and_then(|a| a.iter().find(|o| o["id"] == id))
        .and_then(|o| o["options"].as_array()).into_iter().flatten().map(|x| (s(&x["value"]), s(&x["name"]))).collect();
    let Some(mine) = all.iter().find(|o| o.0 == value).map(|o| name_key(&o.1, &o.0)) else { return Vec::new() };
    all.into_iter().filter(|o| o.0 != value && name_key(&o.1, &o.0) == mine).map(|o| o.0).collect()
}

/// Loop is on: a reply that ends is followed by LOOP_SAYS, up to LOOP_CAP times in a row.
static LOOP: AtomicBool = AtomicBool::new(false);
static LOOP_ROUNDS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
/// What Loop sends. The last line is how the loop learns the task is finished.
pub const LOOP_SAYS: &str = "Carry on and keep working.\n\nWhen the whole task is finished and you have checked it, end your reply with this line on its own: TASK COMPLETE";
pub const LOOP_DONE: &str = "TASK COMPLETE";
/// Each round is a paid reply: the loop stops by itself after this many, and says so.
pub const LOOP_CAP: usize = 25;

#[derive(Debug, PartialEq)]
pub enum LoopStep { Off, Again, Done, Capped }

/// What Loop does when a reply ends. It goes again only after a reply that ended normally
/// (`end_turn`) without the finished line; a stop, an error or a limit turns it off.
pub fn loop_step(on: bool, stop_reason: Option<&str>, last_reply: &str, rounds: usize) -> LoopStep {
    if !on || stop_reason != Some("end_turn") {
        LoopStep::Off
    } else if last_reply.lines().any(|l| l.trim().trim_matches(|c: char| c == '*' || c == '`' || c == '.') == LOOP_DONE) {
        LoopStep::Done
    } else if rounds >= LOOP_CAP {
        LoopStep::Capped
    } else {
        LoopStep::Again
    }
}

/// The account as Vibe reports it (`_account/read`): (plan title, percent of the budget used when
/// there is one, reset day). Vibe gives a budget only while the model in use is one of Mistral's.
static ACCOUNT: Mutex<Option<(String, Option<f64>, String)>> = Mutex::new(None);

/// What `_account/read` answered, kept for the composer row and the Context panel. None when it
/// names neither a plan nor a budget (signed out).
pub fn account_of(r: &serde_json::Value) -> Option<(String, Option<f64>, String)> {
    let plan = r["plan"]["title"].as_str().unwrap_or("").to_string();
    let pct = r["budget"]["usagePercentage"].as_f64().map(|p| p.clamp(0.0, 100.0));
    (!plan.is_empty() || pct.is_some()).then(|| (plan, pct, reset_day(r["budget"]["resetAt"].as_str().unwrap_or(""))))
}

/// What the message box row says about money, most telling first: the budget when Vibe reports
/// one, else what this session has cost, else the plan. "" when none of them is known.
pub fn usage_chip(pct: Option<f64>, cost: f64, plan: &str) -> String {
    match pct {
        Some(p) => usage_label(p),
        None if cost >= 0.005 => format!("${cost:.2} this session"),
        None if !plan.is_empty() => format!("{plan} plan"),
        None => String::new(),
    }
}

/// "2027-01-01T00:00:00Z" as "1 Jan"; "" when it is not a date.
pub fn reset_day(iso: &str) -> String {
    const MONTHS: [&str; 12] = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];
    let mut parts = iso.get(..10).unwrap_or("").split('-');
    match (parts.next().and_then(|y| y.parse::<u32>().ok()), parts.next().and_then(|m| m.parse::<usize>().ok()), parts.next().and_then(|d| d.parse::<u32>().ok())) {
        (Some(_), Some(m @ 1..=12), Some(d @ 1..=31)) => format!("{d} {}", MONTHS[m - 1]),
        _ => String::new(),
    }
}

/// "82% used  \u{00B7}  18% left".
pub fn usage_label(pct: f64) -> String {
    let used = pct.round().clamp(0.0, 100.0);
    format!("{used:.0}% used  \u{00B7}  {:.0}% left", 100.0 - used)
}

/// Ask Vibe for the plan's budget, at most once a minute unless `now` (a click). In the background.
fn refresh_account(now: bool) {
    static LAST: Mutex<Option<std::time::Instant>> = Mutex::new(None);
    let Some(sid) = settings().session else { return };
    {
        let mut last = LAST.lock().unwrap();
        if !now && last.is_some_and(|t| t.elapsed().as_secs() < 60) {
            return;
        }
        *last = Some(std::time::Instant::now());
    }
    std::thread::spawn(move || {
        // an error (signed out, another account, no permission) leaves nothing on screen, not the old figure
        *ACCOUNT.lock().unwrap() = call("_account/read", serde_json::json!({ "sessionId": sid })).ok().and_then(|r| account_of(&r));
        notify();
    });
}

/// Whether something answers on the connector's port (None: no port is set up, or not asked yet).
/// Read while drawing, so it only reads a number; the port is asked on another thread, at most
/// every 3 s, and the window is drawn again when the answer changes.
fn work_ready() -> Option<bool> {
    use std::sync::atomic::AtomicU8;
    static STATE: AtomicU8 = AtomicU8::new(0); // 0 not known / no port, 1 answering, 2 not answering
    static ASKING: AtomicBool = AtomicBool::new(false);
    static ASKED: Mutex<Option<std::time::Instant>> = Mutex::new(None);
    let due = ASKED.lock().unwrap().is_none_or(|t| t.elapsed().as_secs() >= 3);
    if due && !ASKING.swap(true, Relaxed) {
        *ASKED.lock().unwrap() = Some(std::time::Instant::now());
        std::thread::spawn(|| {
            let port = work_config(&std::fs::read_to_string(vibe_home().join("mistral-code-work.txt")).unwrap_or_default()).2;
            let now = match port.map(listening_on) { None => 0, Some(true) => 1, Some(false) => 2 };
            if STATE.swap(now, Relaxed) != now {
                notify();
            }
            ASKING.store(false, Relaxed);
        });
    }
    match STATE.load(Relaxed) { 1 => Some(true), 2 => Some(false), _ => None }
}

fn listening_on(port: u16) -> bool {
    std::net::TcpStream::connect_timeout(&std::net::SocketAddr::from(([127, 0, 0, 1], port)), std::time::Duration::from_millis(200)).is_ok()
}

/// What `~/.vibe/mistral-code-work.txt` sets (key=value lines, all optional): `url` of Work,
/// `bridge` (a script that starts the connector Work acts on this PC through) and its `port`.
pub fn work_config(text: &str) -> (String, Option<String>, Option<u16>) {
    let get = |k: &str| text.lines().filter_map(|l| l.trim().split_once('=')).find(|(key, _)| key.trim() == k).map(|(_, v)| v.trim().to_string()).filter(|v| !v.is_empty());
    (get("url").unwrap_or_else(|| "https://chat.mistral.ai/chat".into()), get("bridge"), get("port").and_then(|p| p.parse().ok()))
}

/// The Work button: the page in `url` (Mistral Work unless the settings file says otherwise), in
/// the user's browser. Nothing typed in this window goes there. When the settings file names a
/// connector port and its start script, the script is opened if nothing answers on the port.
/// One run at a time; says what it is doing at once and what happened after, in the background.
fn work_toggle() {
    static BUSY_WORK: AtomicBool = AtomicBool::new(false);
    if BUSY_WORK.swap(true, Relaxed) {
        return; // a click while the last one is still starting the connector
    }
    let say = |t: String| {
        LOG.lock().unwrap().push(Entry::new(Kind::Info, t));
        notify();
    };
    std::thread::spawn(move || {
        let (url, bridge, port) = work_config(&std::fs::read_to_string(vibe_home().join("mistral-code-work.txt")).unwrap_or_default());
        let open = |target: &str| unsafe {
            windows::Win32::UI::Shell::ShellExecuteW(None, w!("open"), &windows::core::HSTRING::from(target), None, None, SW_SHOWNORMAL).0 as usize > 32
        };
        if safe_link(&url) && open(&url) {
            say(format!("Opened {url} in your browser. Messages typed here still go to Vibe Code."));
        } else {
            say(format!("Couldn't open {url}."));
        }
        match (port, bridge) {
            (Some(p), _) if listening_on(p) => say(format!("Something is answering on your connector's port ({p}), so it looks to be running.")),
            (Some(p), Some(script)) if std::path::Path::new(&script).is_file() => {
                say(format!("Nothing answers on port {p}. Starting your connector: {script}"));
                // opened as a file by Windows, not through a command line: nothing in its name is run
                let up = open(&script) && (0..60).any(|_| { std::thread::sleep(std::time::Duration::from_millis(250)); listening_on(p) });
                say(if up { format!("Your connector now answers on port {p}.") } else { format!("Still nothing on port {p} after 15 s: the connector did not start. Work can chat, but will not reach this PC.") });
            }
            (Some(p), Some(script)) => say(format!("Nothing answers on port {p}, and its start script is not a file: {script}. Work can chat, but will not reach this PC.")),
            (Some(p), None) => say(format!("Nothing answers on port {p} and no start script is set (bridge= in ~/.vibe/mistral-code-work.txt). Work can chat, but will not reach this PC.")),
            (None, _) => {} // no connector set up: nothing to check, nothing to claim
        }
        BUSY_WORK.store(false, Relaxed);
    });
}

/// Every model Mistral's catalog lists for this account, as (name, locked): from the newest entry of
/// Vibe's catalog cache. Vibe leaves a model the plan does not include ("requires": higher plan) out
/// of its choices; the picker still shows it, greyed, so it is plain why it cannot be picked.
pub fn catalog_models(cache_json: &str) -> Vec<(String, bool)> {
    let Ok(v) = serde_json::from_str::<serde_json::Value>(cache_json) else { return Vec::new() };
    let newest = v.as_object().into_iter().flatten().map(|(_, e)| e).max_by_key(|e| e["stored_at_timestamp"].as_u64().unwrap_or(0));
    newest.and_then(|e| e["payload"]["models"].as_array()).into_iter().flatten()
        .filter_map(|m| m["label"].as_str().map(|l| (l.to_string(), !m["requires"].is_null())))
        .collect()
}

/// The catalog's models that are locked and not already among Vibe's choices (by name).
pub fn locked_extra(catalog: &[(String, bool)], offered: &[(String, String, String)]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for (label, locked) in catalog {
        let key = name_key(label, "");
        if *locked && !offered.iter().any(|o| name_key(&o.1, &o.0) == key) && !out.iter().any(|x| name_key(x, "") == key) {
            out.push(label.clone());
        }
    }
    out
}

/// One of Vibe's session options (mode, model, thinking): (current value, [(value, name, description)]).
pub fn config_of(cfg: &serde_json::Value, id: &str) -> Option<(String, Vec<(String, String, String)>)> {
    let o = cfg.as_array()?.iter().find(|o| o["id"] == id)?;
    let s = |v: &serde_json::Value| v.as_str().unwrap_or("").to_string();
    let cur = s(&o["currentValue"]);
    // Vibe lists a model twice when both the local config and its catalog know it ("Mistral Large 4"
    // as mistral-large-4-0-3 and mistral-large-4-0, "GLM-5.3" and "GLM 5.3"): one row per name,
    // the current one if it is among them, else the catalog's (listed later).
    let key = name_key;
    let mut opts: Vec<(String, String, String)> = Vec::new();
    for x in o["options"].as_array().into_iter().flatten() {
        let opt = (s(&x["value"]), s(&x["name"]), s(&x["description"]));
        match opts.iter().position(|p| key(&p.1, &p.0) == key(&opt.1, &opt.0)) {
            Some(i) => if opts[i].0 != cur { opts[i] = opt },
            None => opts.push(opt),
        }
    }
    Some((cur, opts))
}

/// The name of an option's current choice ("Mistral Large 4"), or "" when Vibe has not said.
fn config_name(id: &str) -> String {
    config_of(&CONFIG.lock().unwrap(), id).and_then(|(cur, opts)| opts.into_iter().find(|o| o.0 == cur).map(|o| if o.1.is_empty() { o.0 } else { o.1 })).unwrap_or_default()
}

fn config_value(id: &str) -> String {
    config_of(&CONFIG.lock().unwrap(), id).map(|c| c.0).unwrap_or_default()
}

pub fn set_current(cfg: &mut serde_json::Value, id: &str, value: &str) {
    if let Some(o) = cfg.as_array_mut().and_then(|a| a.iter_mut().find(|o| o["id"] == id)) {
        o["currentValue"] = serde_json::Value::String(value.to_string());
    }
}

fn save_config() {
    let _ = std::fs::write(state_file("mistral-config.json"), CONFIG.lock().unwrap().to_string());
}

fn load_saved_config() {
    if let Some(v) = std::fs::read_to_string(state_file("mistral-config.json")).ok().and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok()).filter(|v| v.is_array()) {
        *CONFIG.lock().unwrap() = v;
    }
}

/// What session/new, session/load and set_config_option answer with: the options, and the folder's trust.
fn took_session(r: &serde_json::Value) {
    refresh_account(false);
    if r["configOptions"].is_array() {
        *CONFIG.lock().unwrap() = r["configOptions"].clone();
        save_config();
    }
    if let Some(t) = r["_meta"]["workspace_trust"]["status"].as_str() {
        UNTRUSTED.store(t == "untrusted", Relaxed);
    }
}

/// Set one of a session's options, trying the other ids Vibe lists under the same name when it
/// refuses the first (`via` is `call` or `request`). The first answer that is accepted, or the
/// first refusal.
fn set_option(via: fn(&str, serde_json::Value) -> Result<serde_json::Value, String>, sid: &str, id: &str, value: &str) -> Result<serde_json::Value, String> {
    let others = same_named(&CONFIG.lock().unwrap(), id, value);
    let set = |v: &str| via("session/set_config_option", serde_json::json!({ "sessionId": sid, "configId": id, "value": v }));
    let first = set(value);
    if first.is_ok() {
        return first;
    }
    others.iter().find_map(|o| set(o).ok()).map(Ok).unwrap_or(first)
}

/// A picker choice: sent to Vibe for the open session, or kept for the next session's start.
fn choose(id: &str, value: String) {
    let before = config_value(id);
    set_current(&mut CONFIG.lock().unwrap(), id, &value);
    save_config();
    if settings().session.is_none() {
        let mut p = PENDING_CFG.lock().unwrap();
        p.retain(|x| x.0 != id);
        p.push((id.to_string(), value));
        return;
    }
    let id = id.to_string();
    std::thread::spawn(move || {
        match ensure_session().and_then(|sid| set_option(call, &sid, &id, &value)) {
            Ok(r) => took_session(&r),
            Err(e) => {
                // nothing was accepted: show what Vibe is really using, not the row that was clicked -
                // unless a later choice has been made meanwhile, which is then the one to leave alone
                if config_value(&id) == value {
                    set_current(&mut CONFIG.lock().unwrap(), &id, &before);
                    save_config();
                }
                LOG.lock().unwrap().push(Entry::new(Kind::Info, format!("Couldn't change that setting: {e}")));
            }
        }
        notify();
    });
}

/// One short line for each of Vibe's modes (its own descriptions are long); "" for others.
pub fn mode_help(mode: &str) -> &'static str {
    match mode {
        "ask" => "Asks before every step",
        "accept-edits" => "Edits run, commands ask",
        "smart-approve" => "Safe steps run, risky ones ask",
        "auto-approve" => "Everything runs, nothing asks",
        "planner" => "Read-only: plans first",
        _ => "",
    }
}

/// The mode after `cur` in Shift+Tab's cycle (every mode but Auto Approve, which runs anything).
pub fn next_mode(modes: &[String], cur: &str) -> Option<String> {
    let list: Vec<&String> = modes.iter().filter(|m| m.as_str() != "auto-approve").collect();
    let k = list.iter().position(|m| m.as_str() == cur).map_or(0, |k| (k + 1) % list.len().max(1));
    list.get(k).map(|m| m.to_string())
}

fn cycle_mode() {
    let Some((cur, opts)) = config_of(&CONFIG.lock().unwrap(), "mode") else { return };
    if let Some(m) = next_mode(&opts.into_iter().map(|o| o.0).collect::<Vec<_>>(), &cur) {
        choose("mode", m);
    }
}

// ======================= vibe-acp: the Agent Client Protocol over stdio =======================

struct Acp {
    stdin: std::process::ChildStdin,
    child: std::process::Child,
    job: isize, // a Job object holding Vibe and everything it starts: closed with this window, they all end
    next: u64,
    pending: std::collections::HashMap<u64, std::sync::mpsc::Sender<Result<serde_json::Value, String>>>,
}
static ACP: Mutex<Option<Acp>> = Mutex::new(None);
/// Sessions the running Vibe process has opened (it must load one before it can prompt it).
static LOADED: Mutex<Vec<String>> = Mutex::new(Vec::new());
/// Sessions whose history session/load is replaying into the conversation right now.
static REPLAYING: Mutex<Vec<String>> = Mutex::new(Vec::new());
/// Sessions being opened again without showing their history (Vibe was restarted under them).
static SILENT: Mutex<Vec<String>> = Mutex::new(Vec::new());
/// A new session is being started: its first updates come before its id does.
static CREATING: AtomicBool = AtomicBool::new(false);
/// Vibe is being stopped on purpose (no "Vibe stopped" message).
static STOPPING: AtomicBool = AtomicBool::new(false);
/// The end of what Vibe wrote to stderr, for error messages.
static STDERR: Mutex<String> = Mutex::new(String::new());
/// Vibe's version, as it introduced itself.
static VIBE_VERSION: Mutex<String> = Mutex::new(String::new());

fn vibe_acp_exe() -> String {
    let local = format!("{}\\.local\\bin\\vibe-acp.exe", std::env::var("USERPROFILE").unwrap_or_default());
    if std::path::Path::new(&local).exists() { local } else { "vibe-acp".into() }
}

/// A Job object that ends `child` and everything it starts when this process ends (crash included).
unsafe fn kill_with_us(child: &std::process::Child) -> isize {
    use std::os::windows::io::AsRawHandle;
    use windows::Win32::System::JobObjects::*;
    let Ok(job) = CreateJobObjectW(None, PCWSTR::null()) else { return 0 };
    let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
    info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
    let _ = SetInformationJobObject(job, JobObjectExtendedLimitInformation, &info as *const _ as *const c_void, size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32);
    let _ = AssignProcessToJobObject(job, HANDLE(child.as_raw_handle()));
    job.0 as isize
}

/// Start vibe-acp and introduce ourselves, unless it is running.
fn ensure_acp() -> Result<(), String> {
    static START: Mutex<()> = Mutex::new(());
    let _one = START.lock().unwrap();
    if ACP.lock().unwrap().as_mut().is_some_and(|a| a.child.try_wait().ok().flatten().is_none()) {
        return Ok(());
    }
    use std::os::windows::process::CommandExt;
    let spawned = std::process::Command::new(vibe_acp_exe())
        .current_dir(std::env::var("USERPROFILE").unwrap_or_else(|_| "C:\\".into()))
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .creation_flags(0x0800_0000)
        .spawn();
    let mut child = match spawned {
        Ok(c) => c,
        Err(_) => {
            let msg = "Mistral Vibe was not found on this PC. Install it with \"uv tool install mistral-vibe\", sign in with \"vibe --setup\", then send your message again.".to_string();
            *VIBE_ERR.lock().unwrap() = Some(msg.clone());
            notify();
            return Err(msg);
        }
    };
    let job = unsafe { kill_with_us(&child) };
    let out = child.stdout.take().unwrap();
    let err = child.stderr.take().unwrap();
    let stdin = child.stdin.take().unwrap();
    STOPPING.store(false, Relaxed);
    STDERR.lock().unwrap().clear();
    LOADED.lock().unwrap().clear();
    *ACP.lock().unwrap() = Some(Acp { stdin, child, job, next: 0, pending: Default::default() });
    std::thread::spawn(move || {
        let mut r = std::io::BufReader::new(err);
        let mut line = String::new();
        while r.read_line(&mut line).is_ok_and(|n| n > 0) {
            let mut s = STDERR.lock().unwrap();
            s.push_str(&line);
            if s.len() > 4000 {
                let cut = s.len() - 4000;
                let cut = (cut..s.len()).find(|&i| s.is_char_boundary(i)).unwrap_or(s.len());
                s.drain(..cut);
            }
            line.clear();
        }
    });
    std::thread::spawn(move || {
        for line in std::io::BufReader::new(out).lines().map_while(Result::ok) {
            on_line(&line);
        }
        // Vibe exited: every request still waiting fails, and the sessions must be opened again
        let gone = ACP.lock().unwrap().take();
        drop(gone);
        LOADED.lock().unwrap().clear();
        if !STOPPING.load(Relaxed) {
            let tail = STDERR.lock().unwrap().lines().rev().find(|l| !l.trim().is_empty()).unwrap_or("").trim().to_string();
            *VIBE_ERR.lock().unwrap() = Some(if tail.is_empty() { "Vibe stopped. Send a message to start it again.".into() } else { format!("Vibe stopped: {tail}") });
        }
        notify();
    });
    let init = request("initialize", serde_json::json!({
        "protocolVersion": 1,
        "clientCapabilities": { "fs": { "readTextFile": false, "writeTextFile": false }, "terminal": false, "elicitation": { "form": {} }, "_meta": { "connectors-connect": true } },
        "clientInfo": { "name": "mistral-code-rs", "title": "Mistral Code", "version": env!("CARGO_PKG_VERSION") },
    }));
    match init {
        Ok(r) => {
            *VIBE_ERR.lock().unwrap() = None;
            *VIBE_VERSION.lock().unwrap() = r["agentInfo"]["version"].as_str().unwrap_or("").to_string();
            Ok(())
        }
        Err(e) => {
            stop_acp();
            Err(e)
        }
    }
}

fn stop_acp() {
    STOPPING.store(true, Relaxed);
    if let Some(mut a) = ACP.lock().unwrap().take() {
        let _ = a.child.kill();
        if a.job != 0 {
            unsafe {
                let _ = windows::Win32::System::JobObjects::TerminateJobObject(HANDLE(a.job as *mut c_void), 1);
                let _ = CloseHandle(HANDLE(a.job as *mut c_void));
            }
        }
    }
    LOADED.lock().unwrap().clear();
}

/// Restart Vibe (picks up config, skills and MCP changes). A reply being written is stopped.
fn restart_vibe() {
    std::thread::spawn(|| {
        stop_acp();
        BUSY.store(false, Relaxed);
        MCP_FAILED.lock().unwrap().clear();
        *MCP_LIVE.lock().unwrap() = None;
        let r = ensure_acp();
        if let Some(id) = settings().session {
            let _ = load_session(&id, &settings().folder, false);
        }
        LOG.lock().unwrap().push(Entry::new(Kind::Info, match r { Ok(_) => "Vibe restarted.".to_string(), Err(e) => e }));
        refresh_sessions();
        notify();
    });
}

/// Send a request and wait for its answer. Never call it on the window's thread.
fn request(method: &str, params: serde_json::Value) -> Result<serde_json::Value, String> {
    let rx = {
        let mut g = ACP.lock().unwrap();
        let a = g.as_mut().ok_or("Vibe is not running")?;
        a.next += 1;
        let id = a.next;
        let (tx, rx) = std::sync::mpsc::channel();
        a.pending.insert(id, tx);
        let line = serde_json::json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params });
        if writeln!(a.stdin, "{line}").and_then(|_| a.stdin.flush()).is_err() {
            a.pending.remove(&id);
            return Err("Lost the connection to Vibe".into());
        }
        rx
    };
    rx.recv().unwrap_or_else(|_| {
        let tail = STDERR.lock().unwrap().lines().rev().find(|l| !l.trim().is_empty()).unwrap_or("").trim().to_string();
        Err(if tail.is_empty() { "Vibe stopped".into() } else { format!("Vibe stopped: {tail}") })
    })
}

/// `request`, starting Vibe first when needed.
fn call(method: &str, params: serde_json::Value) -> Result<serde_json::Value, String> {
    ensure_acp()?;
    request(method, params)
}

fn send_raw(v: serde_json::Value) {
    if let Some(a) = ACP.lock().unwrap().as_mut() {
        let _ = writeln!(a.stdin, "{v}").and_then(|_| a.stdin.flush());
    }
}

fn respond(id: &serde_json::Value, result: serde_json::Value) {
    send_raw(serde_json::json!({ "jsonrpc": "2.0", "id": id, "result": result }));
}

/// One line from Vibe: an answer to a request, a request to us (permission, question), or an update.
fn on_line(line: &str) {
    let Ok(m) = serde_json::from_str::<serde_json::Value>(line) else { return };
    let method = m["method"].as_str();
    match (m.get("id").filter(|i| !i.is_null()), method) {
        (Some(id), None) => {
            let tx = id.as_u64().and_then(|id| ACP.lock().unwrap().as_mut().and_then(|a| a.pending.remove(&id)));
            if let Some(tx) = tx {
                let r = match m.get("error").filter(|e| !e.is_null()) {
                    Some(e) => Err(e["message"].as_str().unwrap_or("Vibe returned an error").to_string()),
                    None => Ok(m["result"].clone()),
                };
                let _ = tx.send(r);
            }
        }
        (Some(id), Some(method @ ("session/request_permission" | "elicitation/create"))) => ask(id, method, &m["params"]),
        (Some(id), Some(_)) => send_raw(serde_json::json!({ "jsonrpc": "2.0", "id": id, "error": { "code": -32601, "message": "Not supported by Mistral Code" } })),
        (None, Some("session/update")) => on_update(&m["params"]),
        _ => {}
    }
}

fn on_update(p: &serde_json::Value) {
    let sid = p["sessionId"].as_str().unwrap_or("");
    let u = &p["update"];
    let kind = u["sessionUpdate"].as_str().unwrap_or("");
    if kind == "session_info_update" {
        // any session may be renamed (Vibe titles a new one after its first prompt)
        if let Some(t) = u["title"].as_str() {
            if let Some(s) = SESSIONS.lock().unwrap().iter_mut().find(|s| s.id == sid) {
                s.title = clean_title(t);
            }
        }
        notify();
        return;
    }
    let cur = settings().session;
    if !(cur.as_deref() == Some(sid) || (cur.is_none() && CREATING.load(Relaxed))) {
        return; // a session that is not open here
    }
    let history = matches!(kind, "user_message_chunk" | "agent_message_chunk" | "agent_thought_chunk" | "tool_call" | "tool_call_update" | "plan");
    if history && SILENT.lock().unwrap().iter().any(|s| s == sid) {
        return;
    }
    let replay = REPLAYING.lock().unwrap().iter().any(|s| s == sid);
    if replay && history {
        // history goes to the side and is shown complete (the cached copy stays up meanwhile)
        apply_update(u, &mut REPLAY_BUF.lock().unwrap(), true);
    } else if apply_update(u, &mut LOG.lock().unwrap(), replay) {
        notify();
    }
}

/// Apply one of Vibe's session updates to the conversation. `replay`: the session's history being
/// read back (your own messages are shown from it; live, they are already in the conversation).
pub fn apply_update(u: &serde_json::Value, log: &mut Vec<Entry>, replay: bool) -> bool {
    let text_of = |c: &serde_json::Value| c["text"].as_str().unwrap_or("").to_string();
    match u["sessionUpdate"].as_str().unwrap_or("") {
        "user_message_chunk" => {
            if !replay {
                // what you just sent comes back with its id: kept, so Rewind can find the message
                if let Some(e) = log.iter_mut().rev().find(|e| e.kind == Kind::User) {
                    if e.request_id.is_empty() {
                        e.request_id = u["messageId"].as_str().unwrap_or("").to_string();
                    }
                }
                return false;
            }
            let id = u["messageId"].as_str().unwrap_or("");
            let c = &u["content"];
            if !log.last().is_some_and(|e| e.kind == Kind::User && !id.is_empty() && e.request_id == id) {
                let mut e = Entry::new(Kind::User, "");
                e.request_id = id.to_string();
                e.time.clear();
                log.push(e);
            }
            let e = log.last_mut().unwrap();
            match c["type"].as_str() {
                Some("image") => e.images.push(c["data"].as_str().unwrap_or("").to_string()),
                Some("text") => e.text.push_str(&text_of(c)),
                _ => {}
            }
            true
        }
        k @ ("agent_message_chunk" | "agent_thought_chunk") => {
            let thought = k == "agent_thought_chunk";
            let t = text_of(&u["content"]);
            // Vibe tells about MCP servers that failed to start as a message: a note, not a reply
            if !thought && t.starts_with("MCP server '") && t.contains("failed to connect") {
                let name = t["MCP server '".len()..].split('\'').next().unwrap_or("").to_string();
                let mut f = MCP_FAILED.lock().unwrap();
                if !f.contains(&name) {
                    f.push(name);
                }
                return false;
            }
            if !replay {
                STREAM_CHARS.fetch_add(t.len(), Relaxed);
            }
            let id = u["messageId"].as_str().unwrap_or("");
            let mine = |e: &Entry| e.request_id == id && if thought { e.kind == Kind::Tool && e.tool == "Thinking" } else { e.kind == Kind::Assistant };
            // a message keeps growing where it started, even when a note came in between (text that
            // arrives just after Stop); without an id, only the last entry continues
            let at = if id.is_empty() { log.last().filter(|e| mine(e)).map(|_| log.len() - 1) } else { log.iter().rposition(mine) };
            if let Some(i) = at {
                log[i].text.push_str(&t);
            } else {
                let mut e = if thought { Entry { tool: "Thinking".into(), ..Entry::new(Kind::Tool, t) } } else { Entry::new(Kind::Assistant, t) };
                e.request_id = id.to_string();
                if replay {
                    e.time.clear();
                }
                log.push(e);
            }
            true
        }
        "tool_call" | "tool_call_update" => {
            let id = u["toolCallId"].as_str().unwrap_or("");
            let i = match log.iter().rposition(|e| e.kind == Kind::Tool && e.request_id == id) {
                Some(i) => i,
                None => {
                    let mut e = Entry::new(Kind::Tool, "");
                    e.request_id = id.to_string();
                    log.push(e);
                    log.len() - 1
                }
            };
            step_update(&mut log[i], u);
            true
        }
        "plan" => {
            *TODOS.lock().unwrap() = u["entries"].as_array().into_iter().flatten().map(|t| (t["content"].as_str().unwrap_or("").to_string(), t["status"].as_str().unwrap_or("pending").to_string())).collect();
            true
        }
        "usage_update" => {
            let (used, size) = (u["used"].as_f64().unwrap_or(0.0), u["size"].as_f64().unwrap_or(0.0));
            if size > 0.0 && used > 0.0 {
                *CONTEXT.lock().unwrap() = Some((used / size * 100.0).min(100.0) as f32);
                *CONTEXT_TOKENS.lock().unwrap() = Some((used, size));
            }
            if u["cost"]["currency"] == "USD" {
                *COST.lock().unwrap() = u["cost"]["amount"].as_f64().unwrap_or(0.0);
            }
            true
        }
        "available_commands_update" => {
            *COMMANDS.lock().unwrap() = u["availableCommands"].as_array().into_iter().flatten()
                .map(|c| (c["name"].as_str().unwrap_or("").to_string(), c["description"].as_str().unwrap_or("").lines().next().unwrap_or("").to_string()))
                .filter(|c| !c.0.is_empty()).collect();
            false
        }
        "current_mode_update" => {
            if let Some(m) = u["currentModeId"].as_str() {
                set_current(&mut CONFIG.lock().unwrap(), "mode", m);
            }
            true
        }
        "config_option_update" => {
            if u["configOptions"].is_array() {
                *CONFIG.lock().unwrap() = u["configOptions"].clone();
            }
            true
        }
        _ => false,
    }
}

/// The first `n` lines of `t`, and how many more there are.
pub fn first_lines(t: &str, n: usize) -> String {
    let lines: Vec<&str> = t.trim_end().lines().collect();
    let mut s = lines.iter().take(n).map(|l| l.chars().take(200).collect::<String>()).collect::<Vec<_>>().join("\n");
    if lines.len() > n {
        s.push_str(&format!("\n\u{2026} {} more lines", lines.len() - n));
    }
    s
}

/// An edit as it shows under its step: up to 4 removed lines, then up to 4 added ones.
pub fn diff_preview(old: &str, new: &str) -> String {
    let take = |t: &str, mark: &str| t.lines().take(4).map(|l| format!("{mark}{}", l.chars().take(160).collect::<String>())).collect::<Vec<_>>();
    let mut v = take(old, "- ");
    v.extend(take(new, "+ "));
    let more = old.lines().count().saturating_sub(4) + new.lines().count().saturating_sub(4);
    if more > 0 {
        v.push(format!("  \u{2026} {more} more lines"));
    }
    v.join("\n")
}

/// One step's update from Vibe (tool_call / tool_call_update) applied to its entry: its kind, title,
/// the file it touched, an edit's lines, what it returned, and whether it failed.
pub fn step_update(e: &mut Entry, u: &serde_json::Value) {
    if let Some(k) = u["kind"].as_str() {
        e.tool = k.to_string();
    }
    if e.tool.is_empty() {
        e.tool = "other".into();
    }
    if let Some(s) = u["status"].as_str() {
        e.failed = s == "failed";
    }
    if let Some(p) = u["locations"][0]["path"].as_str() {
        e.input = p.to_string();
    }
    let mut detail = None;
    let mut result: Vec<String> = Vec::new();
    for c in u["content"].as_array().into_iter().flatten() {
        match c["type"].as_str() {
            Some("diff") => {
                let (old, new) = (c["oldText"].as_str().unwrap_or(""), c["newText"].as_str().unwrap_or(""));
                if e.input.is_empty() {
                    e.input = c["path"].as_str().unwrap_or("").to_string();
                }
                e.changes = line_delta(old, new);
                detail = Some(diff_preview(old, new));
            }
            Some("content") => {
                if let Some(t) = c["content"]["text"].as_str() {
                    result.push(t.to_string());
                }
            }
            _ => {}
        }
    }
    if result.is_empty() {
        for k in ["stdout", "stderr", "output"] {
            if let Some(t) = u["rawOutput"][k].as_str().filter(|t| !t.trim().is_empty()) {
                result.push(t.to_string());
            }
        }
    }
    if !result.is_empty() {
        e.result = first_lines(&result.join("\n"), 4);
    }
    // a subagent's run: its name, task, turns and whole answer
    if let Some(s) = u["status"].as_str() {
        e.status = s.to_string();
    }
    let m = &u["_meta"];
    if let Some(a) = m["agent"].as_str() {
        e.agent = a.to_string();
    }
    if let Some(t) = m["task"].as_str() {
        e.task = t.to_string();
    }
    if let Some(n) = m["turn_count"].as_u64() {
        e.turns = n;
    }
    if let Some(c) = m["child_session_id"].as_str() {
        e.child = c.to_string();
    }
    if let Some(r) = m["response"].as_str().filter(|r| !r.trim().is_empty()) {
        e.result = shown_text(r.to_string());
    }
    let head = u["title"].as_str().map(|t| t.lines().next().unwrap_or("").chars().take(200).collect::<String>()).unwrap_or_else(|| e.text.lines().next().unwrap_or("").to_string());
    let rest = detail.unwrap_or_else(|| e.text.split_once('\n').map(|x| x.1.to_string()).unwrap_or_default());
    e.text = if rest.is_empty() { head } else { format!("{head}\n{rest}") };
    if e.text.is_empty() {
        e.text = e.tool.clone();
    }
}

/// Vibe asks something: a permission for a step, or a question (an elicitation form). It waits in the
/// conversation as a card until answered.
fn ask(id: &serde_json::Value, method: &str, p: &serde_json::Value) {
    let question = method != "session/request_permission";
    let sid = p["sessionId"].as_str().or(p["mode"]["sessionId"].as_str()).unwrap_or("");
    if !sid.is_empty() && settings().session.as_deref() != Some(sid) {
        // a session that is not open here cannot be answered from here
        respond(id, if question { serde_json::json!({ "action": "cancel" }) } else { serde_json::json!({ "outcome": { "outcome": "cancelled" } }) });
        return;
    }
    let mut log = LOG.lock().unwrap();
    let text = if question {
        String::new() // the card's text comes from elicit_card
    } else {
        let tid = p["toolCall"]["toolCallId"].as_str().unwrap_or("");
        let step = log.iter().rev().find(|e| e.kind == Kind::Tool && e.request_id == tid).map(|e| e.text.clone())
            .or_else(|| p["toolCall"]["title"].as_str().map(String::from)).unwrap_or_default();
        format!("Allow this step?\n{step}")
    };
    let mut e = Entry::new(Kind::Permission, text);
    e.tool = (if question { "question" } else { "permission" }).into();
    e.request_id = id.to_string();
    e.input = p.to_string();
    log.push(e);
    drop(log);
    attention("Mistral is waiting for your answer.");
    notify();
}

/// The question still to answer on a question card: (its text, option labels). None once all are answered.
pub fn elicit_card(p: &serde_json::Value, picks: &[String]) -> Option<(String, Vec<String>)> {
    let schema = if p["mode"].is_object() && p["mode"]["requestedSchema"].is_object() { &p["mode"]["requestedSchema"] } else { &p["requestedSchema"] };
    let props: Vec<(&String, &serde_json::Value)> = schema["properties"].as_object()?.iter().collect();
    let (key, q) = props.get(picks.len())?;
    let opts = if q["type"] == "array" { q["items"]["anyOf"].as_array().or(q["items"]["oneOf"].as_array()) } else { q["oneOf"].as_array().or(q["anyOf"].as_array()) };
    let labels = opts.into_iter().flatten().map(|o| o["title"].as_str().or(o["const"].as_str()).unwrap_or("").to_string()).collect();
    let mut text = String::new();
    if let Some(m) = p["message"].as_str().filter(|m| !m.is_empty() && *m != "User input required") {
        text.push_str(m);
        text.push_str("\n\n");
    }
    if props.len() > 1 {
        text.push_str(&format!("Question {} of {}\n", picks.len() + 1, props.len()));
    }
    if let Some(t) = q["title"].as_str() {
        text.push_str(t);
        text.push('\n');
    }
    text.push_str(q["description"].as_str().unwrap_or(key));
    Some((text, labels))
}

/// The form's answer once every question has a pick: each option's value (its `const`), or what you typed.
pub fn elicit_answer(p: &serde_json::Value, picks: &[String]) -> serde_json::Value {
    let schema = if p["mode"].is_object() && p["mode"]["requestedSchema"].is_object() { &p["mode"]["requestedSchema"] } else { &p["requestedSchema"] };
    let mut content = serde_json::Map::new();
    for ((key, q), pick) in schema["properties"].as_object().into_iter().flatten().zip(picks) {
        let multi = q["type"] == "array";
        let opts = if multi { q["items"]["anyOf"].as_array().or(q["items"]["oneOf"].as_array()) } else { q["oneOf"].as_array().or(q["anyOf"].as_array()) };
        let value = opts.into_iter().flatten().find(|o| o["title"].as_str().or(o["const"].as_str()) == Some(pick.as_str())).map(|o| o["const"].clone()).unwrap_or_else(|| serde_json::Value::String(pick.clone()));
        content.insert(key.clone(), if multi { serde_json::Value::Array(vec![value]) } else { value });
    }
    serde_json::json!({ "action": "accept", "content": content })
}

// ======================= sessions =======================

/// The session list as kept between runs (shown at once on the next start, then refreshed from Vibe).
pub fn sessions_json(list: &[SessionInfo]) -> serde_json::Value {
    serde_json::json!({ "sessions": list.iter().map(|s| serde_json::json!({ "sessionId": s.id, "title": s.title, "cwd": s.cwd, "updated": s.modified })).collect::<Vec<_>>() })
}

pub fn sessions_from_json(v: &serde_json::Value) -> Vec<SessionInfo> {
    v["sessions"].as_array().into_iter().flatten().filter_map(|s| Some(SessionInfo {
        id: s["sessionId"].as_str()?.to_string(),
        title: s["title"].as_str().unwrap_or("").to_string(),
        cwd: s["cwd"].as_str().unwrap_or("").to_string(),
        modified: s["updated"].as_u64().unwrap_or(0),
    })).collect()
}

/// session/list's answer -> the sidebar's sessions.
pub fn sessions_of(r: &serde_json::Value) -> Vec<SessionInfo> {
    r["sessions"].as_array().into_iter().flatten().filter_map(|s| Some(SessionInfo {
        id: s["sessionId"].as_str()?.to_string(),
        title: clean_title(s["title"].as_str().unwrap_or("")),
        cwd: s["cwd"].as_str().unwrap_or("").to_string(),
        modified: iso_secs(s["updatedAt"].as_str().unwrap_or("")),
    })).collect()
}

fn list_sessions() -> Result<Vec<SessionInfo>, String> {
    let mut out = Vec::new();
    let mut cursor: Option<String> = None;
    for _ in 0..50 {
        let r = call("session/list", match &cursor { Some(c) => serde_json::json!({ "cursor": c }), None => serde_json::json!({}) })?;
        out.extend(sessions_of(&r));
        match r["nextCursor"].as_str() {
            Some(c) if !c.is_empty() => cursor = Some(c.to_string()),
            _ => break,
        }
    }
    out.sort_by(|a, b| b.modified.cmp(&a.modified));
    Ok(out)
}

/// Read the session list in the background; the window shows it when it arrives. The open session
/// stays listed even before Vibe lists it (Vibe lists a session once it has a message).
fn refresh_sessions() {
    static RUNNING: AtomicBool = AtomicBool::new(false);
    if RUNNING.swap(true, Relaxed) {
        return;
    }
    std::thread::spawn(|| {
        if let Ok(mut list) = list_sessions() {
            let s = settings();
            if let Some(id) = s.session.filter(|id| !list.iter().any(|x| &x.id == id)) {
                let title = SESSIONS.lock().unwrap().iter().find(|x| x.id == id).map(|x| x.title.clone()).unwrap_or_else(|| "New session".into());
                let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
                list.insert(0, SessionInfo { id, title, cwd: s.folder, modified: now });
            }
            *SCANNED.lock().unwrap() = Some(list);
            notify();
        }
        RUNNING.store(false, Relaxed);
    });
}

/// Open a session in Vibe: `show` replays its history into the conversation, otherwise it is only
/// made ready for the next message (after Vibe restarted).
fn load_session(id: &str, folder: &str, show: bool) -> Result<(), String> {
    ensure_acp()?;
    let list = if show { &REPLAYING } else { &SILENT };
    if show {
        REPLAY_BUF.lock().unwrap().clear();
    }
    list.lock().unwrap().push(id.to_string());
    let r = request("session/load", serde_json::json!({ "sessionId": id, "cwd": folder, "mcpServers": [] }));
    list.lock().unwrap().retain(|x| x != id);
    if show && settings().session.as_deref() == Some(id) {
        let got = std::mem::take(&mut *REPLAY_BUF.lock().unwrap());
        if r.is_ok() {
            *LOG.lock().unwrap() = got;
            save_cache();
        }
        notify();
    }
    let r = r?;
    LOADED.lock().unwrap().push(id.to_string());
    if settings().session.as_deref() == Some(id) {
        took_session(&r);
    }
    Ok(())
}

/// A session Vibe has open (fork and delete need that), opened quietly when it is not.
fn ready(id: &str, cwd: &str) -> Result<(), String> {
    ensure_acp()?;
    if LOADED.lock().unwrap().iter().any(|x| x == id) {
        return Ok(());
    }
    load_session(id, cwd, false)
}

/// The open session, ready for a message: started now if new, opened again if Vibe restarted.
fn ensure_session() -> Result<String, String> {
    ensure_acp()?;
    let s = settings();
    match s.session {
        Some(id) if LOADED.lock().unwrap().contains(&id) => Ok(id),
        Some(id) => load_session(&id, &s.folder, false).map(|_| id),
        None => {
            // what the pickers show is what the new session gets
            let shown: Vec<(String, String)> = ["model", "thinking", "mode"].iter().map(|id| (id.to_string(), config_value(id))).filter(|x| !x.1.is_empty()).collect();
            CREATING.store(true, Relaxed);
            let r = request("session/new", serde_json::json!({ "cwd": s.folder, "mcpServers": [] }));
            CREATING.store(false, Relaxed);
            let r = r?;
            let id = r["sessionId"].as_str().ok_or("Vibe did not start a session")?.to_string();
            set_settings(|x| x.session = Some(id.clone()));
            LOADED.lock().unwrap().push(id.clone());
            took_session(&r);
            let mut want = std::mem::take(&mut *PENDING_CFG.lock().unwrap());
            for (cid, v) in shown {
                if config_value(&cid) != v && !want.iter().any(|w| w.0 == cid) {
                    want.push((cid, v));
                }
            }
            for (cid, v) in want {
                match set_option(request, &id, &cid, &v) {
                    Ok(r) => took_session(&r),
                    Err(e) => LOG.lock().unwrap().push(Entry::new(Kind::Info, format!("Couldn't set {cid} to {v}: {e}"))),
                }
            }
            // listed at once, above the others
            let mut list = SESSIONS.lock().unwrap().clone();
            let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
            list.insert(0, SessionInfo { id: id.clone(), title: "New session".into(), cwd: s.folder.clone(), modified: now });
            *SCANNED.lock().unwrap() = Some(list);
            remember_folder(&s.folder);
            notify();
            Ok(id)
        }
    }
}

/// Why a session did not open, in words a person can act on. Vibe refuses a session whose saved
/// state has a field its version does not know: that is another Vibe (the desktop app's, usually)
/// having saved it since, not a damaged session.
pub fn open_error(e: &str, vibe: &str) -> String {
    if e.contains("invalid session checkpoint") && e.contains("unknown field") {
        let v = if vibe.is_empty() { String::new() } else { format!(" {vibe}") };
        return format!("Vibe{v} can't read this session's saved state: it has a field this version does not know. That usually means another Vibe (the desktop app's, most often a newer one) saved it since. The session's files are untouched. Updating the command-line Vibe to that version (uv tool install --reinstall --force mistral-vibe==<version>) should let it open here.\n\nVibe said: {e}");
    }
    format!("Couldn't open this session: {e}")
}

/// The last folder a session was started in: where the window opens next time.
fn remember_folder(f: &str) {
    let _ = std::fs::write(state_file("mistral-folder.txt"), f);
}

/// Where a conversation is kept between runs, to show at once when it is opened again.
fn cache_file(id: &str) -> std::path::PathBuf {
    let d = state_file("mistral-cache");
    let _ = std::fs::create_dir_all(&d);
    d.join(format!("{}.json", id.replace(['\\', '/', ':'], "_")))
}

pub fn log_to_json(log: &[Entry]) -> serde_json::Value {
    serde_json::Value::Array(log.iter().filter(|e| e.kind != Kind::Permission).map(|e| serde_json::json!({
        "k": e.kind.clone() as u8, "t": e.text, "tool": e.tool, "id": e.request_id, "in": e.input, "r": e.result,
        "f": e.failed, "a": e.changes.0, "d": e.changes.1, "ag": e.agent, "task": e.task, "st": e.status, "turns": e.turns, "time": e.time, "child": e.child,
    })).collect())
}

pub fn log_from_json(v: &serde_json::Value) -> Vec<Entry> {
    let s = |x: &serde_json::Value| x.as_str().unwrap_or("").to_string();
    v.as_array().into_iter().flatten().map(|x| Entry {
        kind: match x["k"].as_u64() { Some(1) => Kind::Assistant, Some(2) => Kind::Tool, Some(3) => Kind::ToolResult, Some(4) => Kind::Info, _ => Kind::User },
        text: s(&x["t"]), tool: s(&x["tool"]), request_id: s(&x["id"]), input: s(&x["in"]), result: s(&x["r"]),
        failed: x["f"] == true, changes: (x["a"].as_u64().unwrap_or(0) as usize, x["d"].as_u64().unwrap_or(0) as usize),
        agent: s(&x["ag"]), task: s(&x["task"]), status: s(&x["st"]), turns: x["turns"].as_u64().unwrap_or(0), time: s(&x["time"]), child: s(&x["child"]),
        ..Default::default()
    }).collect()
}

/// Keep the open session's conversation for next time (in the background; a few MB at most).
fn save_cache() {
    let Some(id) = settings().session else { return };
    let v = log_to_json(&LOG.lock().unwrap());
    std::thread::spawn(move || {
        let t = v.to_string();
        if t.len() < 8 << 20 {
            let _ = std::fs::write(cache_file(&id), t);
        }
    });
}

/// History being replayed by session/load, gathered here and shown in one go when it is complete.
static REPLAY_BUF: Mutex<Vec<Entry>> = Mutex::new(Vec::new());

/// Show a session from the list: its last known conversation at once, then Vibe's own history.
fn open_session(info: SessionInfo) {
    if BUSY.load(Relaxed) {
        interrupt();
    }
    clear_conversation();
    set_settings(|s| {
        s.folder = info.cwd.clone();
        s.session = Some(info.id.clone());
    });
    if let Some(v) = std::fs::read_to_string(cache_file(&info.id)).ok().and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok()) {
        *LOG.lock().unwrap() = log_from_json(&v);
    }
    LOADING.store(true, Relaxed);
    notify();
    std::thread::spawn(move || {
        let r = load_session(&info.id, &info.cwd, true);
        LOADING.store(false, Relaxed);
        if let Err(e) = r {
            if settings().session.as_deref() == Some(info.id.as_str()) {
                open_failed(&info.id, &e);
            }
        }
        notify();
    });
}

/// Say why a session did not open. When another Vibe (its app, or vibe in a terminal) holds it,
/// show what that one last saved, and how to carry on here.
fn open_failed(id: &str, e: &str) {
    let mut log = LOG.lock().unwrap();
    if e.contains("Session is already open") {
        if log.is_empty() {
            *log = saved_log(id);
        }
        log.push(Entry::new(Kind::Info, "This session is open in another Vibe window (the Vibe app or vibe in a terminal), so this is what it last saved. Close it there, then click it here again to carry on."));
    } else {
        log.push(Entry::new(Kind::Info, open_error(&e, &VIBE_VERSION.lock().unwrap())));
    }
}

fn clear_conversation() {
    LOG.lock().unwrap().clear();
    TODOS.lock().unwrap().clear();
    QUEUE.lock().unwrap().clear();
    *CONTEXT.lock().unwrap() = None;
    *CONTEXT_TOKENS.lock().unwrap() = None;
    *COST.lock().unwrap() = 0.0;
    UNTRUSTED.store(false, Relaxed);
}
/// Which docked pane is open in place of the right-hand panel.
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Pane {
    Files,
    Diff,
    Terminal,
    Preview,
    Settings,
    Agent, // one subagent: its task, what it is doing, its answer
}
/// A docked pane takes half the window, as in the app; its expand button gives it everything right of
/// the sidebar.
static PANE_FULL: AtomicBool = AtomicBool::new(false);
fn pane_target(cw: f32) -> f32 {
    if PANE_FULL.load(Relaxed) { (cw - side() - 381.0).max((cw * pane_frac()).round()).max(300.0) } else { (cw * pane_frac()).round().max(300.0) }
}
fn pane_w(cw: f32) -> f32 {
    let w = pane_target(cw);
    // a pane that just opened slides in from the right edge (ease-out over PANE_MS)
    let from = right_w().min(w);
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
static CONSOLE: Mutex<Vec<crate::term::Console>> = Mutex::new(Vec::new());
/// The Terminal pane's tab on show.
static TERM_TAB: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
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
        let font = CreateFontW(-(14.0 * s) as i32, 0, 0, 0, 400, 0, 0, 0, DEFAULT_CHARSET, OUT_DEFAULT_PRECIS, CLIP_DEFAULT_PRECIS, ANTIALIASED_QUALITY, 0, w!("Segoe UI Variable Text"));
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

/// `git_branch`, read at most every 5 s per folder (it is drawn every frame).
/// The branch was just switched here: read it again at once.
static BRANCH_STALE: AtomicBool = AtomicBool::new(false);
fn branch_of(dir: &str) -> Option<String> {
    static C: Mutex<Option<(String, std::time::Instant, Option<String>)>> = Mutex::new(None);
    let mut c = C.lock().unwrap();
    if let Some((d, t, b)) = c.as_ref().filter(|_| !BRANCH_STALE.swap(false, Relaxed)) {
        if d == dir && t.elapsed().as_secs() < 5 {
            return b.clone();
        }
    }
    let b = git_branch(dir);
    *c = Some((dir.to_string(), std::time::Instant::now(), b.clone()));
    b
}

/// Send keys to the console, starting it first if it is not running.
fn term_send(keys: &str) {
    let mut c = CONSOLE.lock().unwrap();
    let tab = TERM_TAB.load(Relaxed).min(c.len());
    if c.get(tab).is_none_or(|c| !c.alive()) {
        let dir = TERM_DIR.lock().unwrap().clone();
        // as wide as the pane holds at 13 px Cascadia Mono (~7.9 px a character)
        let (cols, rows) = *TERM_SIZE.lock().unwrap();
        if let Ok(n) = crate::term::start(&dir, cols, rows, notify) {
            if tab < c.len() { c[tab] = n } else { c.push(n) }
        }
        TERM_TAB.store(tab.min(c.len().saturating_sub(1)), Relaxed);
    }
    if let Some(c) = c.get(TERM_TAB.load(Relaxed)) {
        c.write(keys);
    }
}

/// What the open tab shows, as text (for Copy).
fn term_text() -> String {
    CONSOLE.lock().unwrap().get(TERM_TAB.load(Relaxed)).map(|c| c.screen.lock().unwrap().lines().join("\r\n").trim_end().to_string()).unwrap_or_default()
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
    put(&mut nid.szTip, "Mistral Code");
    put(&mut nid.szInfoTitle, "Mistral Code");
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
    CONSOLE.lock().unwrap().get(TERM_TAB.load(Relaxed)).map(|c| c.screen.lock().unwrap().runs()).unwrap_or_default()
}

unsafe extern "system" fn term_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if msg == WM_SETFOCUS {
        TERM_FOCUS.store(true, Relaxed);
    }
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
/// The terminal's command line had the keyboard last (not the message box): where it goes back to
/// when the window is clicked in the terminal or comes to the front again.
static TERM_FOCUS: AtomicBool = AtomicBool::new(false);

/// The box the keyboard belongs in now: the terminal's while its pane is open and it was typed in
/// last, the message box otherwise.
unsafe fn focus_home() {
    let term = TERM_FOCUS.load(Relaxed) && UI.with(|u| u.borrow().pane == Some(Pane::Terminal));
    let _ = SetFocus(Some(HWND(if term { TEDIT.load(Relaxed) } else { EDIT.load(Relaxed) } as *mut c_void)));
}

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


/// The right panel's Changes total for a folder in a git repository: uncommitted lines added and
/// removed (tracked files plus new ones), counted in the background at most once a minute.
/// None until counted.
fn git_changes(folder: &str) -> Option<(usize, usize)> {
    static C: Mutex<Option<std::collections::HashMap<String, (std::time::Instant, Option<(usize, usize)>)>>> = Mutex::new(None);
    let mut c = C.lock().unwrap();
    let m = c.get_or_insert_with(Default::default);
    let stale = m.get(folder).is_none_or(|e| e.0.elapsed().as_secs() >= 60);
    let now = m.get(folder).and_then(|e| e.1);
    if stale {
        m.insert(folder.to_string(), (std::time::Instant::now(), now));
        drop(c);
        let repo = folder.to_string();
        std::thread::spawn(move || {
            use std::os::windows::process::CommandExt;
            let out = |args: &[&str]| std::process::Command::new("git").arg("-C").arg(&repo).args(args).creation_flags(0x0800_0000).output().ok().filter(|o| o.status.success()).map(|o| String::from_utf8_lossy(&o.stdout).into_owned());
            let Some(ns) = out(&["diff", "-M", "HEAD", "--numstat"]) else { return };
            let (mut a, d) = numstat(&ns).iter().fold((0, 0), |s, f| (s.0 + f.1, s.1 + f.2));
            for f in out(&["ls-files", "--others", "--exclude-standard"]).unwrap_or_default().lines().take(500) {
                a += std::fs::read_to_string(std::path::Path::new(&repo).join(f)).map_or(0, |s| s.lines().count());
            }
            C.lock().unwrap().get_or_insert_with(Default::default).insert(repo, (std::time::Instant::now(), Some((a, d))));
            notify();
        });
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
        0xDADADA
    } else if line.starts_with('+') {
        0xD0D0D0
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
    *DIFF_OPEN.lock().unwrap() = None;
    std::thread::spawn(move || {
        use std::os::windows::process::CommandExt;
        let out = |args: &[&str]| std::process::Command::new("git").arg("-C").arg(&folder).args(args).creation_flags(0x0800_0000).output().ok().filter(|o| o.status.success()).map(|o| String::from_utf8_lossy(&o.stdout).into_owned());
        let base = "HEAD".to_string();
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


/// The Context panel's rows from Vibe's own count (tokens in use, the model's window). What skills and
/// memory files (AGENTS.md) take is estimated from their text, about 4 characters a token; the rest is
/// the conversation, tools and system prompt; then free space.
pub fn breakdown(used: f64, window: f64, memory: f64, skills: f64) -> Vec<(u32, &'static str, f64)> {
    let memory = memory.min(used);
    let skills = skills.min(used - memory);
    vec![
        (C_BLUE, "Messages and tools", used - memory - skills),
        (0x9A9A9A, "Skills", skills),
        (0x8A8A8A, "Memory files", memory),
        (0x3A3A3A, "Free space", (window - used).max(0.0)),
    ]
}

/// The block a Context row sits in: 0 what is in use, 1 free space (a gap is left between them).
pub fn report_rank(name: &str) -> (u8, usize) {
    if name == "Free space" { (1, 0) } else { (0, 0) }
}

/// The AGENTS.md files Vibe reads for a folder: ~/.vibe/AGENTS.md, then the folder's and each one above it.
fn memory_files(folder: &str) -> Vec<String> {
    let mut v: Vec<std::path::PathBuf> = vec![vibe_home().join("AGENTS.md")];
    let mut dir = Some(std::path::Path::new(folder));
    while let Some(d) = dir {
        v.push(d.join("AGENTS.md"));
        dir = d.parent();
    }
    let mut out: Vec<String> = v.into_iter().filter(|p| p.is_file()).map(|p| p.display().to_string()).collect();
    out.dedup();
    *MEM_LIST.lock().unwrap() = out.clone();
    out
}
static MEM_LIST: Mutex<Vec<String>> = Mutex::new(Vec::new());
static MEM_OPEN: AtomicBool = AtomicBool::new(false);

/// The skill folders Vibe reads: yours (~/.vibe/skills, ~/.agents/skills) and the folder's own.
fn skill_dirs(folder: &str) -> Vec<std::path::PathBuf> {
    let home = std::path::PathBuf::from(std::env::var("USERPROFILE").unwrap_or_default());
    let f = std::path::Path::new(folder);
    vec![vibe_home().join("skills"), home.join(".agents").join("skills"), f.join(".vibe").join("skills"), f.join(".agents").join("skills")]
}

/// A SKILL.md's front matter -> (name, description).
pub fn skill_meta(text: &str) -> (Option<String>, String) {
    let mut name = None;
    let mut desc = String::new();
    let mut lines = text.lines();
    if lines.next().map(str::trim) == Some("---") {
        for l in lines.take_while(|l| l.trim() != "---") {
            if let Some(v) = l.strip_prefix("name:") {
                name = Some(v.trim().trim_matches(['"', '\'']).to_string());
            } else if let Some(v) = l.strip_prefix("description:") {
                desc = v.trim().trim_matches(['"', '\'']).to_string();
            }
        }
    }
    (name, desc)
}

/// Every skill Vibe can use in `folder`: (name, what it does, its SKILL.md), each name once.
pub fn skills(folder: &str) -> Vec<(String, String, String)> {
    let mut v: Vec<(String, String, String)> = Vec::new();
    for d in skill_dirs(folder) {
        for e in std::fs::read_dir(d).into_iter().flatten().flatten() {
            let f = e.path().join("SKILL.md");
            let Ok(text) = std::fs::read_to_string(&f) else { continue };
            let (name, desc) = skill_meta(&text);
            let name = name.unwrap_or_else(|| e.file_name().to_string_lossy().into_owned());
            if !v.iter().any(|x| x.0 == name) {
                v.push((name, desc, f.display().to_string()));
            }
        }
    }
    v.sort_by(|a, b| a.0.to_lowercase().cmp(&b.0.to_lowercase()));
    v
}

/// What a Context row holds, one name per line, for its hover tip.
fn ctx_tip(k: u8) -> Option<String> {
    let v: Vec<String> = match k {
        0 => skills(&settings().folder).into_iter().map(|s| s.0).collect(),
        1 => MEM_LIST.lock().unwrap().clone(),
        _ => folder_connectors(&settings().folder).into_iter().map(|c| c.0).collect(),
    };
    if v.is_empty() { None } else { Some(v.into_iter().take(25).collect::<Vec<_>>().join("\n")) }
}

/// (memory-file tokens, skill-listing tokens) for a folder, cached per folder.
fn context_parts(folder: &str) -> (f64, f64) {
    static CACHE: Mutex<Option<(String, f64, f64)>> = Mutex::new(None);
    if let Some((f, m, k)) = CACHE.lock().unwrap().as_ref() {
        if f == folder {
            return (*m, *k);
        }
    }
    let memory: f64 = memory_files(folder).iter().map(|p| std::fs::metadata(p).map_or(0, |m| m.len()) as f64).sum();
    // each skill is listed to the model by its name and description
    let listing: f64 = skills(folder).iter().map(|s| (s.0.len() + s.1.len() + 8) as f64).sum();
    let r = (memory / 4.0, listing / 4.0);
    *CACHE.lock().unwrap() = Some((folder.to_string(), r.0, r.1));
    r
}

/// The MCP servers in a Vibe config.toml: each [[mcp_servers]] table's name and transport.
pub fn mcp_servers(toml: &str) -> Vec<(String, String)> {
    let mut v: Vec<(String, String)> = Vec::new();
    let mut inside = false;
    for l in toml.lines().map(str::trim) {
        if l.starts_with('[') {
            inside = l == "[[mcp_servers]]";
            if inside {
                v.push((String::new(), "stdio".into()));
            }
            continue;
        }
        if let (true, Some((k, val))) = (inside, l.split_once('=')) {
            let val = val.trim().trim_matches(['"', '\'']).to_string();
            match k.trim() {
                "name" => v.last_mut().unwrap().0 = val,
                "transport" => v.last_mut().unwrap().1 = val,
                _ => {}
            }
        }
    }
    v.retain(|x| !x.0.is_empty());
    v
}

/// The MCP servers Vibe starts for a folder: yours (~/.vibe/config.toml), then the folder's own.
fn folder_connectors(folder: &str) -> Vec<(String, String)> {
    let mut v = mcp_servers(&std::fs::read_to_string(vibe_home().join("config.toml")).unwrap_or_default());
    for x in mcp_servers(&folder_config(folder)) {
        if !v.iter().any(|y| y.0 == x.0) {
            v.push(x);
        }
    }
    v
}

/// Whether Vibe trusts a folder (trusted_folders.toml): the closest folder up the path with a
/// decision wins, and none means not trusted.
pub fn folder_trusted(trust_toml: &str, folder: &str) -> bool {
    let list = |key: &str| -> Vec<String> {
        let mut it = trust_toml.lines().map(str::trim).skip_while(|l| !l.starts_with(key) || !l[key.len()..].trim_start().starts_with('='));
        let mut val = it.next().map(|l| l.split_once('=').map_or("", |x| x.1).to_string()).unwrap_or_default();
        for l in it {
            if val.matches('[').count() <= val.matches(']').count() { break; }
            val.push_str(l);
        }
        // 'literal' paths keep backslashes; "basic" ones escape them
        let mut out = Vec::new();
        let mut rest = val.as_str();
        while let Some(i) = rest.find(['\'', '"']) {
            let q = rest.as_bytes()[i] as char;
            let Some(j) = rest[i + 1..].find(q) else { break };
            let s = &rest[i + 1..i + 1 + j];
            out.push(if q == '"' { s.replace("\\\\", "\\") } else { s.to_string() });
            rest = &rest[i + 2 + j..];
        }
        out
    };
    let norm = |p: &str| p.replace('/', "\\").trim_end_matches('\\').to_lowercase();
    let (yes, no): (Vec<String>, Vec<String>) = (list("trusted").iter().map(|p| norm(p)).collect(), list("untrusted").iter().map(|p| norm(p)).collect());
    let mut cur = norm(folder);
    loop {
        if yes.contains(&cur) { return true; }
        if no.contains(&cur) { return false; }
        match cur.rfind('\\') {
            Some(i) => cur.truncate(i),
            None => return false,
        }
    }
}

/// A folder's own .vibe/config.toml, when Vibe trusts the folder (it ignores the file otherwise).
fn folder_config(folder: &str) -> String {
    if !folder_trusted(&std::fs::read_to_string(vibe_home().join("trusted_folders.toml")).unwrap_or_default(), folder) {
        return String::new();
    }
    std::fs::read_to_string(std::path::Path::new(folder).join(".vibe").join("config.toml")).unwrap_or_default()
}

/// How each local MCP server's start went, by name: (0 starting, 1 answered, 2 failed; why).
/// The app starts each one the way Vibe does and sends MCP's `initialize`: Vibe only speaks up
/// about a server when it fails, and only once a session loads its tools.
static MCP_LIVE: Mutex<Option<(String, std::collections::HashMap<String, (u8, String)>)>> = Mutex::new(None);

/// One stdio server as Vibe starts it: program and arguments, extra environment, folder, seconds it may take.
#[derive(Debug, PartialEq, Default)]
pub struct McpRun {
    pub name: String,
    pub argv: Vec<String>,
    pub env: Vec<(String, String)>,
    pub cwd: Option<String>,
    pub secs: u64,
}

/// A command line split as Vibe splits it on Windows: quotes group, backslashes stay literal.
pub fn split_command(c: &str) -> Vec<String> {
    let (mut out, mut cur, mut q, mut any) = (Vec::new(), String::new(), None::<char>, false);
    for ch in c.chars() {
        match q {
            Some(o) if ch == o => q = None,
            Some(_) => cur.push(ch),
            None if ch == '"' || ch == '\'' => (q, any) = (Some(ch), true),
            None if ch.is_whitespace() => {
                if any {
                    out.push(std::mem::take(&mut cur));
                }
                any = false;
            }
            None => {
                cur.push(ch);
                any = true;
            }
        }
    }
    if any {
        out.push(cur);
    }
    out
}

/// A program found the way Windows finds it: on PATH, trying .exe, .cmd and the rest.
fn find_program(p: &str) -> Option<String> {
    let path = std::path::Path::new(p);
    let exts: Vec<String> = std::env::var("PATHEXT").unwrap_or(".COM;.EXE;.BAT;.CMD".into()).split(';').filter(|e| !e.is_empty()).map(str::to_string).collect();
    let try_in = |base: &std::path::Path| -> Option<String> {
        if base.extension().is_some() && base.is_file() {
            return Some(base.display().to_string());
        }
        exts.iter().map(|e| std::path::PathBuf::from(format!("{}{e}", base.display()))).find(|c| c.is_file()).map(|c| c.display().to_string())
    };
    if path.components().count() > 1 || path.is_absolute() {
        return try_in(path);
    }
    std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()).find_map(|d| try_in(&d.join(p)))
}

/// Every stdio server in a config.toml, as Vibe starts it.
pub fn mcp_launch(toml: &str) -> Vec<McpRun> {
    // the strings in a TOML value: "basic" (with \\ \" \n \t escapes) and 'literal'
    fn strings(v: &str) -> Vec<String> {
        let (mut out, mut it) = (Vec::new(), v.chars().peekable());
        while let Some(c) = it.next() {
            if c == '#' { break; }
            if c != '"' && c != '\'' { continue; }
            let mut t = String::new();
            while let Some(d) = it.next() {
                match d {
                    _ if d == c => break,
                    '\\' if c == '"' => match it.next() {
                        Some('n') => t.push('\n'),
                        Some('t') => t.push('\t'),
                        Some(e) => t.push(e),
                        None => {}
                    },
                    _ => t.push(d),
                }
            }
            out.push(t);
        }
        out
    }
    // a key: bare or quoted
    let key_of = |k: &str| strings(k).into_iter().next().unwrap_or_else(|| k.trim().to_string());
    // `{ A = "x", "B" = 'y' }`: split at commas outside quotes
    let table = |v: &str| -> Vec<(String, String)> {
        let inner = v.trim().trim_start_matches('{').trim_end().trim_end_matches('}');
        let (mut parts, mut cur, mut q) = (Vec::new(), String::new(), None::<char>);
        for ch in inner.chars() {
            match q {
                Some(o) if ch == o => q = None,
                None if ch == '"' || ch == '\'' => q = Some(ch),
                None if ch == ',' => {
                    parts.push(std::mem::take(&mut cur));
                    continue;
                }
                _ => {}
            }
            cur.push(ch);
        }
        parts.push(cur);
        parts.iter().filter_map(|p| p.split_once('=')).map(|(k, v)| (key_of(k), strings(v).concat())).filter(|(k, _)| !k.is_empty()).collect()
    };
    let mut v: Vec<(McpRun, Vec<String>, String)> = Vec::new(); // server, args, transport
    // 0 outside, 1 in a server's table, 2 in its [mcp_servers.env]
    let (mut mode, mut key, mut val) = (0, String::new(), String::new());
    let mut lines = toml.lines().map(str::trim).peekable();
    while let Some(l) = lines.next() {
        if l.starts_with('[') && key.is_empty() {
            mode = match l {
                "[[mcp_servers]]" => {
                    v.push((McpRun { secs: 60, ..Default::default() }, Vec::new(), "stdio".into()));
                    1
                }
                "[mcp_servers.env]" if !v.is_empty() => 2,
                _ => 0,
            };
            continue;
        }
        if mode == 0 { continue; }
        if key.is_empty() {
            let Some((k, rest)) = l.split_once('=') else { continue };
            (key, val) = (key_of(k), rest.trim().to_string());
        } else {
            val.push(' ');
            val.push_str(l);
        }
        // an array may run over several lines: wait for its closing bracket
        if val.starts_with('[') && val.matches('[').count() > val.matches(']').count() && lines.peek().is_some() { continue; }
        let e = v.last_mut().unwrap();
        if mode == 2 {
            e.0.env.push((std::mem::take(&mut key), strings(&val).concat()));
            continue;
        }
        match key.as_str() {
            "name" => e.0.name = strings(&val).concat(),
            // a string is a whole command line, an array is already split
            "command" if val.starts_with('[') => e.0.argv = strings(&val),
            "command" => e.0.argv = split_command(&strings(&val).concat()),
            "args" => e.1 = strings(&val),
            "transport" => e.2 = strings(&val).concat(),
            "env" => e.0.env = table(&val),
            "cwd" => e.0.cwd = strings(&val).into_iter().next().filter(|c| !c.is_empty()),
            "startup_timeout_sec" => e.0.secs = val.split('#').next().unwrap_or("").trim().parse::<f64>().map_or(60, |x| x.ceil() as u64),
            _ => {}
        }
        key.clear();
    }
    v.into_iter()
        .filter(|(r, _, t)| !r.name.is_empty() && !r.argv.is_empty() && t == "stdio")
        .map(|(mut r, a, _)| {
            r.argv.extend(a);
            r.secs = r.secs.clamp(5, 120);
            r
        })
        .collect()
}

/// Start one server and wait for its answer to `initialize`. Ok(()) or why it did not answer.
fn mcp_answers(run: &McpRun, folder: &str) -> Result<(), String> {
    use std::io::{BufRead, Write};
    use std::os::windows::process::CommandExt;
    let (argv, secs) = (&run.argv, run.secs);
    // Vibe splits `C:\Program Files\x.exe` at the space and Windows joins it back while it looks
    // for the program: the first run of words that names a file is the program
    let (prog, rest) = (1..=argv.len()).find_map(|k| find_program(&argv[..k].join(" ")).map(|p| (p, &argv[k..]))).unwrap_or((argv[0].clone(), &argv[1..]));
    let mut child = std::process::Command::new(&prog)
        .args(rest)
        .envs(run.env.iter().map(|(k, v)| (k, v)))
        .current_dir(run.cwd.as_deref().filter(|c| std::path::Path::new(c).is_dir()).unwrap_or(folder))
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .creation_flags(0x0800_0000)
        .spawn()
        .map_err(|e| format!("{} could not start: {e}", argv[0]))?;
    let hello = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"mistral-code","version":"1"}}}"#;
    let _ = child.stdin.as_mut().map(|i| writeln!(i, "{hello}"));
    let (tx, rx) = std::sync::mpsc::channel::<Result<(), String>>();
    let out = child.stdout.take();
    let t = tx.clone();
    std::thread::spawn(move || {
        for l in std::io::BufReader::new(out.unwrap()).lines().map_while(|r| r.ok()) {
            if serde_json::from_str::<serde_json::Value>(&l).is_ok_and(|m| m["id"] == 1 && m.get("result").is_some()) {
                let _ = t.send(Ok(()));
                return;
            }
        }
        let _ = t.send(Err(String::new())); // its output ended: it exited
    });
    let err = child.stderr.take();
    let tail = std::sync::Arc::new(Mutex::new(String::new()));
    let tl = tail.clone();
    std::thread::spawn(move || {
        for l in std::io::BufReader::new(err.unwrap()).lines().map_while(|r| r.ok()) {
            if !l.trim().is_empty() { *tl.lock().unwrap() = l.trim().to_string(); }
        }
    });
    let r = rx.recv_timeout(std::time::Duration::from_secs(secs));
    let _ = child.kill();
    let _ = child.wait();
    std::thread::sleep(std::time::Duration::from_millis(100)); // its last error line
    let why = tail.lock().unwrap().clone();
    match r {
        Ok(Ok(())) => Ok(()),
        Ok(Err(_)) => Err(if why.is_empty() { "It stopped without answering.".into() } else { why }),
        Err(_) => Err(format!("No answer in {secs} s.{}", if why.is_empty() { String::new() } else { format!(" {why}") })),
    }
}

/// Check every server of this folder in the background (once per folder; again after Vibe restarts).
fn check_mcp(folder: &str) {
    let mut g = MCP_LIVE.lock().unwrap();
    if g.as_ref().is_some_and(|x| x.0 == folder) { return; }
    let mut list = mcp_launch(&std::fs::read_to_string(vibe_home().join("config.toml")).unwrap_or_default());
    for x in mcp_launch(&folder_config(folder)) {
        if !list.iter().any(|y| y.name == x.name) { list.push(x); }
    }
    let off = mcp_disabled(&std::fs::read_to_string(vibe_home().join("config.toml")).unwrap_or_default());
    list.retain(|x| !off.contains(&x.name));
    *g = Some((folder.to_string(), list.iter().map(|x| (x.name.clone(), (0u8, String::new()))).collect()));
    drop(g);
    for run in list {
        let folder = folder.to_string();
        std::thread::spawn(move || {
            let r = mcp_answers(&run, &folder);
            if let Some((f, m)) = MCP_LIVE.lock().unwrap().as_mut() {
                if *f == folder {
                    m.insert(run.name, match r { Ok(()) => (1, String::new()), Err(e) => (2, e) });
                }
            }
            notify();
        });
    }
}

/// A server's state for the panel: Off, Failed (Vibe said so, or it did not answer the app), On, Starting.
fn mcp_state(name: &str, off: bool) -> (&'static str, u32, String) {
    if off {
        return ("Off", C_DIM, String::new());
    }
    let live = MCP_LIVE.lock().unwrap().as_ref().and_then(|x| x.1.get(name).cloned());
    if MCP_FAILED.lock().unwrap().iter().any(|f| f == name) {
        return ("Failed", 0xF0806F, live.map(|l| l.1).filter(|w| !w.is_empty()).unwrap_or_else(|| "Vibe could not connect to it.".into()));
    }
    match live {
        Some((1, _)) => ("On", 0xD0D0D0, String::new()),
        Some((2, why)) => ("Failed", 0xF0806F, why),
        _ => ("Starting\u{2026}", C_DIM, String::new()),
    }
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

/// The files this session's edit steps wrote, newest first, each once.
pub fn outputs(log: &[Entry]) -> Vec<String> {
    let mut seen = Vec::new();
    for e in log.iter().rev().filter(|e| e.kind == Kind::Tool && e.tool == "edit" && !e.input.is_empty() && !e.failed) {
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

/// Lines the session's edits added and removed, from the steps in the conversation.
pub fn session_changes(log: &[Entry]) -> (usize, usize) {
    log.iter().filter(|e| e.kind == Kind::Tool && !e.failed).fold((0, 0), |s, e| (s.0 + e.changes.0, s.1 + e.changes.1))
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

/// What a step did, by its ACP kind, for the folded summary ("Ran a command, read 2 files").
pub fn verb(kind: &str) -> &'static str {
    match kind {
        "execute" => "ran a command",
        "read" => "read a file",
        "edit" => "edited a file",
        "delete" => "deleted a file",
        "move" => "moved a file",
        "search" => "searched",
        "fetch" => "fetched a page",
        "think" | "Thinking" => "thought",
        "switch_mode" => "switched mode",
        _ => "used a tool",
    }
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

/// A one-file step reads as the app writes it: the verb, then the file's name ("Read  notes.md").
pub fn single_step(kind: &str, path: &str) -> Option<(&'static str, String)> {
    let verb = match kind { "read" => "Read", "edit" => "Edited", "delete" => "Deleted", _ => return None };
    let name = path.rsplit(['/', '\\']).next().unwrap_or(path);
    (!name.is_empty()).then(|| (verb, name.to_string()))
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

/// A file:/// address for a path, as ACP resource blocks carry it.
pub fn file_uri(path: &str) -> String {
    format!("file:///{}", path.replace('\\', "/").trim_start_matches('/').replace(' ', "%20"))
}

/// What a typed message becomes: the text to show in the bubble, and the ACP content blocks to send.
/// Every `@path` (or `@"path with spaces"`, relative to `folder` or absolute) that names a picture
/// `read` can load is sent as an image and shown as "[image: name]"; a text file up to 256 KB goes
/// along as an embedded resource and its mention stays in the text.
pub fn message_content(text: &str, folder: &str, read: impl Fn(&str) -> Option<Vec<u8>>) -> (String, serde_json::Value) {
    let mut shown = String::new();
    let mut images = Vec::new();
    let mut files = Vec::new();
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
        let full = if std::path::Path::new(path).is_absolute() { path.to_string() } else { std::path::Path::new(folder).join(path).display().to_string() };
        let ext = path.rsplit('.').next().unwrap_or("").to_ascii_lowercase();
        let media = match ext.as_str() {
            "png" => Some("image/png"),
            "jpg" | "jpeg" => Some("image/jpeg"),
            "gif" => Some("image/gif"),
            "webp" => Some("image/webp"),
            _ => None,
        };
        shown.push_str(&rest[..at]);
        let bytes = if path.is_empty() { None } else { read(&full) };
        match (media, bytes) {
            (Some(m), Some(bytes)) => {
                images.push(serde_json::json!({ "type": "image", "mimeType": m, "data": base64(&bytes) }));
                shown.push_str(&format!("[image: {}]", path.rsplit(['\\', '/']).next().unwrap_or(path)));
            }
            (None, Some(bytes)) => {
                if let Some(t) = String::from_utf8(bytes).ok().filter(|t| t.len() <= 256 * 1024) {
                    files.push(serde_json::json!({ "type": "resource", "resource": { "uri": file_uri(&full), "mimeType": "text/plain", "text": t } }));
                }
                shown.push_str(&rest[at..at + 1 + used]);
            }
            _ => shown.push_str(&rest[at..at + 1 + used]),
        }
        rest = &rest[at + 1 + used..];
    }
    shown.push_str(rest);
    let mut blocks = images;
    blocks.push(serde_json::json!({ "type": "text", "text": shown }));
    blocks.extend(files);
    (shown, serde_json::Value::Array(blocks))
}

fn send(text: String) {
    if text.trim().is_empty() {
        return;
    }
    let folder = settings().folder;
    // pictures up to 5 MB go along as images; folders are not read
    let (text, content) = message_content(&text, &folder, |p| std::fs::metadata(p).ok().filter(|m| m.is_file() && m.len() <= 5_000_000).and_then(|_| std::fs::read(p).ok()));
    let mut e = Entry::new(Kind::User, text);
    e.images = content.as_array().into_iter().flatten().filter(|b| b["type"] == "image").filter_map(|b| b["data"].as_str().map(String::from)).collect();
    LOG.lock().unwrap().push(e);
    BUSY.store(true, Relaxed);
    BUSY_SINCE.store(unsafe { windows::Win32::System::SystemInformation::GetTickCount64() }, Relaxed);
    STREAM_CHARS.store(0, Relaxed);
    notify();
    std::thread::spawn(move || {
        let mut sid = None;
        let r = ensure_session().and_then(|id| {
            sid = Some(id.clone());
            PROMPTED.lock().unwrap().push(id.clone());
            request("session/prompt", serde_json::json!({ "sessionId": id, "prompt": content }))
        });
        BUSY.store(false, Relaxed);
        refresh_account(false); // the reply used some of the budget
        // the window may have moved on to another session meanwhile: only the one asked hears back
        let here = sid.is_none() || settings().session == sid;
        if here {
            let note = match &r {
                Ok(v) => match v["stopReason"].as_str().unwrap_or("") {
                    "max_tokens" => Some("The reply reached its length limit.".to_string()),
                    "max_turn_requests" => Some("Stopped after the most steps one reply may take. Say \"continue\" to go on.".to_string()),
                    "refusal" => Some("Mistral declined to answer that.".to_string()),
                    "cancelled" => Some("Interrupted. Tell Mistral what to do instead.".to_string()),
                    _ => None,
                },
                Err(e) => Some(format!("Vibe couldn't answer: {e}")),
            };
            if let Some(n) = note {
                LOG.lock().unwrap().push(Entry::new(Kind::Info, n));
            }
        }
        refresh_sessions();
        if here {
            save_cache();
        }
        if here && QUEUE.lock().unwrap().is_empty() {
            attention("Mistral finished replying.");
        }
        // the next queued message (Ctrl+Enter) goes now
        let mut next = if r.is_ok() && here { let mut q = QUEUE.lock().unwrap(); (!q.is_empty()).then(|| q.remove(0)) } else { None };
        if next.is_none() && LOOP.load(Relaxed) {
            let reason = r.as_ref().ok().and_then(|v| v["stopReason"].as_str().map(String::from));
            let last = LOG.lock().unwrap().iter().rev().find(|e| e.kind == Kind::Assistant).map(|e| e.text.clone()).unwrap_or_default();
            let step = if here { loop_step(true, reason.as_deref(), &last, LOOP_ROUNDS.load(Relaxed)) } else { LoopStep::Off };
            let note = match step {
                LoopStep::Again => {
                    LOOP_ROUNDS.fetch_add(1, Relaxed);
                    next = Some(LOOP_SAYS.to_string());
                    None
                }
                LoopStep::Done => Some("Loop: Mistral says the task is complete. Loop is off.".to_string()),
                LoopStep::Capped => Some(format!("Loop stopped after {LOOP_CAP} rounds without Mistral saying the task is complete. Turn Loop on again to go on.")),
                LoopStep::Off => Some("Loop is off: the reply did not end normally.".to_string()),
            };
            if let Some(n) = note {
                LOOP.store(false, Relaxed);
                LOOP_ROUNDS.store(0, Relaxed);
                LOG.lock().unwrap().push(Entry::new(Kind::Info, n));
            }
        }
        notify();
        if let Some(t) = next {
            send(t);
        }
    });
}

/// The answer to a card by its option: a permission's option, or the next question's pick.
fn pick_option(i: usize, k: usize) {
    let done = {
        let mut log = LOG.lock().unwrap();
        let Some(e) = log.get_mut(i).filter(|e| e.kind == Kind::Permission) else { return };
        let p: serde_json::Value = serde_json::from_str(&e.input).unwrap_or_default();
        let id: serde_json::Value = serde_json::from_str(&e.request_id).unwrap_or_default();
        if e.tool == "permission" {
            let o = &p["options"][k];
            let Some(opt) = o["optionId"].as_str() else { return };
            e.kind = Kind::Info;
            e.text = format!("{}: {}", o["name"].as_str().unwrap_or(opt), e.text.lines().nth(1).unwrap_or(""));
            Some((id, serde_json::json!({ "outcome": { "outcome": "selected", "optionId": opt } })))
        } else {
            let Some(label) = elicit_card(&p, &e.picks).and_then(|c| c.1.get(k).cloned()) else { return };
            e.picks.push(label);
            if elicit_card(&p, &e.picks).is_some() {
                None
            } else {
                e.kind = Kind::Info;
                e.text = format!("Answered: {}", e.picks.join(", "));
                Some((id, elicit_answer(&p, &e.picks)))
            }
        }
    };
    if let Some((id, result)) = done {
        respond(&id, result);
    }
    notify();
}

/// The text a rewind gave back, to put in the message box (the window's thread does that).
static REFILL: Mutex<Option<String>> = Mutex::new(None);

/// Rewind the session to before one of your messages: Vibe drops it and everything after, puts back
/// the files it changed since, and the message returns to the box to change and send again.
unsafe fn rewind(hwnd: HWND, mid: String) {
    let Some(sid) = settings().session else { return };
    if crate::dialog::ask(Some(hwnd), "Rewind to this message?", "This message and everything after it leave the session, and files Mistral changed since then are put back as they were. The message returns to the box.", &["Rewind", "Cancel"], 1) != Some(0) {
        return;
    }
    let folder = settings().folder;
    std::thread::spawn(move || {
        let r = ready(&sid, &folder).and_then(|_| call("_rewind/to", serde_json::json!({ "sessionId": sid, "messageId": mid, "restoreFiles": true })));
        match r {
            Ok(v) => {
                LOG.lock().unwrap().clear();
                TODOS.lock().unwrap().clear();
                let _ = load_session(&sid, &folder, true);
                *REFILL.lock().unwrap() = v["messageContent"].as_str().map(String::from);
                let errs = v["restoreErrors"].as_array().map_or(0, |a| a.len());
                if errs > 0 {
                    LOG.lock().unwrap().push(Entry::new(Kind::Info, format!("Rewound, but {errs} file(s) could not be put back.")));
                }
            }
            Err(e) => LOG.lock().unwrap().push(Entry::new(Kind::Info, format!("Couldn't rewind: {e}"))),
        }
        notify();
    });
}

/// Turn down a card: a permission is rejected (its reject option, else cancelled), a question skipped.
fn answer(i: usize, _allow: bool) {
    let done = {
        let mut log = LOG.lock().unwrap();
        let Some(e) = log.get_mut(i).filter(|e| e.kind == Kind::Permission) else { return };
        let p: serde_json::Value = serde_json::from_str(&e.input).unwrap_or_default();
        let id: serde_json::Value = serde_json::from_str(&e.request_id).unwrap_or_default();
        e.kind = Kind::Info;
        if e.tool == "permission" {
            e.text = format!("Denied: {}", e.text.lines().nth(1).unwrap_or(""));
            let reject = p["options"].as_array().into_iter().flatten().find(|o| o["kind"] == "reject_once").and_then(|o| o["optionId"].as_str());
            (id, match reject {
                Some(o) => serde_json::json!({ "outcome": { "outcome": "selected", "optionId": o } }),
                None => serde_json::json!({ "outcome": { "outcome": "cancelled" } }),
            })
        } else {
            e.text = "Question skipped".into();
            (id, serde_json::json!({ "action": "decline" }))
        }
    };
    respond(&done.0, done.1);
    notify();
}

/// A question card waiting for typed text (its question has no options): the typed text answers it.
fn answer_typed(text: &str) -> bool {
    let i = {
        let log = LOG.lock().unwrap();
        let Some(i) = log.iter().rposition(|e| e.kind == Kind::Permission && e.tool == "question") else { return false };
        let p: serde_json::Value = serde_json::from_str(&log[i].input).unwrap_or_default();
        if !elicit_card(&p, &log[i].picks).is_some_and(|c| c.1.is_empty()) {
            return false;
        }
        i
    };
    let done = {
        let mut log = LOG.lock().unwrap();
        let e = &mut log[i];
        let p: serde_json::Value = serde_json::from_str(&e.input).unwrap_or_default();
        e.picks.push(text.trim().to_string());
        if elicit_card(&p, &e.picks).is_some() {
            None
        } else {
            e.kind = Kind::Info;
            e.text = format!("Answered: {}", e.picks.join(", "));
            Some((serde_json::from_str::<serde_json::Value>(&e.request_id).unwrap_or_default(), elicit_answer(&p, &e.picks)))
        }
    };
    if let Some((id, r)) = done {
        respond(&id, r);
    }
    notify();
    true
}

/// Stop the reply being written (Esc, the stop button). Cards still waiting are withdrawn.
fn interrupt() {
    let Some(sid) = settings().session else { return };
    send_raw(serde_json::json!({ "jsonrpc": "2.0", "method": "session/cancel", "params": { "sessionId": sid } }));
    let waiting: Vec<usize> = LOG.lock().unwrap().iter().enumerate().filter(|(_, e)| e.kind == Kind::Permission).map(|(i, _)| i).collect();
    for i in waiting {
        answer(i, false);
    }
    notify(); // the note comes when Vibe ends the turn, after whatever it was still writing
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
    CopyMsg(usize),
    CopyCode(usize),
    ToBottom,
    SettingsAct(usize),
    Model,
    Effort,
    Mode,
    Work,  // the Work button beside the mode: open Mistral Work in the browser, start its connector
    Loop,  // keep going: when a reply ends, send "Carry on and keep working." until the task is done
    Usage, // the plan's budget beside it: read it again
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
    Skills,   // the Skills and connectors page
    Split(u8),   // a divider: 0 sidebar, 1 panel, 2 pane
    Starter(u8), // a starting suggestion on the empty conversation
    Agents,   // the Agents and loops page
    Cube(usize),  // a subagent's cube: open the Agent pane on it (log index)
    Conn(usize),  // a connector row in the panel: its menu
    Branch,       // the branch row: switch or make a branch
    TermTab(usize), // Terminal pane: a tab
    TermNew,        // ...a new tab
    TermClear,      // ...clear the screen
    TermCopy,       // ...copy what is on it
    TermKill,       // ...close the tab
    Suggest(usize), // a row of the suggestion list above the message box
    Trust(u8), // the untrusted-folder strip: 0 trust the folder, 1 trust the repository, 2 not now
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
        Act::CreatePr => "Ask Mistral to open a pull request with these changes",
        Act::Model => "Model",
        Act::Effort => "Thinking",
        Act::Mode => "Mode (Shift+Tab)",
        Act::Work => "Open Mistral Work in your browser, and start your connector if nothing answers on its port. The dot is lit while that port answers.",
        Act::Usage => "Your plan's budget as Vibe reports it; for a model it gives no budget for, what this session has cost, or your plan. Click to read it again.",
        Act::Loop => "Loop: when a reply ends, Mistral is told to carry on and keep working, until it says the task is complete, you press Stop, or 25 rounds have run.",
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
    sigs: Vec<u64>,               // each log entry's layout signature when last laid out
    spans: Vec<(usize, usize)>,   // each item's log entries
}

thread_local! {
    static UI: RefCell<Ui> = RefCell::new(Ui { stick: true, panel: true, ..Default::default() });
}

struct Gfx {
    rt: ID2D1RenderTarget,
    hwnd_rt: Option<ID2D1HwndRenderTarget>, // the window's own (GPU, vsync'd, double-buffered)
    dc_rt: Option<ID2D1DCRenderTarget>,     // snapshots draw into a bitmap instead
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

/// Drawing for the window (`Some(hwnd)`: a hardware render target on it) or for a snapshot (a DC target).
/// Text uses the system's own DirectWrite settings (your ClearType tuning), like every other Windows app.
unsafe fn make_gfx(hwnd: Option<HWND>) -> windows::core::Result<Gfx> {
    let f: ID2D1Factory = D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None)?;
    let props = D2D1_RENDER_TARGET_PROPERTIES {
        pixelFormat: D2D1_PIXEL_FORMAT { format: DXGI_FORMAT_B8G8R8A8_UNORM, alphaMode: D2D1_ALPHA_MODE_IGNORE },
        r#type: if hwnd.is_some() { D2D1_RENDER_TARGET_TYPE_DEFAULT } else { D2D1_RENDER_TARGET_TYPE_SOFTWARE },
        ..Default::default()
    };
    let (rt, hwnd_rt, dc_rt): (ID2D1RenderTarget, _, _) = match hwnd {
        Some(h) => {
            let mut rc = RECT::default();
            let _ = GetClientRect(h, &mut rc);
            let hp = D2D1_HWND_RENDER_TARGET_PROPERTIES { hwnd: h, pixelSize: D2D_SIZE_U { width: rc.right.max(1) as u32, height: rc.bottom.max(1) as u32 }, presentOptions: D2D1_PRESENT_OPTIONS_NONE };
            let t = f.CreateHwndRenderTarget(&props, &hp)?;
            (t.cast()?, Some(t), None)
        }
        None => {
            let t = f.CreateDCRenderTarget(&props)?;
            (t.cast()?, None, Some(t))
        }
    };
    let dw: IDWriteFactory = DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED)?;
    // text at the system's gamma, natural symmetric rendering, with stronger contrast so thin stems stay
    // solid at 100% scaling
    if let Ok(sys) = dw.CreateRenderingParams() {
        // no subpixel colour (ClearType level 0, flat pixel geometry): its coloured fringes show on scaled
        // and non-RGB-stripe displays; greyscale smoothing is what current Windows apps and browsers draw
        let p = dw.CreateCustomRenderingParams(sys.GetGamma(), sys.GetEnhancedContrast().max(1.0), 0.0, DWRITE_PIXEL_GEOMETRY_FLAT, DWRITE_RENDERING_MODE_NATURAL_SYMMETRIC);
        if let Ok(p) = p { rt.SetTextRenderingParams(&p) } else { rt.SetTextRenderingParams(&sys) }
    }
    rt.SetTextAntialiasMode(D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE); // smooth, with no colour at the edges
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
    let ui = w!("Segoe UI"); // what Chromium's system-ui is on Windows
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
        hwnd_rt,
        dc_rt,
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
                if let Ok(blue) = g.rt.CreateSolidColorBrush(&rgb(0xFFFFFF), None) {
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
    Agents(Vec<usize>), // subagents started together: a cube each (log indexes)
}

unsafe fn metrics(l: &IDWriteTextLayout) -> DWRITE_TEXT_METRICS {
    let mut m = DWRITE_TEXT_METRICS::default();
    let _ = l.GetMetrics(&mut m);
    m
}

/// The conversation's items from log entry `from` on; `spans` gets each item's (first, end) entries.
unsafe fn build(g: &Gfx, log: &[Entry], from: usize, width: f32, ui: &Ui, spans: &mut Vec<(usize, usize)>) -> Vec<(Item, f32)> {
    let mut out = Vec::new();
    let mut i = from;
    while i < log.len() {
        let (s0, n0) = (i, out.len());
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
                                let c = match tok { Tok::Keyword => 0xFFFFFF, Tok::Str => 0xA8A8A8, Tok::Comment => 0x6F6F6F, Tok::Number => 0xD2D2D2 };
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
            Kind::Tool if !e.agent.is_empty() => {
                // subagents started together sit side by side as cubes; a click shows what one is doing
                let mut idx = Vec::new();
                while i < log.len() && log[i].kind == Kind::Tool && !log[i].agent.is_empty() {
                    idx.push(i);
                    i += 1;
                }
                let cols = (((width + CUBE_GAP) / (CUBE_W + CUBE_GAP)) as usize).max(1);
                let rows = idx.len().div_ceil(cols);
                out.push((Item::Agents(idx), rows as f32 * (CUBE_H + CUBE_GAP) - CUBE_GAP));
            }
            Kind::Tool | Kind::ToolResult => {
                let start = i;
                let mut names = Vec::new();
                let mut lines = Vec::new();
                while i < log.len() && matches!(log[i].kind, Kind::Tool | Kind::ToolResult) && log[i].agent.is_empty() {
                    if log[i].kind == Kind::Tool {
                        names.push(log[i].tool.as_str());
                    }
                    lines.push((log[i].text.clone(), false));
                    if !log[i].result.is_empty() {
                        lines.push((log[i].result.clone(), log[i].failed));
                    }
                    i += 1;
                }
                if i == start {
                    i += 1; // a result that belongs to a subagent matches neither loop: step over it, or this never ends
                    continue;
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
                let target = if names.len() == 1 { log[start..i].iter().find(|e| e.kind == Kind::Tool).and_then(|e| single_step(&e.tool, &e.input)) } else { None };
                let mut label = match &target { Some((v, _)) => v.to_string(), None => summary(&names) };
                let failed = log[start..i].iter().filter(|e| e.failed).count();
                if failed > 0 {
                    label += &format!("  \u{00B7}  {failed} failed");
                }
                let live: Option<String> = None;
                out.push((Item::Group { start, label, target: target.map(|t| t.1), lines: ls, open, live }, h));
            }
            Kind::Permission => {
                // a permission: one row per option Vibe offers (allow once, for the session, deny ...);
                // a question: its options, then Skip
                let input: serde_json::Value = serde_json::from_str(&e.input).unwrap_or_default();
                let (text, buttons, skip) = if e.tool == "question" {
                    let (t, o) = elicit_card(&input, &e.picks).unwrap_or_default();
                    let t = if o.is_empty() { format!("{t}\n\nType your answer in the message box and press Enter.") } else { t };
                    (t, o, true)
                } else {
                    (e.text.clone(), input["options"].as_array().into_iter().flatten().map(|o| o["name"].as_str().unwrap_or("").to_string()).collect(), false)
                };
                if let Ok(l) = g.dw.CreateTextLayout(&utf16(&text), &g.body, width - 32.0, 1e6) {
                    let h = metrics(&l).height + 30.0 + 40.0 * (buttons.len() + skip as usize) as f32;
                    out.push((Item::Permission(i, l, buttons, skip), h));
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
        if out.len() > n0 {
            spans.push((s0, i));
        }
    }
    out
}

/// What decides an entry's layout, as a number: when it changes, the entry is laid out again.
pub fn entry_sig(e: &Entry, open: bool) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    (e.kind.clone() as u8, e.text.len(), e.result.len(), e.images.len(), e.picks.len(), &e.status, e.failed, e.turns, open, &e.tool).hash(&mut h);
    e.text.get(..e.text.len().min(64)).hash(&mut h);
    h.finish()
}

/// Where laying out must start again: the first item whose entries changed (or the last one, which a
/// new entry may join, as steps join a group). None when nothing changed.
pub fn relayout_from(old: &[u64], new: &[u64], spans: &[(usize, usize)]) -> Option<(usize, usize)> {
    let d = old.iter().zip(new).position(|(a, b)| a != b).unwrap_or(old.len().min(new.len()));
    if d == old.len() && d == new.len() {
        return None;
    }
    let k = spans.iter().position(|sp| sp.1 >= d).unwrap_or(spans.len());
    Some((k, spans.get(k).map_or(d, |sp| sp.0.min(d))))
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
    ui.selected = set.session.as_ref().and_then(|id| SESSIONS.lock().unwrap().iter().position(|s| &s.id == id));

    // ---- sidebar ----
    rt.FillRectangle(&rect(0.0, 0.0, side(), ch), &b(C_SIDE)?);
    if side() > 0.0 {
        rt.FillRectangle(&rect(side(), 0.0, side() + 1.0, ch), &b(C_LINE)?);
    }
    {
        if side() > 160.0 {
            draw_logo(rt, 50.0, 8.0, 20.0)?;
            txt("Mistral Code", &g.head, rect(78.0, 0.0, side() - 8.0, TOP), &white);
        }
        let r = rect(12.0, 4.0, 40.0, 32.0);
        if hov(Act::SideToggle) {
            rt.FillRoundedRectangle(&rrect(r, 5.0), &b(C_HOVER)?);
        }
        hits.push((r, Act::SideToggle));
        lucide(rt, "panel-left", r, 18.0, &white);
    }
    // hidden sidebar: everything below its buttons is clipped away (and its click zones dropped below)
    let hits_before_side = hits.len();
    rt.PushAxisAlignedClip(&rect(0.0, TOP, side(), ch), D2D1_ANTIALIAS_MODE_ALIASED);
    let mut y = TOP + 7.0;
    for (icon_name, label, act) in [("plus", "New session", Act::New), ("search", "Search", Act::Search), ("plug", "Skills and connectors", Act::Skills), ("list", "Agents and loops", Act::Agents)] {
        let r = rect(8.0, y, side() - 8.0, y + 32.0);
        if hov(act) {
            rt.FillRoundedRectangle(&rrect(r, 6.0), &b(C_HOVER)?);
        }
        lucide(rt, icon_name, rect(16.0, y, 36.0, y + 32.0), 18.0, &white);
        txt(label, &g.side, rect(44.0, y, side() - 16.0, y + 32.0), &white);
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
            let status = String::new();
            // a session written to in the last 90 s is running somewhere (the app's grey dot)
            let now_s = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
            // blue: it changed after you last opened it here (the app's unread dot)
            let unseen = seen_at(&sessions[i].id).is_some_and(|s| sessions[i].modified > s + 5);
            let dot = if now_s.saturating_sub(sessions[i].modified) < 90 { Some(0x8A8A8A) } else if unseen { Some(0xFFFFFF) } else { None };
            let tx = if name == "Pinned" {
                lucide(rt, "message-circle", rect(18.0, y, 36.0, y + 32.0), 15.0, &soft);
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
                // the session Mistral is working in right now: a softly pulsing dot
                let a = 0.6 + 0.25 * (phase() * 2.4).sin();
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
                rt.FillEllipse(&D2D1_ELLIPSE { point: windows_numerics::Vector2 { X: side() - 22.0, Y: y + 16.0 }, radiusX: 3.0, radiusY: 3.0 }, &b(0xFFFFFF)?);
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
    // the footer: your Windows name and Vibe's plan; the avatar is your initial on Mistral orange
    // its avatar is the email's first letter on purple
    // measured from the app: the row's centre 22 px above the bottom, avatar r 10 at x 26, name at 44
    let fy = ch - 22.0;
    let plan = PLAN_LABEL.lock().unwrap().clone();
    rt.FillEllipse(&D2D1_ELLIPSE { point: windows_numerics::Vector2 { X: 26.0, Y: fy }, radiusX: 10.0, radiusY: 10.0 }, &b(if plan.is_some() { C_ACCENT } else { 0x3A3A3A })?);
    let name = shown_name();
    let initial = name.chars().next().unwrap_or('?').to_uppercase().to_string();
    let iw = measure(g, &initial);
    txt(&initial, &g.small, rect(26.0 - iw / 2.0 - 1.0, fy - 11.0, 40.0, fy + 11.0), &b(if plan.is_some() { 0x0B0B0B } else { 0xFFFFFF })?);
    let nw = measure_side(g, &name);
    txt(&name, &g.side, rect(44.0, fy - 14.0, side() - 46.0, fy + 14.0), &white);
    if let Some(p) = plan {
        let p = format!("\u{00B7} {p}");
        txt(&p, &g.small, rect(48.0 + nw, fy - 13.0, side() - 46.0, fy + 14.0), &dim);
        lucide(rt, "chevron-down", rect(54.0 + nw + measure(g, &p), fy - 8.0, 66.0 + nw + measure(g, &p), fy + 8.0), 12.0, &soft);
    }
    let gear = rect(side() - 44.0, fy - 16.0, side() - 8.0, fy + 16.0);
    if ui.hover == Some(Act::Gear) {
        rt.FillRoundedRectangle(&rrect(gear, 4.0), &b(0x2A2A2A)?);
    }
    lucide(rt, "settings", rect(gear.left + 4.0, fy - 14.0, gear.right - 4.0, fy + 14.0), 19.0, &white);
    hits.push((rect(8.0, fy - 16.0, gear.left - 4.0, fy + 16.0), Act::Gear));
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
        None if ui.panel => right_w(),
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
            Pane::Preview => "Local servers".to_string(),
            Pane::Settings => "Settings".to_string(),
            Pane::Agent => "Agent".to_string(),
        };
        if pane == Pane::Terminal {
            // tabs, + for another, then Clear / Copy / close for the tab on show
            let n = CONSOLE.lock().unwrap().len().max(1);
            let cur = TERM_TAB.load(Relaxed);
            let mut tx = x + 10.0;
            for k in 0..n {
                let label = if crate::term::uses_powershell() { format!("PowerShell {}", k + 1) } else { format!("Command Prompt {}", k + 1) };
                let tw = measure(g, &label) + 22.0;
                let tr = rect(tx, TOP + 9.0, tx + tw, TOP + 35.0);
                if k == cur || hov(Act::TermTab(k)) {
                    rt.FillRoundedRectangle(&rrect(tr, 6.0), &b(if k == cur { 0x333333 } else { C_HOVER })?);
                }
                txt(&label, &g.small, rect(tr.left + 11.0, tr.top, tr.right, tr.bottom), &if k == cur { white.clone() } else { soft.clone() });
                hits.push((tr, Act::TermTab(k)));
                tx += tw + 4.0;
            }
            let nr = rect(tx, TOP + 9.0, tx + 26.0, TOP + 35.0);
            if hov(Act::TermNew) { rt.FillRoundedRectangle(&rrect(nr, 6.0), &b(C_HOVER)?); }
            lucide(rt, "plus", nr, 15.0, &white);
            hits.push((nr, Act::TermNew));
            let mut bx = cw - 80.0;
            for (label, act) in [("Close tab", Act::TermKill), ("Copy", Act::TermCopy), ("Clear", Act::TermClear)] {
                let bw = measure(g, label) + 18.0;
                let br = rect(bx - bw, TOP + 9.0, bx, TOP + 35.0);
                if hov(act) { rt.FillRoundedRectangle(&rrect(br, 6.0), &b(C_HOVER)?); }
                txt(label, &g.small, rect(br.left + 9.0, br.top, br.right, br.bottom), &soft);
                hits.push((br, act));
                bx = br.left - 4.0;
            }
        } else {
            txt(&title, &g.side, rect(x + 17.0, TOP + 8.0, cw - 80.0, TOP + 36.0), &white);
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
                rt.DrawRoundedRectangle(&rrect(rect(fb.left + 0.5, fb.top + 0.5, fb.right - 0.5, fb.bottom - 0.5), 6.0), &b(0x8A8A8A)?, 1.0, None);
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
                        txt(name, &g.small, rect(x + 48.0, y + 5.0, cw - 140.0, y + 27.0), &if *new { b(0xD0D0D0)? } else { white.clone() });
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
                if let Some(c) = CONSOLE.lock().unwrap().get(TERM_TAB.load(Relaxed)) {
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
                if let Some((cy, cx)) = CONSOLE.lock().unwrap().get(TERM_TAB.load(Relaxed)).map(|c| c.screen.lock().unwrap().cursor()) {
                    let y = top + cy as f32 * 18.0 - ui.pane_scroll;
                    if y >= top && y + 18.0 <= top + view {
                        let cxp = x + 14.0 + cx as f32 * 7.9;
                        rt.FillRectangle(&rect(cxp, y + 2.0, cxp + 2.0, y + 16.0), &b(0xD8D8D8)?);
                    }
                }
                let boxr = rect(x + 10.0, bot - 38.0, cw - 10.0, bot - 4.0);
                rt.FillRoundedRectangle(&rrect(boxr, 8.0), &b(0x1A1A1A)?);
                rt.DrawRoundedRectangle(&rrect(boxr, 8.0), &b(C_SEL)?, 1.0, None);
                txt(">", &g.mono, rect(x + 20.0, bot - 38.0, x + 34.0, bot - 4.0), &b(0xDADADA)?);
            }
            Pane::Settings => {
                let mut yy = top;
                for (label, value) in vibe_settings(&set.folder) {
                    txt(&label, &g.small, rect(x + 17.0, yy, cw - 16.0, yy + 20.0), &soft);
                    txt(&value, &g.side, rect(x + 17.0, yy + 18.0, cw - 16.0, yy + 42.0), &white);
                    yy += 50.0;
                }
                yy += 6.0;
                for (k, label) in [sign_in_label(), "Open Vibe's config file", "Restart Vibe"].iter().enumerate() {
                    let r = rect(x + 14.0, yy, cw - 14.0, yy + 34.0);
                    rt.FillRoundedRectangle(&rrect(r, 7.0), &b(if hov(Act::SettingsAct(k)) { 0x3A3A3A } else { 0x2C2C2C })?);
                    txt(label, &g.side, rect(r.left + 14.0, r.top, r.right, r.bottom), &white);
                    hits.push((r, Act::SettingsAct(k)));
                    yy += 42.0;
                }
                txt(&format!("Mistral Code {} \u{00B7} {}", env!("CARGO_PKG_VERSION"), vibe_acp_exe()), &g.small, rect(x + 17.0, yy + 8.0, cw - 16.0, yy + 30.0), &dim);
            }
            Pane::Agent => {
                // the subagent: name and state, its task, the steps it has taken, its answer
                let e = LOG.lock().unwrap().get(AGENT_SEL.load(Relaxed)).cloned().filter(|e| !e.agent.is_empty()).unwrap_or_default();
                let running = matches!(e.status.as_str(), "in_progress" | "pending" | "");
                let wd = cw - x - 34.0;
                let mut yy = top + 4.0 - ui.pane_scroll;
                let start = yy;
                txt(&format!("{} agent", cap(&e.agent)), &g.head, rect(x + 17.0, yy, cw - 140.0, yy + 24.0), &white);
                let (state, col) = if running { ("Working\u{2026}".to_string(), C_ACCENT) } else if e.failed { ("Failed".into(), 0xF0806F) } else { (format!("Done \u{00B7} {} turns", e.turns), 0xD0D0D0) };
                let sw = measure(g, &state) + 4.0;
                txt(&state, &g.small, rect(cw - 17.0 - sw, yy + 2.0, cw - 12.0, yy + 22.0), &b(col)?);
                yy += 34.0;
                let block = |yy: &mut f32, t: &str, f: &IDWriteTextFormat, br: &ID2D1SolidColorBrush, indent: f32| {
                    if let Ok(l) = g.dw.CreateTextLayout(&utf16(t), f, wd - indent, 1e6) {
                        let h = metrics(&l).height;
                        if *yy + h > top - 40.0 && *yy < bot {
                            rt.DrawTextLayout(windows_numerics::Vector2 { X: x + 17.0 + indent, Y: *yy }, &l, br, D2D1_DRAW_TEXT_OPTIONS_NONE);
                        }
                        *yy += h;
                    }
                };
                txt("Task", &g.small, rect(x + 17.0, yy, cw - 16.0, yy + 20.0), &dim);
                yy += 22.0;
                block(&mut yy, &e.task, &g.body, &soft, 0.0);
                yy += 18.0;
                txt(if running { "What it is doing" } else { "What it did" }, &g.small, rect(x + 17.0, yy, cw - 16.0, yy + 20.0), &dim);
                yy += 26.0;
                let work = agent_work(&e.child);
                if work.is_empty() {
                    txt(if e.child.is_empty() { "Starting\u{2026}" } else { "Its first steps show here as Vibe saves them\u{2026}" }, &g.small, rect(x + 17.0, yy, cw - 16.0, yy + 22.0), &dim);
                    yy += 28.0;
                }
                for (k, t) in work.iter().skip_while(|w| w.0 == 0) {
                    match k {
                        1 | 3 => {
                            lucide(rt, "terminal", rect(x + 15.0, yy, x + 31.0, yy + 20.0), 12.0, &b(if *k == 3 { 0xF0806F } else { C_DIM })?);
                            block(&mut yy, t, &g.mono, &b(if *k == 3 { 0xF0806F } else { 0xA8A8A8 })?, 22.0);
                            yy += 8.0;
                        }
                        _ => {
                            block(&mut yy, t, &g.body, &white, 0.0);
                            yy += 12.0;
                        }
                    }
                }
                if !running && !e.result.is_empty() {
                    yy += 8.0;
                    rt.FillRectangle(&rect(x + 17.0, yy, cw - 16.0, yy + 1.0), &b(C_LINE)?);
                    yy += 12.0;
                    txt("Its answer", &g.small, rect(x + 17.0, yy, cw - 16.0, yy + 20.0), &dim);
                    yy += 24.0;
                    if let Some((l, _, _)) = text_layout_links(g, &e.result, wd) {
                        rt.DrawTextLayout(windows_numerics::Vector2 { X: x + 17.0, Y: yy }, &l, &white, D2D1_DRAW_TEXT_OPTIONS_NONE);
                        yy += metrics(&l).height;
                    }
                }
                ui.pane_scroll = ui.pane_scroll.clamp(0.0, (yy - start + 40.0 - (bot - top)).max(0.0));
                if running {
                    animate(1600); // the steps and the breathing mark keep moving
                }
            }
            Pane::Preview => {
                // the app previews a running dev server; here: the local servers, click opens one
                let servers = if DETECTED.load(Relaxed) { SERVERS.lock().unwrap().clone() } else { Vec::new() };
                // servers listening on this PC; a row opens it in your browser
                txt("Click one to open it in your browser.", &g.small, rect(x + 17.0, top, cw - 120.0, top + 28.0), &soft);
                let rr = rect(cw - 104.0, top + 1.0, cw - 14.0, top + 27.0);
                rt.FillRoundedRectangle(&rrect(rr, 6.0), &b(if hov(Act::PaneUp) { 0x3A3A3A } else { 0x2A2A2A })?);
                lucide(rt, "rotate-cw", rect(rr.left + 6.0, rr.top, rr.left + 24.0, rr.bottom), 13.0, &soft);
                txt("Refresh", &g.small, rect(rr.left + 28.0, rr.top, rr.right, rr.bottom), &white);
                hits.push((rr, Act::PaneUp));
                let top = top - 8.0;
                if servers.is_empty() && DETECTED.load(Relaxed) {
                    txt("Nothing is listening yet. Start your app's dev server, then Refresh.", &g.small, rect(x + 17.0, top + 52.0, cw - 16.0, top + 76.0), &dim);
                } else if servers.is_empty() {
                    // the app's empty page
                    let cx = (x + cw) / 2.0;
                    let my = (top + bot) / 2.0 + 120.0;
                    lucide(rt, "globe", rect(cx - 12.0, my - 30.0, cx + 12.0, my - 6.0), 22.0, &soft);
                    let centred = |s: &str, f: &IDWriteTextFormat, y: f32, br: &ID2D1SolidColorBrush| {
                        let w = measure(g, s);
                        txt(s, f, rect(cx - w / 2.0 - 40.0, y, cx + w / 2.0 + 40.0, y + 20.0), br);
                    };
                    let w = measure_side(g, "Preview your app");
                    txt("Preview your app", &g.side, rect(cx - w / 2.0, my + 6.0, cx + w / 2.0 + 4.0, my + 28.0), &white);
                    centred("Start its dev server (or ask Mistral to), then detect it", &g.small, my + 32.0, &soft);
                    centred("to list the local servers you can open.", &g.small, my + 50.0, &soft);
                    let a = "Running already?";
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
        let x = cw - right_w();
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
        let place = set.folder.clone();
        let folder = place.rsplit(['\\', '/']).find(|p| !p.is_empty()).unwrap_or(&place).to_string();
        txt(&folder, &g.side, label(row(1)), &white);
        lucide(rt, "chevron-down", rect(cw - 40.0, row(1).top, cw - 20.0, row(1).bottom), 12.0, &dim);
        hits.push((row(1), Act::Folder));
        // its branch on a row of its own, as the app shows it
        let branch = branch_of(&place);
        let dy = if branch.is_some() { 0.0 } else { -32.0 };
        if let Some(br) = &branch {
            if hov(Act::Branch) {
                rt.FillRoundedRectangle(&rrect(row(2), 5.0), &b(C_HOVER)?);
            }
            lucide(rt, "git-branch", icon(row(2)), 18.0, &soft);
            txt(br, &g.side, label(row(2)), &white);
            lucide(rt, "chevron-down", rect(cw - 40.0, row(2).top, cw - 20.0, row(2).bottom), 12.0, &dim);
            hits.push((row(2), Act::Branch));
        }

        rt.FillRectangle(&rect(x + 16.0, TOP + 144.0 + dy, cw - 16.0, TOP + 145.0 + dy), &b(C_LINE)?);
        // Context: how full, tokens in use against the window, a bar, then what it is made of
        txt("Context", &g.small, rect(x + 17.0, TOP + 157.0 + dy, cw - 16.0, TOP + 179.0 + dy), &white);
        let use_ = *CONTEXT_TOKENS.lock().unwrap();
        let pct = *CONTEXT.lock().unwrap();
        let rows: Vec<(u32, String, f64)> = match use_ {
            Some((used, window)) => { let (m, k) = context_parts(&set.folder); breakdown(used, window, m, k).into_iter().map(|(c, n, t)| (c, n.to_string(), t)).collect() }
            None => Vec::new(),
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
                py += 10.0;
                txt(&format!("{} left", tokens((window - used).max(0.0))), &g.small, rect(x + 17.0, py, cw - 130.0, py + 24.0), &soft);
                let label = "Compact session";
                let lw = measure(g, label) + 16.0;
                let br = rect(cw - 16.0 - lw, py, cw - 16.0, py + 24.0);
                rt.FillRoundedRectangle(&rrect(br, 6.0), &b(if hov(Act::Compact) { 0x3A3A3A } else { 0x262626 })?);
                txt(label, &g.small, rect(br.left + 8.0, br.top, br.right, br.bottom), &soft);
                hits.push((br, Act::Compact));
                py += 28.0;
            }
            // the app's foldable list under the rows: "> Memory files  N" (click shows them, a name opens it)
            let mems = MEM_LIST.lock().unwrap().clone(); // read with the rows above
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
                txt(&format!("Session cost so far: ${cost:.2}"), &g.small, rect(x + 17.0, py, cw - 16.0, py + 22.0), &soft);
                py += 24.0;
            }
            if let Some((plan, pct, reset)) = ACCOUNT.lock().unwrap().clone() {
                let plan = if plan.is_empty() { "Plan".to_string() } else { format!("{plan} plan") };
                let line = match pct {
                    Some(p) => format!("{plan} budget: {}{}", usage_label(p).replace("  \u{00B7}  ", ", "), if reset.is_empty() { String::new() } else { format!(", resets {reset}") }),
                    None => format!("{plan}: Vibe reports no budget for this model"),
                };
                txt(&line, &g.small, rect(x + 17.0, py, cw - 16.0, py + 22.0), &soft);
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
            let list = c.as_ref().map(|x| x.1.clone()).unwrap_or_default();
            drop(c);
            // the ones Vibe said failed to start are marked
            check_mcp(&set.folder);
            let off = mcp_disabled(&std::fs::read_to_string(vibe_home().join("config.toml")).unwrap_or_default());
            let states: Vec<_> = list.iter().map(|x| mcp_state(&x.0, off.contains(&x.0))).collect();
            let redo = states.iter().filter(|s| s.0 == "Failed").count();
            rt.FillRectangle(&rect(x + 16.0, py, cw - 16.0, py + 1.0), &b(C_LINE)?);
            txt("Connectors", &g.small, rect(x + 17.0, py + 12.0, cw - 16.0, py + 34.0), &white);
            // the app's heading: "Connectors >", and how many need signing in again at the right
            let hw = measure(g, "Connectors");
            lucide(rt, "chevron-right", rect(x + 21.0 + hw, py + 13.0, x + 35.0 + hw, py + 33.0), 12.0, &white);
            hits.push((rect(x + 12.0, py + 10.0, x + 40.0 + hw, py + 36.0), Act::Skills));
            if redo > 0 {
                let t = format!("{redo} failed");
                txt(&t, &g.small, rect(cw - 16.0 - measure(g, &t) - 2.0, py + 12.0, cw - 8.0, py + 34.0), &soft);
            }
            py += 40.0;
            if list.is_empty() {
                txt("None set up for this folder", &g.small, rect(x + 17.0, py, cw - 16.0, py + 24.0), &soft);
                py += 24.0;
            }
            for (k, (name, _)) in list.iter().enumerate() {
                let is_off = off.contains(name);
                let (state, colour, _) = states[k].clone();
                let rr = rect(x + 8.0, py, cw - 8.0, py + 26.0);
                if hov(Act::Conn(k)) {
                    rt.FillRoundedRectangle(&rrect(rr, 5.0), &b(C_HOVER)?);
                }
                lucide(rt, "server", rect(x + 14.0, py + 1.0, x + 32.0, py + 25.0), 14.0, &soft);
                txt(name, &g.small, rect(x + 41.0, py + 1.0, cw - 90.0, py + 25.0), &if is_off { dim.clone() } else { white.clone() });
                txt(state, &g.small, rect(cw - 16.0 - measure(g, state) - 2.0, py + 1.0, cw - 8.0, py + 25.0), &b(colour)?);
                hits.push((rr, Act::Conn(k)));
                py += 26.0;
            }
            py += 14.0;
        }

        // Agents: the subagents this session ran, the newest first; a row opens its card
        let runs: Vec<(usize, Entry)> = LOG.lock().unwrap().iter().enumerate().filter(|(_, e)| e.kind == Kind::Tool && !e.agent.is_empty()).map(|(i, e)| (i, e.clone())).collect();
        if !runs.is_empty() && py + 60.0 < ch {
            rt.FillRectangle(&rect(x + 16.0, py, cw - 16.0, py + 1.0), &b(C_LINE)?);
            txt("Agents", &g.small, rect(x + 17.0, py + 12.0, cw - 16.0, py + 34.0), &white);
            let working = runs.iter().filter(|r| matches!(r.1.status.as_str(), "in_progress" | "pending")).count();
            if working > 0 {
                let t = format!("{working} working");
                txt(&t, &g.small, rect(cw - 16.0 - measure(g, &t) - 2.0, py + 12.0, cw - 8.0, py + 34.0), &b(C_ACCENT)?);
            }
            py += 42.0;
            for (i, e) in runs.iter().rev().take(6) {
                if py + 28.0 > ch { break; }
                let rr = rect(x + 8.0, py, cw - 8.0, py + 28.0);
                if hov(Act::Cube(*i)) {
                    rt.FillRoundedRectangle(&rrect(rr, 5.0), &b(C_HOVER)?);
                }
                let col = if matches!(e.status.as_str(), "in_progress" | "pending") { C_ACCENT } else if e.failed { 0xF0806F } else { 0xD0D0D0 };
                rt.FillEllipse(&D2D1_ELLIPSE { point: windows_numerics::Vector2 { X: x + 27.0, Y: py + 14.0 }, radiusX: 3.5, radiusY: 3.5 }, &b(col)?);
                txt(&format!("{}: {}", cap(&e.agent), e.task.lines().next().unwrap_or("")), &g.small, rect(x + 41.0, py, cw - 16.0, py + 28.0), &soft);
                hits.push((rr, Act::Cube(*i)));
                py += 28.0;
            }
            py += 6.0;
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
        let in_git = branch.is_some();
        let counted = if in_git { git_changes(&set.folder) } else { Some(session_changes(&LOG.lock().unwrap())) };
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
    let trust_h = 0.0; // trusting a folder is in the ... menu, never a nag
    let view_bot = ch - BOTTOM - 8.0 - card_h - status_h - if card_h > 0.0 { 8.0 } else { 0.0 } - if trust_h > 0.0 { trust_h + 8.0 } else { 0.0 };
    // Laying the whole conversation out again on every repaint made a long session crawl (85 ms a
    // frame at 4,000 entries): the laid-out items are kept and only rebuilt when something that
    // shapes them changes - the entries, the newest text (streaming), the width, what is expanded.
    // Only what changed is laid out again: streaming a reply re-lays that reply, not the whole session.
    let key = {
        let l = LOG.lock().unwrap();
        (l.len(), 0usize, width.to_bits(), ui.expanded.len(), ui.expanded.iter().sum::<usize>())
    };
    if THUMBS_NEW.swap(false, Relaxed) || ui.items_key.is_none_or(|k| k.2 != key.2) || (key.0 < ui.sigs.len()) {
        ui.sigs.clear(); // a picture finished decoding, or the width changed: everything again
        ui.spans.clear();
        ui.items.clear();
    }
    {
        let l = LOG.lock().unwrap();
        let sigs: Vec<u64> = l.iter().enumerate().map(|(i, e)| entry_sig(e, ui.expanded.contains(&i))).collect();
        if let Some((k, from)) = relayout_from(&ui.sigs, &sigs, &ui.spans) {
            let mut spans: Vec<(usize, usize)> = ui.spans[..k.min(ui.spans.len())].to_vec();
            let mut items = std::mem::take(&mut ui.items);
            items.truncate(k);
            let mut tail_spans = Vec::new();
            items.extend(build(g, &l, from, width, ui, &mut tail_spans));
            spans.extend(tail_spans);
            ui.items = items;
            ui.spans = spans;
            ui.sigs = sigs;
        }
    }
    let log_is_empty = key.0 == 0;
    // moved out while drawing (so the rest of `ui` stays free to change); the key goes back with them
    let items = std::mem::take(&mut ui.items);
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
        // the mark, a greeting, where you are, and four ways to start
        let mid = ((view_top + view_bot) / 2.0 - 120.0).max(view_top + 24.0);
        let cx = x0 + width / 2.0;
        draw_logo(rt, cx - 26.0, mid, 52.0)?;
        let (head, line) = if LOADING.load(Relaxed) {
            ("Opening the session\u{2026}".to_string(), String::new())
        } else if let Some(e) = VIBE_ERR.lock().unwrap().clone() {
            ("Vibe isn't available".to_string(), e)
        } else {
            ("What should we work on?".to_string(), set.folder.clone())
        };
        let big = g.dw.CreateTextFormat(w!("Segoe UI"), None, DWRITE_FONT_WEIGHT_SEMI_BOLD, DWRITE_FONT_STYLE_NORMAL, DWRITE_FONT_STRETCH_NORMAL, 22.0, w!("en-us"))?;
        let centred = |t: &str, f: &IDWriteTextFormat, y: f32, br: &ID2D1SolidColorBrush| {
            if let Ok(l) = g.dw.CreateTextLayout(&utf16(t), f, width, 200.0) {
                let _ = l.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_CENTER);
                let _ = l.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_NEAR);
                rt.DrawTextLayout(windows_numerics::Vector2 { X: x0, Y: y }, &l, br, D2D1_DRAW_TEXT_OPTIONS_NONE);
            }
        };
        centred(&head, &big, mid + 70.0, &white);
        centred(&line, &g.body, mid + 104.0, &dim);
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
                                    let col = if cur_hit == Some(k) { 0x8A8A8A } else { 0x4A4A4A };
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
                    let _ = live;
                    hits.push((r, Act::Group(*start, *open)));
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
                    {
                        // one row per option, numbered (1-9 picks it from the message box), then Skip for a question
                        let mut by = y + 14.0 + metrics(l).height + 14.0;
                        for (k, label) in buttons.iter().enumerate() {
                            let br = rect(x0 + 16.0, by, x0 + width - 16.0, by + 34.0);
                            rt.FillRoundedRectangle(&rrect(br, 7.0), &b(if hov(Act::Pick(*i, k)) { 0x3A3A3A } else { 0x2C2C2C })?);
                            txt(&format!("{}   {}", k + 1, label), &g.side, rect(br.left + 12.0, br.top, br.right - 8.0, br.bottom), &white);
                            hits.push((br, Act::Pick(*i, k)));
                            by += 40.0;
                        }
                        if *question {
                            let sr = rect(x0 + 16.0, by, x0 + 106.0, by + 30.0);
                            rt.FillRoundedRectangle(&rrect(sr, 6.0), &b(if hov(Act::Deny(*i)) { 0x3A3A3A } else { 0x2E2E2E })?);
                            txt("Skip", &g.head, rect(sr.left + 30.0, sr.top, sr.right, sr.bottom), &white);
                            hits.push((sr, Act::Deny(*i)));
                        }
                    }
                }
                Item::Info(l) => rt.DrawTextLayout(windows_numerics::Vector2 { X: x0, Y: y }, l, &dim, D2D1_DRAW_TEXT_OPTIONS_NONE),
                Item::Agents(idx) => {
                    let cols = (((width + CUBE_GAP) / (CUBE_W + CUBE_GAP)) as usize).max(1);
                    let sel = (ui.pane == Some(Pane::Agent)).then(|| AGENT_SEL.load(Relaxed));
                    for (n, i) in idx.iter().enumerate() {
                        let e = LOG.lock().unwrap().get(*i).cloned().unwrap_or_default();
                        let cx = x0 + (n % cols) as f32 * (CUBE_W + CUBE_GAP);
                        let cy = y + (n / cols) as f32 * (CUBE_H + CUBE_GAP);
                        let r = rect(cx, cy, cx + CUBE_W, cy + CUBE_H);
                        let running = matches!(e.status.as_str(), "in_progress" | "pending" | "");
                        let col = if running { C_ACCENT } else if e.failed { 0xF0806F } else { 0xD0D0D0 };
                        let hot = hov(Act::Cube(*i));
                        rt.FillRoundedRectangle(&rrect(r, 12.0), &b(if hot { 0x262626 } else { 0x1E1E1E })?);
                        let edge = if sel == Some(*i) { C_ACCENT } else if running { 0x5A5A5A } else if hot { 0x444444 } else { C_LINE };
                        rt.DrawRoundedRectangle(&rrect(rect(r.left + 0.5, r.top + 0.5, r.right - 0.5, r.bottom - 0.5), 12.0), &b(edge)?, if sel == Some(*i) { 1.5 } else { 1.0 }, None);
                        // the cube's mark: a small rounded square in its state's colour, breathing while it works
                        let a = if running { 0.7 + 0.3 * (phase() * 2.4).sin() } else { 1.0 };
                        let c = rgb(col);
                        rt.FillRoundedRectangle(&rrect(rect(cx + 12.0, cy + 13.0, cx + 24.0, cy + 25.0), 3.0), &rt.CreateSolidColorBrush(&D2D1_COLOR_F { a, ..c }, None)?);
                        txt(&format!("{} agent", cap(&e.agent)), &g.head, rect(cx + 32.0, cy + 8.0, r.right - 10.0, cy + 30.0), &white);
                        txt(e.task.lines().next().unwrap_or(""), &g.small, rect(cx + 12.0, cy + 32.0, r.right - 10.0, cy + 52.0), &soft);
                        let state = if running { "Working\u{2026}".to_string() } else if e.failed { "Failed".into() } else if e.turns > 0 { format!("Done \u{00B7} {} turn{}", e.turns, if e.turns == 1 { "" } else { "s" }) } else { "Done".into() };
                        txt(&state, &g.small, rect(cx + 12.0, cy + 52.0, r.right - 30.0, cy + 72.0), &b(col)?);
                        lucide(rt, "chevron-right", rect(r.right - 26.0, cy + 52.0, r.right - 10.0, cy + 72.0), 12.0, &dim);
                        hits.push((r, Act::Cube(*i)));
                    }
                }
            }
        }
        y += h + 20.0;
    }
    // Mistral is writing: a soft orange dot pulses under the reply
    if BUSY.load(Relaxed) && matches!(items.last(), Some((Item::Text(..), _))) {
        let a = 0.6 + 0.4 * (phase() * 3.2).sin();
        let col = rgb(C_ACCENT);
        rt.FillEllipse(&D2D1_ELLIPSE { point: windows_numerics::Vector2 { X: x0 + 5.0, Y: y - 10.0 }, radiusX: 4.0, radiusY: 4.0 }, &rt.CreateSolidColorBrush(&D2D1_COLOR_F { a, ..col }, None)?);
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
        if busy {
            // a ring turning smoothly: a short arc with a fading tail
            let (c, r, head) = (windows_numerics::Vector2 { X: x0 + 10.0, Y: sy + 13.0 }, 5.5f32, phase() * 7.0);
            let col = rgb(C_ACCENT);
            for k in 0..14 {
                let (a0, a1) = (head - k as f32 * 0.32, head - k as f32 * 0.32 - 0.34);
                let br = rt.CreateSolidColorBrush(&D2D1_COLOR_F { a: 1.0 - k as f32 / 14.0, ..col }, None)?;
                rt.DrawLine(windows_numerics::Vector2 { X: c.X + r * a0.cos(), Y: c.Y + r * a0.sin() }, windows_numerics::Vector2 { X: c.X + r * a1.cos(), Y: c.Y + r * a1.sin() }, &br, 1.6, None);
            }
        } else {
            txt("\u{2713}", &g.small, rect(x0 + 2.0, sy, x0 + 20.0, sy + 26.0), &b(C_ACCENT)?);
        }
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
        txt(&line, &g.small, rect(x0 + 24.0, sy, x0 + width, sy + 26.0), &dim);
        sy += status_h;
    }
    let _ = sy;

    // ---- the suggestion list, over the bottom of the conversation ----
    if let Some((_, list)) = current_suggestions() {
        let sel = SUG_SEL.load(Relaxed).min(list.len() - 1);
        let rh = 34.0;
        let h = list.len() as f32 * rh + 12.0;
        let card = rect(x0 - 17.0, ch - BOTTOM - 8.0 - h, x0 + width + 18.0, ch - BOTTOM - 8.0);
        rt.FillRoundedRectangle(&rrect(card, 12.0), &b(0x262626)?);
        rt.DrawRoundedRectangle(&rrect(rect(card.left + 0.5, card.top + 0.5, card.right - 0.5, card.bottom - 0.5), 12.0), &b(C_SEL)?, 1.0, None);
        for (k, (label, help)) in list.iter().enumerate() {
            let r = rect(card.left + 6.0, card.top + 6.0 + k as f32 * rh, card.right - 6.0, card.top + 6.0 + (k + 1) as f32 * rh);
            if k == sel || hov(Act::Suggest(k)) {
                rt.FillRoundedRectangle(&rrect(r, 8.0), &b(if k == sel { 0x383838 } else { 0x2E2E2E })?);
            }
            let lw = measure_side(g, label).min((r.right - r.left) * 0.5);
            txt(label, &g.side, rect(r.left + 12.0, r.top, r.left + 12.0 + lw + 4.0, r.bottom), &white);
            if !help.is_empty() {
                txt(help, &g.small, rect(r.left + 28.0 + lw, r.top, r.right - 12.0, r.bottom), &dim);
            }
            hits.push((r, Act::Suggest(k)));
        }
    }

    // ---- composer: one card, the text on top, its controls in a row under it ----
    let cr = rect(x0 - 17.0, ch - BOTTOM, x0 + width + 18.0, ch - BOTTOM + COMPOSER_H);
    rt.FillRoundedRectangle(&rrect(cr, 16.0), &b(C_COMPOSER)?);
    rt.DrawRoundedRectangle(&rrect(rect(cr.left + 0.5, cr.top + 0.5, cr.right - 0.5, cr.bottom - 0.5), 16.0), &b(0x3C3C3C)?, 1.0, None);
    if ui.gfx.is_some() && std::env::var_os("SHELLBITS_SNAPSHOT").is_some() {
        txt(PLACEHOLDER, &g.body, rect(cr.left + 18.0, cr.top + 12.0, cr.right - 18.0, cr.top + 36.0), &b(0x8C8C8C)?);
    }
    let row_y = cr.bottom - 42.0;
    let pill = |r: D2D_RECT_F, act: Act, hits: &mut Vec<(D2D_RECT_F, Act)>| -> windows::core::Result<()> {
        if hov(act) {
            rt.FillRoundedRectangle(&rrect(r, 9.0), &b(0x363636)?);
        }
        hits.push((r, act));
        Ok(())
    };
    // left: + (files, agents, skills) and the mode
    let plus = rect(cr.left + 10.0, row_y, cr.left + 42.0, row_y + 32.0);
    pill(plus, Act::Attach, &mut hits)?;
    lucide(rt, "plus", plus, 18.0, &soft);
    let mode = Some(config_name("mode")).filter(|m| !m.is_empty()).unwrap_or_else(|| "Mode".into());
    let risky = config_value("mode") == "auto-approve";
    let mw = measure(g, &mode);
    let mr = rect(plus.right + 4.0, row_y, plus.right + 4.0 + mw + 42.0, row_y + 32.0);
    pill(mr, Act::Mode, &mut hits)?;
    txt(&mode, &g.small, rect(mr.left + 11.0, mr.top, mr.right, mr.bottom), &b(if risky { 0xFFFFFF } else { 0xC8C8C8 })?);
    lucide(rt, "chevron-down", rect(mr.right - 22.0, mr.top, mr.right - 8.0, mr.bottom), 12.0, &dim);
    // right: send (or stop), voice, the model and thinking, the context meter
    let busy = BUSY.load(Relaxed);
    let typed = GetWindowTextLengthW(HWND(EDIT.load(Relaxed) as *mut c_void)) > 0;
    let sr = rect(cr.right - 44.0, row_y, cr.right - 12.0, row_y + 32.0);
    let c = windows_numerics::Vector2 { X: (sr.left + sr.right) / 2.0, Y: (sr.top + sr.bottom) / 2.0 };
    let hot = hov(Act::Send) || hov(Act::Stop);
    let fill = if busy { 0xF0F0F0 } else if typed { if hot { 0xD9D9D9 } else { C_ACCENT } } else { 0x3A3A3A };
    rt.FillEllipse(&D2D1_ELLIPSE { point: c, radiusX: 16.0, radiusY: 16.0 }, &b(fill)?);
    if busy {
        rt.FillRoundedRectangle(&rrect(rect(c.X - 5.0, c.Y - 5.0, c.X + 5.0, c.Y + 5.0), 2.0), &b(0x161616)?);
        hits.push((sr, Act::Stop));
    } else {
        lucide(rt, "arrow-up", sr, 17.0, &b(if typed { 0x0B0B0B } else { 0x8A8A8A })?);
        hits.push((sr, Act::Send));
    }
    let mic = rect(sr.left - 40.0, row_y, sr.left - 8.0, row_y + 32.0);
    pill(mic, Act::Mic, &mut hits)?;
    lucide(rt, "mic", mic, 17.0, &soft);
    // the model's name; its id when Vibe's list has no row for the one in use; "Model" before Vibe has said
    let model = [config_name("model"), config_value("model")].into_iter().find(|m| !m.is_empty()).unwrap_or_else(|| "Model".into());
    let think = config_name("thinking");
    let label = if think.is_empty() { model } else { format!("{model}  \u{00B7}  {think}") };
    let lw = measure(g, &label);
    let mdl = rect(mic.left - 6.0 - lw - 42.0, row_y, mic.left - 6.0, row_y + 32.0);
    pill(mdl, Act::Model, &mut hits)?;
    txt(&label, &g.small, rect(mdl.left + 11.0, mdl.top, mdl.right, mdl.bottom), &soft);
    lucide(rt, "chevron-down", rect(mdl.right - 22.0, mdl.top, mdl.right - 8.0, mdl.bottom), 12.0, &dim);
    if let Some(p) = *CONTEXT.lock().unwrap() {
        // how full the context is: a ring that fills, amber past 90%
        let c = windows_numerics::Vector2 { X: mdl.left - 14.0, Y: row_y + 16.0 };
        rt.DrawEllipse(&D2D1_ELLIPSE { point: c, radiusX: 7.0, radiusY: 7.0 }, &b(0x3A3A3A)?, 2.0, None);
        let f: ID2D1Factory = rt.GetFactory()?;
        let geo = f.CreatePathGeometry()?;
        let sink = geo.Open()?;
        let a = (p.clamp(0.5, 99.9) / 100.0) * std::f32::consts::TAU;
        sink.BeginFigure(windows_numerics::Vector2 { X: c.X, Y: c.Y - 7.0 }, D2D1_FIGURE_BEGIN_HOLLOW);
        sink.AddArc(&D2D1_ARC_SEGMENT { point: windows_numerics::Vector2 { X: c.X + 7.0 * a.sin(), Y: c.Y - 7.0 * a.cos() }, size: D2D_SIZE_F { width: 7.0, height: 7.0 }, rotationAngle: 0.0, sweepDirection: D2D1_SWEEP_DIRECTION_CLOCKWISE, arcSize: if a > std::f32::consts::PI { D2D1_ARC_SIZE_LARGE } else { D2D1_ARC_SIZE_SMALL } });
        sink.EndFigure(D2D1_FIGURE_END_OPEN);
        sink.Close()?;
        rt.DrawGeometry(&geo, &b(if p > 90.0 { 0xFFFFFF } else { 0xD0D0D0 })?, 2.0, None);
        hits.push((rect(c.X - 10.0, c.Y - 10.0, c.X + 10.0, c.Y + 10.0), Act::Panel));
    }
    // Work: opens Mistral Work in the browser; the dot is lit while the connector's port answers.
    // Drawn only where it does not run into the model, like the budget after it.
    let mut left_end = mr.right;
    let wr = rect(mr.right + 4.0, row_y, mr.right + 4.0 + measure(g, "Work") + 34.0, row_y + 32.0);
    if wr.right < mdl.left - 30.0 {
        let on = work_ready() == Some(true);
        if on {
            rt.FillRoundedRectangle(&rrect(wr, 9.0), &b(0x333333)?);
        }
        pill(wr, Act::Work, &mut hits)?;
        rt.FillEllipse(&D2D1_ELLIPSE { point: windows_numerics::Vector2 { X: wr.left + 13.0, Y: row_y + 16.0 }, radiusX: 3.5, radiusY: 3.5 }, &b(if on { C_ACCENT } else { 0x6A6A6A })?);
        txt("Work", &g.small, rect(wr.left + 23.0, wr.top, wr.right, wr.bottom), &b(if on { 0xFFFFFF } else { 0xC8C8C8 })?);
        left_end = wr.right;
    }
    // Loop: lit while on, with the round it is in
    let looping = LOOP.load(Relaxed);
    let rounds = LOOP_ROUNDS.load(Relaxed);
    let loop_label = if looping && rounds > 0 { format!("Loop  {rounds}/{LOOP_CAP}") } else { "Loop".to_string() };
    let lr = rect(left_end + 4.0, row_y, left_end + 4.0 + measure(g, &loop_label) + 38.0, row_y + 32.0);
    if lr.right < mdl.left - 30.0 {
        if looping {
            rt.FillRoundedRectangle(&rrect(lr, 9.0), &b(0x333333)?);
        }
        pill(lr, Act::Loop, &mut hits)?;
        lucide(rt, "rotate-cw", rect(lr.left + 8.0, lr.top, lr.left + 26.0, lr.bottom), 14.0, &b(if looping { C_ACCENT } else { 0x9B9B9B })?);
        txt(&loop_label, &g.small, rect(lr.left + 29.0, lr.top, lr.right, lr.bottom), &b(if looping { 0xFFFFFF } else { 0xC8C8C8 })?);
        left_end = lr.right;
    }
    // money, between the two groups when there is room for it: the plan's budget, else this session's
    // cost, else the plan (from Vibe's account, or its saved sign-in before a session is open)
    let account = ACCOUNT.lock().unwrap().clone();
    let pct = account.as_ref().and_then(|a| a.1);
    let plan_name = account.as_ref().map(|a| a.0.clone()).filter(|p| !p.is_empty()).or_else(|| PLAN_LABEL.lock().unwrap().clone()).unwrap_or_default();
    let label = usage_chip(pct, *COST.lock().unwrap(), &plan_name);
    if !label.is_empty() {
        let pct = pct.unwrap_or(0.0);
        let lw = measure(g, &label);
        let ur = rect(left_end + 6.0, row_y, left_end + 6.0 + lw + 22.0, row_y + 32.0);
        if ur.right < mdl.left - 30.0 {
            pill(ur, Act::Usage, &mut hits)?;
            txt(&label, &g.small, rect(ur.left + 11.0, ur.top, ur.right, ur.bottom), &b(if pct >= 90.0 { 0xFFFFFF } else { 0x9B9B9B })?);
        }
    }
    let page = PAGE.load(Relaxed).max(std::env::var("SHELLBITS_PAGE").ok().and_then(|v| v.parse().ok()).unwrap_or(0)); // the env var: renders only
    if page != 0 {
        draw_page(rt, g, page, rect(side() + 1.0, TOP, cw - right, ch), cw, &mut hits, ui.hover)?;
    }
    // the dividers between sidebar, conversation and panel or pane: drag to resize
    let drag = DRAG.load(Relaxed);
    let mut seams: Vec<(f32, u8)> = Vec::new();
    if side() > 0.0 { seams.push((side(), 0)); }
    if right > 0.0 { seams.push((cw - right, if ui.pane.is_some() { 2 } else { 1 })); }
    // ponytail: dividers are off (you asked for none); flip DIVIDERS to bring them back
    const DIVIDERS: bool = false;
    for (sx, k) in seams.into_iter().filter(|_| DIVIDERS) {
        if hov(Act::Split(k)) || drag == k as i32 {
            rt.FillRectangle(&rect(sx - 1.0, TOP, sx + 1.0, ch), &b(C_ACCENT)?);
        }
        hits.push((rect(sx - 4.0, TOP, sx + 4.0, ch), Act::Split(k)));
    }
    ui.hits = hits;
    ui.links = links;
    ui.group_names = group_names;
    ui.outputs = outputs_list;
    ui.msgs = msgs;
    ui.codes = codes;
    Ok(())
}

/// The app's mark, `s` DIPs across at (x, y): black on white, nothing else. A solid capital M cut
/// as one shape, its middle a sharp V, on a rounded white tile. Reads at 16 px and at 256.
unsafe fn draw_logo(rt: &ID2D1RenderTarget, x: f32, y: f32, s: f32) -> windows::core::Result<()> {
    let v = |a: f32, b: f32| windows_numerics::Vector2 { X: x + a * s, Y: y + b * s };
    rt.FillRoundedRectangle(&rrect(rect(x, y, x + s, y + s), s * 0.24), &rt.CreateSolidColorBrush(&rgb(0xFFFFFF), None)?);
    let f: ID2D1Factory = rt.GetFactory()?;
    let m = f.CreatePathGeometry()?;
    let sink = m.Open()?;
    sink.BeginFigure(v(0.21, 0.75), D2D1_FIGURE_BEGIN_FILLED);
    for (a, b) in [(0.21, 0.26), (0.36, 0.26), (0.50, 0.50), (0.64, 0.26), (0.79, 0.26), (0.79, 0.75), (0.645, 0.75), (0.645, 0.49), (0.50, 0.73), (0.355, 0.49), (0.355, 0.75)] {
        sink.AddLine(v(a, b));
    }
    sink.EndFigure(D2D1_FIGURE_END_CLOSED);
    sink.Close()?;
    rt.FillGeometry(&m, &rt.CreateSolidColorBrush(&rgb(0x0B0B0B), None)?, None);
    Ok(())
}

/// The mark as an icon `px` pixels across (the window's, so the taskbar and Alt+Tab show it).
unsafe fn logo_icon(px: u32) -> Option<HICON> {
    use windows::Win32::Graphics::Imaging::*;
    use windows::Win32::System::Com::*;
    let wic: IWICImagingFactory = CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER).ok()?;
    let bmp = wic.CreateBitmap(px, px, &GUID_WICPixelFormat32bppPBGRA, WICBitmapCacheOnLoad).ok()?;
    let f: ID2D1Factory = D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None).ok()?;
    let props = D2D1_RENDER_TARGET_PROPERTIES { pixelFormat: D2D1_PIXEL_FORMAT { format: DXGI_FORMAT_B8G8R8A8_UNORM, alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED }, r#type: D2D1_RENDER_TARGET_TYPE_SOFTWARE, dpiX: 96.0, dpiY: 96.0, ..Default::default() };
    let rt = f.CreateWicBitmapRenderTarget(&bmp, &props).ok()?;
    rt.BeginDraw();
    rt.Clear(Some(&D2D1_COLOR_F { r: 0.0, g: 0.0, b: 0.0, a: 0.0 }));
    let s = px as f32;
    let m = (s * 0.04).round();
    let drawn = draw_logo(&rt, m, m, s - 2.0 * m);
    rt.EndDraw(None, None).ok()?;
    drawn.ok()?;
    let mut buf = vec![0u8; (px * px * 4) as usize];
    bmp.CopyPixels(std::ptr::null(), px * 4, &mut buf).ok()?;
    // icons take straight alpha
    for p in buf.chunks_mut(4) {
        let a = p[3] as u32;
        if a > 0 && a < 255 {
            for c in &mut p[..3] {
                *c = ((*c as u32 * 255 + a / 2) / a).min(255) as u8;
            }
        }
    }
    let color = CreateBitmap(px as i32, px as i32, 1, 32, Some(buf.as_ptr() as *const c_void));
    let mask_bits = vec![0u8; (px.div_ceil(16) * 2 * px) as usize];
    let mask = CreateBitmap(px as i32, px as i32, 1, 1, Some(mask_bits.as_ptr() as *const c_void));
    let ii = ICONINFO { fIcon: TRUE, xHotspot: 0, yHotspot: 0, hbmMask: mask, hbmColor: color };
    let icon = CreateIconIndirect(&ii).ok();
    let _ = DeleteObject(color.into());
    let _ = DeleteObject(mask.into());
    icon
}

/// A subagent cube's size, and the gap between cubes.
const CUBE_W: f32 = 228.0;
const CUBE_H: f32 = 80.0;
const CUBE_GAP: f32 = 10.0;
/// The subagent (its log index) the Agent pane shows.
static AGENT_SEL: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// A session's entries as Vibe last saved them (its "projection"), read straight from its store on
/// disk: the newest generation's manifest names the chunks.
fn session_entries(id: &str) -> Option<Vec<serde_json::Value>> {
    let dir = vibe_home().join("logs").join("session").join("unified").join(id);
    let read = |p: std::path::PathBuf| std::fs::read_to_string(p).ok().and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok());
    let cur = read(dir.join("CURRENT"))?;
    let man = read(dir.join("generations").join(cur["generation"].as_str()?).join("manifest.json"))?;
    let mut out = Vec::new();
    for h in man["projection_state"]["chunks"].as_array()? {
        if let Some(serde_json::Value::Array(a)) = read(dir.join("chunks").join(format!("{}.json", h.as_str()?))) {
            out.extend(a);
        }
    }
    Some(out)
}

/// A session's conversation as Vibe last saved it on disk, for reading when it cannot be opened.
fn saved_log(id: &str) -> Vec<Entry> {
    let lines = session_entries(id).map(|e| work_lines(&e)).unwrap_or_default();
    lines
        .into_iter()
        .map(|(k, t)| match k {
            0 => Entry::new(Kind::User, t),
            2 => Entry::new(Kind::Assistant, t),
            _ => Entry { tool: "execute".into(), status: if k == 3 { "failed" } else { "completed" }.into(), failed: k == 3, ..Entry::new(Kind::Tool, t) },
        })
        .collect()
}

/// What a session did, as lines: (0 asked, 1 a step, 2 a reply, 3 a failed step, text).
pub fn work_lines(entries: &[serde_json::Value]) -> Vec<(u8, String)> {
    let text_of = |c: &serde_json::Value| c.as_array().into_iter().flatten().filter_map(|b| b["text"].as_str()).collect::<Vec<_>>().join("\n");
    let mut v = Vec::new();
    for e in entries {
        match e["type"].as_str().unwrap_or("") {
            "message" => {
                let t = text_of(&e["content"]);
                if !t.trim().is_empty() {
                    v.push((if e["role"] == "user" { 0 } else { 2 }, t.trim().to_string()));
                }
            }
            "effect" => {
                let d = &e["detail"];
                let tool = d["toolName"].as_str().unwrap_or("step").rsplit('.').next().unwrap_or("step").replace('_', " ");
                let inp = &d["input"];
                let arg = ["command", "path", "file_path", "pattern", "query", "url", "task"].iter().find_map(|k| inp[*k].as_str()).unwrap_or("");
                let st = e["state"]["status"].as_str().unwrap_or("");
                let verb = if st == "completed" { d["display"]["settledVerb"].as_str().unwrap_or("Ran") } else { d["display"]["verb"].as_str().unwrap_or("Running") };
                let arg: String = arg.lines().next().unwrap_or("").chars().take(160).collect();
                let line = if arg.is_empty() { format!("{verb} {tool}") } else { format!("{verb} {tool}: {arg}") };
                v.push((if st == "failed" { 3 } else { 1 }, line));
            }
            _ => {}
        }
    }
    v
}

/// The work of a subagent's session for the Agent pane, read again in the background every 1.5 s.
fn agent_work(child: &str) -> Vec<(u8, String)> {
    static WORK: Mutex<Option<(String, std::time::Instant, Vec<(u8, String)>, bool)>> = Mutex::new(None);
    let mut w = WORK.lock().unwrap();
    let fresh = w.as_ref().is_some_and(|x| x.0 == child && x.1.elapsed().as_millis() < 1500);
    let busy = w.as_ref().is_some_and(|x| x.0 == child && x.3);
    if !fresh && !busy && !child.is_empty() {
        let keep = w.as_ref().filter(|x| x.0 == child).map(|x| x.2.clone()).unwrap_or_default();
        *w = Some((child.to_string(), std::time::Instant::now(), keep, true));
        let id = child.to_string();
        std::thread::spawn(move || {
            let lines = session_entries(&id).map(|e| work_lines(&e)).unwrap_or_default();
            if let Some(x) = WORK.lock().unwrap().as_mut().filter(|x| x.0 == id) {
                (x.1, x.2, x.3) = (std::time::Instant::now(), lines, false);
            }
            notify();
        });
    }
    w.as_ref().filter(|x| x.0 == child).map(|x| x.2.clone()).unwrap_or_default()
}

/// The empty conversation's starting points: (icon, label, what goes in the box).
const STARTERS: [(&str, &str, &str); 4] = [
    ("search", "Brutal review", "/brutal-review "),
    ("list", "Run agents side by side", "/orchestrate "),
    ("file-pen", "Edit video or images", "/media-edit "),
    ("clock", "Remember or recall", "/memory "),
];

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
unsafe fn warn_triangle(rt: &ID2D1RenderTarget, cx: f32, cy: f32, br: &ID2D1SolidColorBrush) -> windows::core::Result<()> {
    let p = |x: f32, y: f32| windows_numerics::Vector2 { X: cx + x, Y: cy + y };
    rt.DrawLine(p(0.0, -6.0), p(-6.5, 5.5), br, 1.3, None);
    rt.DrawLine(p(-6.5, 5.5), p(6.5, 5.5), br, 1.3, None);
    rt.DrawLine(p(6.5, 5.5), p(0.0, -6.0), br, 1.3, None);
    rt.DrawLine(p(0.0, -2.0), p(0.0, 1.5), br, 1.3, None);
    rt.FillEllipse(&D2D1_ELLIPSE { point: p(0.0, 3.6), radiusX: 0.8, radiusY: 0.8 }, br);
    Ok(())
}

unsafe fn lucide(rt: &ID2D1RenderTarget, name: &str, r: D2D_RECT_F, size: f32, br: &ID2D1SolidColorBrush) {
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

/// The sidebar's groups, in order: Pinned, then by when the session was last used (Today,
/// Yesterday, This week, Earlier), then Agent runs (sessions Vibe ran in a worktree or scratch
/// folder for a sub-agent), then Archived. Pinned sessions are not repeated. `filter` keeps
/// titles that contain it.
pub fn grouped(sessions: &[SessionInfo], pins: &[String], filter: &str) -> Vec<(String, Vec<usize>)> {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
    group_by_time(sessions, pins, filter, &archived(), SHOW_ARCHIVED.load(Relaxed), now, utc_offset(), &categories())
}

pub const AGENT_RUNS: &str = "Agent runs";
const TIME_GROUPS: [&str; 4] = ["Today", "Yesterday", "This week", "Earlier"];

/// `cats` are your own categories: each is a group of its own after Pinned, A to Z; a pinned or
/// archived session stays under Pinned or Archived.
pub fn group_by_time(sessions: &[SessionInfo], pins: &[String], filter: &str, hidden: &[String], show_archived: bool, now: u64, offset: i64, cats: &[(String, String)]) -> Vec<(String, Vec<usize>)> {
    let f = filter.to_lowercase();
    let day = |t: u64| (t as i64 + offset).div_euclid(86_400);
    let today = day(now);
    let (mut pinned, mut by_time, mut runs, mut arch) = (Vec::new(), vec![Vec::new(); 4], Vec::new(), Vec::new());
    let names = category_names(cats);
    let mut own: Vec<Vec<usize>> = vec![Vec::new(); names.len()];
    for (i, s) in sessions.iter().enumerate() {
        if !f.is_empty() && !s.title.to_lowercase().contains(&f) {
            continue;
        }
        if hidden.contains(&s.id) {
            if show_archived {
                arch.push(i);
            }
        } else if pins.contains(&s.id) {
            pinned.push(i);
        } else if let Some(k) = cats.iter().find(|c| c.0 == s.id).and_then(|c| names.iter().position(|n| n.eq_ignore_ascii_case(&c.1))) {
            own[k].push(i);
        } else if agent_run_folder(&s.cwd) {
            runs.push(i);
        } else {
            let ago = today - day(s.modified);
            by_time[if ago <= 0 { 0 } else if ago == 1 { 1 } else if ago < 7 { 2 } else { 3 }].push(i);
        }
    }
    // the order you pinned them in
    pinned.sort_by_key(|i| pins.iter().position(|p| *p == sessions[*i].id).unwrap_or(usize::MAX));
    let mut groups = vec![("Pinned".to_string(), pinned)];
    groups.extend(names.into_iter().zip(own));
    groups.extend(TIME_GROUPS.iter().map(|n| n.to_string()).zip(by_time));
    groups.push((AGENT_RUNS.into(), runs));
    groups.push(("Archived".into(), arch));
    groups.retain(|g| !g.1.is_empty());
    groups
}

/// A folder Vibe made for a sub-agent or a throwaway run: a worktree ("MySimGodot-wt-hud"),
/// a session's own folder (named by its id) or a scratch folder.
pub fn agent_run_folder(cwd: &str) -> bool {
    let name = folder_label(cwd).to_lowercase();
    let uuid = name.len() == 36 && name.chars().all(|c| c.is_ascii_hexdigit() || c == '-') && name.matches('-').count() == 4;
    name.contains("-wt-") || uuid || name.starts_with("scratch-") || cwd.to_lowercase().contains("worktrees")
}

/// This PC's offset from UTC right now, in seconds (+19800 in India).
fn utc_offset() -> i64 {
    use windows::Win32::System::SystemInformation::{GetLocalTime, GetSystemTime};
    let (l, u) = unsafe { (GetLocalTime(), GetSystemTime()) };
    let m = |t: &windows::Win32::Foundation::SYSTEMTIME| t.wDay as i64 * 1440 + t.wHour as i64 * 60 + t.wMinute as i64;
    let mut d = m(&l) - m(&u);
    // across a month's end the days differ by more than one: zones are within -12 h .. +14 h
    while d > 14 * 60 { d -= 1440 * ((d + 720) / 1440).max(1); }
    while d < -12 * 60 { d += 1440 * ((-d + 720) / 1440).max(1); }
    d * 60
}

/// Session ids pinned to the top of the sidebar, in the order pinned.
static PINS: Mutex<Option<Vec<String>>> = Mutex::new(None);
fn pins_file() -> std::path::PathBuf {
    state_file("mistral-pins.txt")
}
fn pins() -> Vec<String> {
    own_pins()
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

/// Your own groups in the sidebar: (session id, category name), kept in mistral-categories.txt as
/// "id<TAB>name" lines. A session is in at most one.
static CATEGORIES: Mutex<Option<Vec<(String, String)>>> = Mutex::new(None);
fn categories() -> Vec<(String, String)> {
    CATEGORIES.lock().unwrap().get_or_insert_with(|| parse_categories(&std::fs::read_to_string(state_file("mistral-categories.txt")).unwrap_or_default())).clone()
}
pub fn parse_categories(text: &str) -> Vec<(String, String)> {
    text.lines().filter_map(|l| l.split_once('\t')).map(|(id, name)| (id.trim().to_string(), name.trim().to_string())).filter(|(id, name)| !id.is_empty() && !name.is_empty()).collect()
}
/// Put session `id` in category `name`, or in none.
fn set_category(id: &str, name: Option<&str>) {
    let mut list = categories();
    list.retain(|c| c.0 != id);
    if let Some(n) = name {
        list.push((id.to_string(), n.to_string()));
    }
    let _ = std::fs::write(state_file("mistral-categories.txt"), list.iter().map(|(i, n)| format!("{i}\t{n}")).collect::<Vec<_>>().join("\n"));
    *CATEGORIES.lock().unwrap() = Some(list);
}
/// The names in use, once each, A to Z without regard to case.
pub fn category_names(cats: &[(String, String)]) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    for (_, n) in cats {
        if !names.iter().any(|x| x.eq_ignore_ascii_case(n)) {
            names.push(n.clone());
        }
    }
    names.sort_by_key(|n| n.to_lowercase());
    names
}
/// A typed category name made fit to keep: one line, at most 32 characters; None when it is empty
/// or one of the sidebar's own headings (two groups with one name could not be told apart).
pub fn clean_category(name: &str) -> Option<String> {
    let n: String = name.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(32).collect();
    let taken = ["Pinned", AGENT_RUNS, "Archived"].iter().chain(TIME_GROUPS.iter()).any(|g| g.eq_ignore_ascii_case(&n));
    (!n.is_empty() && !taken).then_some(n)
}

/// A session row being dragged: (its index, where the button went down, has it moved far enough to
/// be a drag and not a click).
static DRAG_SES: Mutex<Option<(usize, f32, f32, bool)>> = Mutex::new(None);

#[derive(Debug, PartialEq)]
pub enum Drop { Category(String), NoCategory, Pin, Nothing }

/// What dropping a session on the group called `group` means: into that category, pinned, or (a
/// time heading) back among the dated sessions with no category and no pin. Agent runs and
/// Archived take nothing.
pub fn drop_on(group: &str, categories: &[String]) -> Drop {
    if let Some(c) = categories.iter().find(|c| c.eq_ignore_ascii_case(group)) {
        Drop::Category(c.clone())
    } else if group == "Pinned" {
        Drop::Pin
    } else if TIME_GROUPS.contains(&group) {
        Drop::NoCategory
    } else {
        Drop::Nothing
    }
}

/// Session `from` was dropped at (x, y): on a group's heading or on one of its sessions.
unsafe fn drop_session(from: usize, x: f32, y: f32) {
    let sessions = SESSIONS.lock().unwrap().clone();
    let Some(id) = sessions.get(from).map(|s| s.id.clone()) else { return };
    let group = match hit(x, y) {
        Some(Act::Fold(k)) => UI.with(|u| u.borrow().group_names.get(k).cloned()),
        Some(Act::Session(j) | Act::RowMenu(j)) if j != from => grouped(&sessions, &pins(), "").into_iter().find(|g| g.1.contains(&j)).map(|g| g.0),
        _ => None,
    };
    let Some(group) = group else { return };
    let pinned = pins().contains(&id);
    match drop_on(&group, &category_names(&categories())) {
        Drop::Category(c) => {
            set_category(&id, Some(&c));
            if pinned { toggle_pin(&id); } // a pinned session is listed under Pinned, not its category
        }
        Drop::NoCategory => {
            set_category(&id, None);
            if pinned { toggle_pin(&id); }
        }
        Drop::Pin => if !pinned { toggle_pin(&id) },
        Drop::Nothing => {}
    }
}

/// Sessions archived from this window (Vibe keeps them; they are only out of the list).
static ARCHIVED: Mutex<Option<Vec<String>>> = Mutex::new(None);
fn archived_file() -> std::path::PathBuf {
    pins_file().with_file_name("mistral-archived.txt")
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
    if cwd.eq_ignore_ascii_case(&home) {
        return "Home".into();
    }
    // the last folder's name; a drive's root ("E:\") is named by the drive
    cwd.rsplit(['\\', '/']).find(|p| !p.is_empty()).unwrap_or(if cwd.is_empty() { "No folder" } else { cwd }).to_string()
}

// ======================= window =======================

unsafe fn paint(hwnd: HWND) {
    let t0 = std::time::Instant::now();
    paint_inner(hwnd);
    crate::flyout::paint_log("mistral", t0);
}

unsafe fn paint_inner(hwnd: HWND) {
    let mut ps = PAINTSTRUCT::default();
    let _ = BeginPaint(hwnd, &mut ps);
    let mut rc = RECT::default();
    let _ = GetClientRect(hwnd, &mut rc);
    let dpi = eff_dpi(hwnd);
    let maximized = IsZoomed(hwnd).as_bool();
    UI.with(|u| {
        let mut ui = u.borrow_mut();
        if ui.gfx.is_none() {
            ui.gfx = make_gfx(Some(hwnd)).ok();
        }
        let Some((rt, hrt)) = ui.gfx.as_ref().map(|g| (g.rt.clone(), g.hwnd_rt.clone())) else { return };
        if let Some(h) = &hrt {
            let _ = h.Resize(&D2D_SIZE_U { width: rc.right.max(1) as u32, height: rc.bottom.max(1) as u32 });
        }
        rt.SetDpi(dpi, dpi);
        rt.BeginDraw();
        let _ = draw(&mut ui, rc.right as f32 * 96.0 / dpi, rc.bottom as f32 * 96.0 / dpi, maximized);
        // the GPU was reset (driver update, sleep): everything is made again on the next frame
        if rt.EndDraw(None, None).is_err_and(|e| e.code() == D2DERR_RECREATE_TARGET) {
            ui.gfx = None;
            ui.items_key = None;
            let _ = InvalidateRect(Some(hwnd), None, false);
        }
    });
    let _ = EndPaint(hwnd, &ps);
}

unsafe fn place_edit(hwnd: HWND) {
    let mut rc = RECT::default();
    let _ = GetClientRect(hwnd, &mut rc);
    let s = eff_dpi(hwnd) / 96.0;
    let (cw, ch) = (rc.right as f32 / s, rc.bottom as f32 / s);
    let (right, term) = UI.with(|u| {
        let u = u.borrow();
        (match u.pane { Some(_) => pane_w(cw), None if u.panel => right_w(), None => 0.0 }, u.pane == Some(Pane::Terminal))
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
    let top = ch - BOTTOM + 14.0;
    // a page (Skills, Agents) has no message box, as in the app
    let shown = if PAGE.load(Relaxed) != 0 { SWP_HIDEWINDOW } else { SWP_SHOWWINDOW };
    let _ = SetWindowPos(e, None, ((x0 + 1.0) * s) as i32, (top * s) as i32, ((width - 2.0) * s) as i32, ((COMPOSER_H - 62.0) * s) as i32, SWP_NOZORDER | shown);
}

static EDIT_PROC: AtomicIsize = AtomicIsize::new(0);
/// What the empty message box says.
const PLACEHOLDER: &str = "Ask Mistral anything  \u{00B7}  / for commands and skills  \u{00B7}  @ for files";

/// The list above the message box while typing "/command" or "@file": which row is picked, and
/// whether Esc put it away (until the text changes).
static SUG_SEL: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
static SUG_OFF: AtomicBool = AtomicBool::new(false);

/// What the box's text asks to complete: "/na" at the start (commands and skills), or a last word
/// "@pa" (files of the folder). (the token, the matches as (label, what it is)), best first, at most 8.
/// ponytail: the token is read at the end of the text, not at the caret.
pub fn suggestions(text: &str, commands: &[(String, String)], files: &[String]) -> Option<(String, Vec<(String, String)>)> {
    let rank = |label: &str, q: &str| { let l = label.to_lowercase(); if l.starts_with(q) { 0 } else if l.contains(q) { 1 } else { 2 } };
    if let Some(q) = text.strip_prefix('/').filter(|q| !q.contains(char::is_whitespace)) {
        let ql = q.to_lowercase();
        let mut v: Vec<(String, String)> = commands.iter().filter(|c| rank(&c.0, &ql) < 2).map(|c| (format!("/{}", c.0), c.1.clone())).collect();
        v.sort_by_key(|c| rank(&c.0[1..], &ql));
        v.truncate(8);
        return (!v.is_empty()).then(|| (text.to_string(), v));
    }
    let last = text.rsplit(char::is_whitespace).next().unwrap_or("");
    let q = last.strip_prefix('@').filter(|q| !q.starts_with('"'))?;
    let ql = q.to_lowercase();
    let mut v: Vec<(String, String)> = files.iter().filter(|f| rank(f, &ql) < 2).map(|f| (format!("@{f}"), String::new())).collect();
    v.sort_by_key(|f| (rank(&f.0[1..], &ql), f.0.len()));
    v.truncate(8);
    (!v.is_empty()).then(|| (last.to_string(), v))
}

/// The text with its token replaced by a picked suggestion (and a space after it).
pub fn complete(text: &str, token: &str, label: &str) -> String {
    let label = match label.strip_prefix('@') { Some(p) if p.contains(' ') => format!("@\"{p}\""), _ => label.to_string() };
    // the text may have changed since the list was made: then there is no token to replace, only to add after
    format!("{}{label} ", text.strip_suffix(token).unwrap_or(text))
}

/// The commands and skills, and the folder's files, the list picks from (files read once per folder).
fn suggestion_sources() -> (Vec<(String, String)>, Vec<String>) {
    static FILES: Mutex<Option<(String, Vec<String>)>> = Mutex::new(None);
    let folder = settings().folder;
    let disk: Vec<(String, String)> = skills(&folder).into_iter().map(|s| (s.0, s.1)).collect();
    let cmds = slash_commands(&COMMANDS.lock().unwrap(), &disk);
    let mut f = FILES.lock().unwrap();
    if f.as_ref().is_none_or(|x| x.0 != folder) {
        *f = Some((folder.clone(), mention_list(std::path::Path::new(&folder), 600)));
    }
    (cmds, f.as_ref().map(|x| x.1.clone()).unwrap_or_default())
}

/// The suggestions for the message box as it is now (None when hidden).
unsafe fn current_suggestions() -> Option<(String, Vec<(String, String)>)> {
    if SUG_OFF.load(Relaxed) {
        return None;
    }
    let text = edit_text(HWND(EDIT.load(Relaxed) as *mut c_void));
    if !(text.starts_with('/') || text.contains('@')) {
        return None; // nothing to read from disk for ordinary typing
    }
    let (cmds, files) = suggestion_sources();
    suggestions(&text, &cmds, &files)
}

/// Put the picked suggestion into the box.
unsafe fn take_suggestion(k: usize) {
    let e = HWND(EDIT.load(Relaxed) as *mut c_void);
    let Some((token, list)) = current_suggestions() else { return };
    let Some((label, _)) = list.get(k) else { return };
    let t = complete(&edit_text(e), &token, label);
    let _ = SetWindowTextW(e, &windows::core::HSTRING::from(t.as_str()));
    let n = t.encode_utf16().count();
    SendMessageW(e, EM_SETSEL, Some(WPARAM(n)), Some(LPARAM(n as isize)));
    SUG_SEL.store(0, Relaxed);
    let _ = SetFocus(Some(e));
    if let Ok(p) = GetParent(e) { let _ = InvalidateRect(Some(p), None, false); }
}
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

/// The slash menu: /clear (a new conversation, handled here), then Vibe's commands and skills for the
/// session (before a session exists: the skills on disk).
pub fn slash_commands(vibe: &[(String, String)], skills: &[(String, String)]) -> Vec<(String, String)> {
    let mut v = vec![("clear".to_string(), "Start a new conversation".to_string())];
    for (n, h) in if vibe.is_empty() { skills } else { vibe } {
        if !v.iter().any(|x| &x.0 == n) {
            v.push((n.clone(), h.chars().take(70).collect()));
        }
    }
    v
}

/// Typing '/' into an empty box opens the command list, like the app; the pick goes into the box.
unsafe fn slash_menu(edit: HWND) -> bool {
    let disk: Vec<(String, String)> = skills(&settings().folder).into_iter().map(|s| (s.0, s.1)).collect();
    let list: Vec<String> = slash_commands(&COMMANDS.lock().unwrap(), &disk).into_iter().map(|(n, h)| if h.is_empty() { n } else { format!("{n}\t{h}") }).collect();
    let items: Vec<crate::menu::Item> = list.iter().enumerate().map(|(k, n)| crate::menu::Item::new(k as u32 + 1, 0, &format!("/{n}"))).collect();
    let list: Vec<String> = list.into_iter().map(|n| n.split('\t').next().unwrap_or("").to_string()).collect();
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
    let path = std::env::temp_dir().join(format!("mistral-paste-{:02}{:02}{:02}{:03}.png", t.wHour, t.wMinute, t.wSecond, t.wMilliseconds));
    let ok = bmp.is_ok_and(|b| crate::snip::save_png_at(b, &path).is_ok());
    let _ = CloseClipboard();
    if ok {
        let mention = format!("@\"{}\" ", path.display());
        SendMessageW(edit, EM_REPLACESEL, Some(WPARAM(1)), Some(LPARAM(windows::core::HSTRING::from(mention.as_str()).as_ptr() as isize)));
    }
    ok
}

unsafe extern "system" fn edit_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if msg == WM_SETFOCUS {
        TERM_FOCUS.store(false, Relaxed);
    }
    // the suggestion list: Up / Down pick, Tab or Enter put it in, Esc puts the list away
    if msg == WM_KEYDOWN && matches!(VIRTUAL_KEY(wp.0 as u16), VK_UP | VK_DOWN | VK_TAB | VK_RETURN | VK_ESCAPE) && GetKeyState(VK_SHIFT.0 as i32) >= 0 {
        if let Some((_, list)) = current_suggestions() {
            let n = list.len();
            let sel = SUG_SEL.load(Relaxed).min(n - 1);
            let text = edit_text(hwnd);
            match VIRTUAL_KEY(wp.0 as u16) {
                VK_UP => SUG_SEL.store((sel + n - 1) % n, Relaxed),
                VK_DOWN => SUG_SEL.store((sel + 1) % n, Relaxed),
                VK_ESCAPE => SUG_OFF.store(true, Relaxed),
                // Enter on a command already typed in full sends it
                VK_RETURN if text.trim() == list[sel].0 => {
                    submit(hwnd);
                    return LRESULT(0);
                }
                _ => take_suggestion(sel),
            }
            if let Ok(p) = GetParent(hwnd) { let _ = InvalidateRect(Some(p), None, false); }
            return LRESULT(0);
        }
    }
    if msg == WM_CHAR && (wp.0 == 9 || wp.0 == 13 || wp.0 == 27) && current_suggestions().is_some() {
        return LRESULT(0);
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
        cycle_mode();
        if let Ok(p) = GetParent(hwnd) { let _ = InvalidateRect(Some(p), None, false); }
        return LRESULT(0);
    }
    // 1-9 in an empty box answers the card waiting for you (Esc turns it down)
    let waiting = || LOG.lock().unwrap().iter().rposition(|e| e.kind == Kind::Permission);
    if msg == WM_CHAR && (0x31..=0x39).contains(&wp.0) && GetWindowTextLengthW(hwnd) == 0 {
        if let Some(i) = waiting() {
            pick_option(i, wp.0 - 0x31);
            return LRESULT(0);
        }
    }
    if msg == WM_KEYDOWN && wp.0 == VK_ESCAPE.0 as usize {
        if let Some(i) = waiting() {
            answer(i, false);
            return LRESULT(0);
        }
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
        let mut t: Vec<u16> = PLACEHOLDER.encode_utf16().collect();
        let mut rc = RECT::default();
        let _ = GetClientRect(hwnd, &mut rc);
        DrawTextW(dc, &mut t, &mut rc, DT_SINGLELINE | DT_TOP | DT_NOPREFIX);
        SelectObject(dc, old);
        ReleaseDC(Some(hwnd), dc);
    }
    if msg == WM_SETFOCUS || msg == WM_KILLFOCUS || msg == WM_CHAR {
        let _ = InvalidateRect(Some(hwnd), None, true);
    }
    // the text changed: the suggestion list follows it
    if msg == WM_CHAR || msg == WM_PASTE || msg == WM_SETTEXT || (msg == WM_KEYDOWN && matches!(wp.0, 0x08 | 0x2E)) {
        SUG_OFF.store(false, Relaxed);
        SUG_SEL.store(0, Relaxed);
        if let Ok(p) = GetParent(hwnd) { let _ = InvalidateRect(Some(p), None, false); }
    }
    r
}

unsafe fn edit_text(e: HWND) -> String {
    let n = GetWindowTextLengthW(e);
    let mut buf = vec![0u16; n as usize + 1];
    GetWindowTextW(e, &mut buf);
    String::from_utf16_lossy(&buf[..n as usize])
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
    // a question waiting for typed text: this is the answer
    if !text.trim().is_empty() && answer_typed(&text) {
        let _ = SetWindowTextW(edit, w!(""));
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
/// Another window: its own process (own Vibe), like the app's File > New window.
pub fn new_window() {
    if let Ok(exe) = std::env::current_exe() {
        if let Ok(c) = std::process::Command::new(exe).args(["--mistral", settings().folder.as_str()]).spawn() {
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
            Kind::Assistant if !e.text.is_empty() => out.push_str(&format!("## Mistral\n\n{}\n\n", e.text.trim())),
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

/// The page shown over the conversation (0 none, 2 Skills and connectors, 3 Agents and loops), what
/// each of its buttons and rows does, how far it is scrolled, and how tall it was last drawn.
static PAGE: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);
static PAGE_ACTS: Mutex<Vec<PageAct>> = Mutex::new(Vec::new());
static PAGE_SCROLL: Mutex<f32> = Mutex::new(0.0);
static PAGE_H: Mutex<f32> = Mutex::new(0.0);

/// What a page's button or row does when clicked.
#[derive(Clone, Debug, PartialEq)]
enum PageAct {
    Open(String),
    NewSkill,
    NewAgent,
    RunAgent(String),
    DeleteAgent(String),
    AddMcp,
    RemoveMcp(String),
    ToggleMcp(String, bool),
    Cloud(String, &'static str),
    CloudRefresh,
    NewLoop,
    DeleteLoop(String),
    RestartVibe,
    Computer(bool), // mouse and keyboard control on / off
}

/// A file opened for reading or editing: its own app, else Notepad (Vibe's .toml and .md files often have none).
unsafe fn open_file(path: &str) {
    use windows::Win32::UI::Shell::ShellExecuteW;
    let r = ShellExecuteW(None, w!("open"), &windows::core::HSTRING::from(path), PCWSTR::null(), PCWSTR::null(), SW_SHOWNORMAL);
    if (r.0 as isize) <= 32 {
        ShellExecuteW(None, w!("open"), w!("notepad.exe"), &windows::core::HSTRING::from(format!("\"{path}\"")), PCWSTR::null(), SW_SHOWNORMAL);
    }
}

// ---------- agents ----------

/// A file or service name as a label: "github_app" -> "Github app", "test-writer" -> "Test writer".
pub fn pretty(name: &str) -> String {
    cap(&name.replace(['_', '-'], " "))
}

/// One agent Vibe knows: built in, yours (~/.vibe/agents) or the folder's (.vibe/agents).
#[derive(Clone, Debug, PartialEq)]
pub struct AgentInfo {
    pub name: String,
    pub title: String,
    pub desc: String,
    pub sub: bool,     // a subagent Mistral can delegate to (else a mode you switch to)
    pub file: String,  // "" when built in
}

/// `key = "value"` (or 'value') on one line of TOML.
pub fn toml_value(text: &str, key: &str) -> Option<String> {
    text.lines().map(str::trim).find_map(|l| {
        let (k, v) = l.split_once('=')?;
        (k.trim() == key).then(|| v.trim().trim_matches(['"', '\'']).replace("\\\"", "\""))
    })
}

pub fn agent_from_toml(name: &str, text: &str, file: &str) -> AgentInfo {
    AgentInfo {
        name: name.to_string(),
        title: toml_value(text, "display_name").unwrap_or_else(|| pretty(name)),
        desc: toml_value(text, "description").unwrap_or_default(),
        sub: toml_value(text, "agent_type").as_deref() == Some("subagent"),
        file: file.to_string(),
    }
}

fn agent_list(folder: &str) -> Vec<AgentInfo> {
    let mut v = vec![AgentInfo { name: "explore".into(), title: "Explore".into(), desc: "Built in: searches and reads the codebase, never edits".into(), sub: true, file: String::new() }];
    for d in [vibe_home().join("agents"), std::path::Path::new(folder).join(".vibe").join("agents")] {
        let mut files: Vec<std::path::PathBuf> = std::fs::read_dir(d).into_iter().flatten().flatten().map(|e| e.path()).filter(|p| p.extension().is_some_and(|x| x == "toml")).collect();
        files.sort();
        for p in files {
            let name = p.file_stem().unwrap_or_default().to_string_lossy().into_owned();
            if !v.iter().any(|a| a.name == name) {
                v.push(agent_from_toml(&name, &std::fs::read_to_string(&p).unwrap_or_default(), &p.display().to_string()));
            }
        }
    }
    v
}

/// A name as a file name: lower case, words joined by "-", nothing else.
pub fn slug(s: &str) -> String {
    let t: String = s.trim().to_lowercase().chars().map(|c| if c.is_ascii_alphanumeric() || c == '_' { c } else { '-' }).collect();
    t.split('-').filter(|p| !p.is_empty()).collect::<Vec<_>>().join("-")
}

/// A new agent file as Vibe reads it. `tools`: None = every tool.
pub fn agent_toml(title: &str, desc: &str, sub: bool, tools: Option<&[&str]>, instructions: &str) -> String {
    let q = |s: &str| s.replace('\\', "\\\\").replace('"', "\\\"");
    let mut t = format!("display_name = \"{}\"\ndescription = \"{}\"\nagent_type = \"{}\"\n", q(title), q(desc), if sub { "subagent" } else { "agent" });
    if let Some(tools) = tools {
        t += &format!("enabled_tools = [{}]\n", tools.iter().map(|x| format!("\"{x}\"")).collect::<Vec<_>>().join(", "));
    }
    t += &format!("instructions = \"\"\"\n{}\n\"\"\"\n", instructions.replace("\"\"\"", "\"\""));
    t
}

/// The new-agent form: name, what it does, subagent or mode, its tools; written to ~/.vibe/agents.
unsafe fn new_agent(hwnd: HWND) {
    use crate::menu::Item;
    let Some(title) = crate::dialog::ask_text(Some(hwnd), "New agent", "Its name, e.g. \"Test writer\".", "", "Next").map(|s| s.trim().to_string()).filter(|s| !s.is_empty()) else { return };
    let name = slug(&title);
    let file = vibe_home().join("agents").join(format!("{name}.toml"));
    if name.is_empty() || file.exists() {
        crate::dialog::ask(Some(hwnd), "New agent", &format!("An agent called \u{201c}{name}\u{201d} exists already."), &["OK"], 0);
        return;
    }
    let Some(desc) = crate::dialog::ask_text(Some(hwnd), "New agent", "What it does, in one line. Mistral reads this to decide when to use it.", "", "Next") else { return };
    let mut pt = POINT::default();
    let _ = GetCursorPos(&mut pt);
    let kind = crate::menu::pick(hwnd, vec![
        Item { enabled: false, ..Item::new(99, 0, "How it is used") },
        Item::new(1, 0, "Subagent\tMistral delegates tasks to it"),
        Item::new(2, 0, "Mode\tYou switch to it in the Mode picker"),
    ], pt.x, pt.y);
    let Some(kind) = kind.filter(|k| *k == 1 || *k == 2) else { return };
    const READ: [&str; 6] = ["read_file", "grep", "skill", "web_search", "web_fetch", "todo"];
    const EDIT: [&str; 10] = ["read_file", "grep", "skill", "web_search", "web_fetch", "todo", "write_file", "edit", "bash", "ask_user_question"];
    let tools = crate::menu::pick(hwnd, vec![
        Item { enabled: false, ..Item::new(99, 0, "What it may do") },
        Item::new(1, 0, "Read only\tRead, search, look things up"),
        Item::new(2, 0, "Read and change\tAlso edit files and run commands"),
        Item::new(3, 0, "Everything\tEvery tool, MCP servers too"),
    ], pt.x, pt.y);
    let tools: Option<&[&str]> = match tools { Some(1) => Some(&READ), Some(2) => Some(&EDIT), Some(3) => None, _ => return };
    let text = agent_toml(&title, &desc, kind == 1, tools, "Describe how this agent works: what to do, in what order, and what to report back.");
    let _ = std::fs::create_dir_all(file.parent().unwrap());
    match std::fs::write(&file, text) {
        Ok(_) => {
            LOG.lock().unwrap().push(Entry::new(Kind::Info, format!("Created the {title} agent. Its instructions are open in your editor; new sessions can use it (or Restart Vibe).")));
            open_file(&file.display().to_string());
        }
        Err(e) => LOG.lock().unwrap().push(Entry::new(Kind::Info, format!("Couldn't create the agent: {e}"))),
    }
    notify();
}

/// Give a subagent a task: Mistral delegates it with Vibe's task tool and reports back.
unsafe fn run_agent(hwnd: HWND, name: &str) {
    let Some(task) = crate::dialog::ask_text(Some(hwnd), &format!("Run the {name} agent"), "What should it do?", "", "Run").map(|s| s.trim().to_string()).filter(|s| !s.is_empty()) else { return };
    PAGE.store(0, Relaxed);
    UI.with(|u| u.borrow_mut().stick = true);
    send(format!("Use the task tool to delegate this to the \"{name}\" subagent, then tell me what it found:\n\n{task}"));
}

/// The + menu's "Run an agent": the subagents, then the task.
unsafe fn pick_agent_to_run(hwnd: HWND) {
    use crate::menu::Item;
    let list: Vec<AgentInfo> = agent_list(&settings().folder).into_iter().filter(|a| a.sub).collect();
    let mut items = vec![Item { enabled: false, ..Item::new(999, 0, "Run an agent") }];
    items.extend(list.iter().enumerate().map(|(k, a)| Item::new(k as u32 + 1, 0, &format!("{}\t{}", a.title, a.desc.chars().take(48).collect::<String>()))));
    let mut pt = POINT::default();
    let _ = GetCursorPos(&mut pt);
    if let Some(a) = crate::menu::pick_up(hwnd, items, pt.x - 12, pt.y - 14).and_then(|k| list.get((k as usize).wrapping_sub(1))) {
        run_agent(hwnd, &a.name.clone());
    }
}

// ---------- local MCP servers (config.toml) ----------

/// Where each [[mcp_servers]] table starts and ends (line indexes, end exclusive), with its name.
fn mcp_blocks(lines: &[&str]) -> Vec<(usize, usize, String)> {
    let mut v = Vec::new();
    let mut i = 0;
    while i < lines.len() {
        if lines[i].trim() == "[[mcp_servers]]" {
            let mut j = i + 1;
            while j < lines.len() && !(lines[j].trim_start().starts_with('[') && !lines[j].trim_start().starts_with("[mcp_servers.")) {
                j += 1;
            }
            let name = lines[i..j].iter().find_map(|l| toml_value(l, "name")).unwrap_or_default();
            v.push((i, j, name));
            i = j;
        } else {
            i += 1;
        }
    }
    v
}

/// config.toml with a new server: a command line (stdio) or an http(s) address.
pub fn mcp_add(toml: &str, name: &str, target: &str) -> String {
    let q = |s: &str| s.replace('\\', "\\\\").replace('"', "\\\"");
    let block = if target.starts_with("http://") || target.starts_with("https://") {
        format!("[[mcp_servers]]\nname = \"{}\"\ntransport = \"streamable-http\"\nurl = \"{}\"\n", q(name), q(target))
    } else {
        format!("[[mcp_servers]]\nname = \"{}\"\ntransport = \"stdio\"\ncommand = \"{}\"\n", q(name), q(target))
    };
    format!("{}\n\n{block}", toml.trim_end())
}

/// The MCP server name of Mistral Code's own mouse-and-keyboard tools.
const COMPUTER: &str = "computer";

/// The program Vibe starts for mouse and keyboard control: a copy of this one kept beside its other
/// files (so rebuilding or moving the app never fights Vibe over a running file).
fn computer_exe() -> Result<String, String> {
    let to = state_file("computer-mcp.exe");
    let me = std::env::current_exe().map_err(|e| e.to_string())?;
    if std::fs::copy(&me, &to).is_err() && !to.exists() {
        return Err("couldn't copy the program for it".into());
    }
    Ok(to.display().to_string())
}

/// config.toml with a stdio server whose command is given as separate words (paths with backslashes
/// or spaces stay whole).
pub fn mcp_add_list(toml: &str, name: &str, cmd: &[&str]) -> String {
    let q = |s: &str| s.replace('\\', "\\\\").replace('"', "\\\"");
    let words = cmd.iter().map(|w| format!("\"{}\"", q(w))).collect::<Vec<_>>().join(", ");
    let base = mcp_remove(toml, name).unwrap_or_else(|| toml.to_string());
    format!("{}\n\n[[mcp_servers]]\nname = \"{}\"\ntransport = \"stdio\"\ncommand = [{words}]\n", base.trim_end(), q(name))
}

/// config.toml without the server `name` (None when it is not there).
pub fn mcp_remove(toml: &str, name: &str) -> Option<String> {
    let lines: Vec<&str> = toml.lines().collect();
    let (a, b, _) = mcp_blocks(&lines).into_iter().find(|x| x.2 == name)?;
    let mut out: Vec<&str> = lines[..a].to_vec();
    out.extend_from_slice(&lines[b..]);
    Some(out.join("\n").trim_end().to_string() + "\n")
}

/// config.toml with the server `name` switched off (`disabled = true`) or on.
pub fn mcp_set_disabled(toml: &str, name: &str, off: bool) -> Option<String> {
    let lines: Vec<&str> = toml.lines().collect();
    let (a, b, _) = mcp_blocks(&lines).into_iter().find(|x| x.2 == name)?;
    let mut block: Vec<String> = lines[a..b].iter().filter(|l| toml_value(l, "disabled").is_none()).map(|l| l.to_string()).collect();
    if off {
        let at = block.iter().position(|l| toml_value(l, "name").is_some()).map_or(1, |k| k + 1);
        block.insert(at, "disabled = true".into());
    }
    let mut out: Vec<String> = lines[..a].iter().map(|l| l.to_string()).collect();
    out.extend(block);
    out.extend(lines[b..].iter().map(|l| l.to_string()));
    Some(out.join("\n").trim_end().to_string() + "\n")
}

/// The servers switched off in config.toml.
pub fn mcp_disabled(toml: &str) -> Vec<String> {
    let lines: Vec<&str> = toml.lines().collect();
    mcp_blocks(&lines).into_iter().filter(|(a, b, _)| lines[*a..*b].iter().any(|l| toml_value(l, "disabled").as_deref() == Some("true"))).map(|x| x.2).collect()
}

/// Change Vibe's config.toml (a copy of the old one is kept beside it), then restart Vibe so it applies.
fn edit_config(f: impl FnOnce(&str) -> Option<String>) -> Result<(), String> {
    let path = vibe_home().join("config.toml");
    let old = std::fs::read_to_string(&path).unwrap_or_default();
    let new = f(&old).ok_or("That server isn't in Vibe's config.toml.")?;
    let _ = std::fs::write(path.with_file_name("config.toml.bak-mistral-code"), &old);
    std::fs::write(&path, new).map_err(|e| e.to_string())?;
    restart_vibe();
    Ok(())
}

unsafe fn add_mcp(hwnd: HWND) {
    let Some(target) = crate::dialog::ask_text(Some(hwnd), "Add an MCP server", "Its command line (e.g. npx -y @modelcontextprotocol/server-filesystem C:\\work) or its https:// address.", "", "Next").map(|s| s.trim().to_string()).filter(|s| !s.is_empty()) else { return };
    let guess = target.split(['/', ' ', '\\']).filter(|p| !p.is_empty() && !p.starts_with('-') && !p.contains(':')).last().unwrap_or("server").split('@').next().unwrap_or("server").replace("server-", "");
    let Some(name) = crate::dialog::ask_text(Some(hwnd), "Add an MCP server", "A short name for it.", &slug(&guess), "Add").map(|s| slug(&s)).filter(|s| !s.is_empty()) else { return };
    let exists = folder_connectors(&settings().folder).iter().any(|c| c.0 == name);
    let r = if exists { Err(format!("There is a server called {name} already.")) } else { edit_config(|t| Some(mcp_add(t, &name, &target))) };
    LOG.lock().unwrap().push(Entry::new(Kind::Info, match r { Ok(_) => format!("Added the {name} MCP server. Vibe is restarting to start it."), Err(e) => format!("Couldn't add it: {e}") }));
    notify();
}

// ---------- Vibe's cloud connectors and loops (they need the open session) ----------

/// connectors/list for the open session: (its id, Vibe's answer).
static CLOUD: Mutex<Option<(String, serde_json::Value)>> = Mutex::new(None);
/// loops/list for the open session: (its id, [(id, prompt, every n seconds)]).
static LOOPS: Mutex<Option<(String, Vec<(String, String, u64)>)>> = Mutex::new(None);

/// The open session, when Vibe has it loaded (cloud connectors and loops live in it).
fn live_session() -> Option<String> {
    settings().session.filter(|id| LOADED.lock().unwrap().contains(id))
}

/// Read cloud connectors and loops for the open session again, in the background (once per session
/// unless `force`).
fn fetch_abilities(force: bool) {
    let Some(sid) = live_session() else { return };
    let have = CLOUD.lock().unwrap().as_ref().is_some_and(|c| c.0 == sid) && LOOPS.lock().unwrap().as_ref().is_some_and(|c| c.0 == sid);
    if have && !force {
        return;
    }
    *CLOUD.lock().unwrap() = Some((sid.clone(), serde_json::json!({ "loading": true })));
    std::thread::spawn(move || {
        let c = call("_connectors/list", serde_json::json!({ "sessionId": sid })).unwrap_or_else(|e| serde_json::json!({ "error": e }));
        *CLOUD.lock().unwrap() = Some((sid.clone(), c));
        let l = call("_loops/list", serde_json::json!({ "sessionId": sid })).map(|r| loops_of(&r)).unwrap_or_default();
        *LOOPS.lock().unwrap() = Some((sid, l));
        notify();
    });
}

pub fn loops_of(r: &serde_json::Value) -> Vec<(String, String, u64)> {
    r["loops"].as_array().into_iter().flatten().filter_map(|l| Some((l["id"].as_str()?.to_string(), l["prompt"].as_str().unwrap_or("").to_string(), l["interval_seconds"].as_u64().unwrap_or(0)))).collect()
}

/// "every 10 min", "every 2 h" ...
pub fn every(secs: u64) -> String {
    match secs {
        0 => "scheduled".into(),
        s if s % 3600 == 0 => format!("every {} h", s / 3600),
        s if s % 60 == 0 => format!("every {} min", s / 60),
        s => format!("every {s} s"),
    }
}

/// A cloud connector's state, in words.
pub fn reach_label(c: &serde_json::Value) -> &'static str {
    if c["enabled"] == false {
        return "Off";
    }
    match c["reachability"].as_str().unwrap_or("") {
        "connected" => "Connected",
        "needs_auth" => "Needs sign-in",
        "needs_setup" => "Needs setup by an admin",
        "needs_connect" => "Not connected",
        "unavailable" => "Unavailable",
        _ => "Checking\u{2026}",
    }
}

/// Act on a cloud connector: connect, sign in (opens the browser), turn on / off, check again.
fn cloud_act(name: String, op: &'static str) {
    let Some(sid) = live_session() else { return };
    std::thread::spawn(move || {
        let r = match op {
            "auth" => call("_connectors/authUrl", serde_json::json!({ "sessionId": sid, "name": name })).map(|r| {
                if let Some(u) = r["url"].as_str().filter(|u| safe_link(u)) {
                    unsafe {
                        let _ = windows::Win32::System::Com::CoInitializeEx(None, windows::Win32::System::Com::COINIT_APARTMENTTHREADED);
                        windows::Win32::UI::Shell::ShellExecuteW(None, w!("open"), &windows::core::HSTRING::from(u), PCWSTR::null(), PCWSTR::null(), SW_SHOWNORMAL);
                    }
                }
                serde_json::Value::Null
            }),
            "connect" => call("_connectors/connect", serde_json::json!({ "sessionId": sid, "name": name })),
            "on" | "off" => call("_connectors/toggle", serde_json::json!({ "sessionId": sid, "name": name, "disabled": op == "off" })),
            _ => call("_connectors/refresh", serde_json::json!({ "sessionId": sid, "names": [name] })),
        };
        match r {
            Ok(v) if v["connectors"].is_array() => *CLOUD.lock().unwrap() = Some((sid, v)),
            Ok(_) => {}
            Err(e) => LOG.lock().unwrap().push(Entry::new(Kind::Info, format!("Connector {name}: {e}"))),
        }
        notify();
    });
}

unsafe fn new_loop(hwnd: HWND) {
    let Some(sid) = live_session() else {
        crate::dialog::ask(Some(hwnd), "Scheduled loops", "Loops run inside a session: open one, or send a first message, then add the loop.", &["OK"], 0);
        return;
    };
    let Some(interval) = crate::dialog::ask_text(Some(hwnd), "New loop", "How often it runs: e.g. 10m, 1h, 30s.", "10m", "Next").map(|s| s.trim().to_string()).filter(|s| !s.is_empty()) else { return };
    let Some(prompt) = crate::dialog::ask_text(Some(hwnd), "New loop", "What Mistral does each time (it runs in this session).", "", "Start").map(|s| s.trim().to_string()).filter(|s| !s.is_empty()) else { return };
    std::thread::spawn(move || {
        if let Err(e) = call("_loops/create", serde_json::json!({ "sessionId": sid, "interval": interval, "prompt": prompt })) {
            LOG.lock().unwrap().push(Entry::new(Kind::Info, format!("Couldn't start the loop: {e}")));
        }
        fetch_abilities(true);
    });
}

/// New skill: a SKILL.md template in ~/.vibe/skills/<name>, opened to fill in.
unsafe fn new_skill(hwnd: HWND) {
    let Some(title) = crate::dialog::ask_text(Some(hwnd), "New skill", "Its name, e.g. \"release notes\". It becomes /release-notes.", "", "Next").map(|s| s.trim().to_string()).filter(|s| !s.is_empty()) else { return };
    let name = slug(&title);
    let dir = vibe_home().join("skills").join(&name);
    if dir.join("SKILL.md").exists() {
        open_file(&dir.join("SKILL.md").display().to_string());
        return;
    }
    let Some(desc) = crate::dialog::ask_text(Some(hwnd), "New skill", "When Mistral should use it, in one line.", "", "Create") else { return };
    let text = format!("---\nname: {name}\ndescription: {}\n---\n\n# {title}\n\nSteps Mistral follows when this skill is used:\n\n1. \n", desc.trim());
    let _ = std::fs::create_dir_all(&dir);
    if std::fs::write(dir.join("SKILL.md"), text).is_ok() {
        open_file(&dir.join("SKILL.md").display().to_string());
        LOG.lock().unwrap().push(Entry::new(Kind::Info, format!("Created the /{name} skill. Fill in its steps in your editor; new sessions can use it.")));
        notify();
    }
}

/// A connector row's menu in the panel: turn it on or off, edit or remove it, restart Vibe.
unsafe fn connector_menu(hwnd: HWND, k: usize) {
    use crate::menu::Item;
    let list = folder_connectors(&settings().folder);
    let Some((name, kind)) = list.get(k).cloned() else { return };
    let off = mcp_disabled(&std::fs::read_to_string(vibe_home().join("config.toml")).unwrap_or_default()).contains(&name);
    let (state, _, why) = mcp_state(&name, off);
    let failed = state == "Failed";
    let mut items = vec![Item { enabled: false, ..Item::new(99, 0, &format!("{name}  \u{00B7}  {kind}  \u{00B7}  {state}")) }];
    if !why.is_empty() {
        let short: String = why.chars().take(90).collect();
        items.push(Item { enabled: false, ..Item::new(98, 0, &short) });
    }
    items.push(Item::new(1, 0, if off { "Turn on" } else { "Turn off" }));
    if failed {
        items.push(Item::new(2, 0, "Restart Vibe and try again"));
    }
    items.push(Item::new(3, 0, "Edit in Vibe's config file"));
    items.push(Item::new(4, 0, "All skills and connectors..."));
    items.push(Item::sep());
    items.push(Item::new(5, 0, "Remove..."));
    let mut pt = POINT::default();
    let _ = GetCursorPos(&mut pt);
    match crate::menu::pick(hwnd, items, pt.x, pt.y) {
        Some(1) => page_act(hwnd, PageAct::ToggleMcp(name, !off)),
        Some(2) => restart_vibe(),
        Some(3) => open_file(&vibe_home().join("config.toml").display().to_string()),
        Some(4) => {
            *PAGE_SCROLL.lock().unwrap() = 0.0;
            PAGE.store(2, Relaxed);
        }
        Some(5) => page_act(hwnd, PageAct::RemoveMcp(name)),
        _ => {}
    }
}

/// The folder row's menu: the folders you worked in lately, another folder, open it elsewhere.
unsafe fn folder_menu(hwnd: HWND) {
    use crate::menu::Item;
    let cur = settings().folder;
    let mut recent: Vec<String> = Vec::new();
    for s in SESSIONS.lock().unwrap().iter() {
        if !s.cwd.is_empty() && !s.cwd.eq_ignore_ascii_case(&cur) && !recent.iter().any(|r| r.eq_ignore_ascii_case(&s.cwd)) && std::path::Path::new(&s.cwd).is_dir() {
            recent.push(s.cwd.clone());
        }
        if recent.len() == 8 { break; }
    }
    let mut items = vec![Item { enabled: false, ..Item::new(99, 0, "Work in") }];
    items.extend(recent.iter().enumerate().map(|(k, f)| Item::new(10 + k as u32, 0xE8B7, &format!("{}\t{}", folder_label(f), f))));
    items.push(Item::new(1, 0xE8DA, "Choose a folder..."));
    items.push(Item::sep());
    items.push(Item::new(2, 0xEC50, "Open in File Explorer"));
    items.push(Item::new(3, 0xE756, "Open a terminal here"));
    items.push(Item::new(4, 0xE8C8, "Copy its path"));
    let mut pt = POINT::default();
    let _ = GetCursorPos(&mut pt);
    match crate::menu::pick(hwnd, items, pt.x, pt.y) {
        Some(k @ 10..=17) => {
            if let Some(f) = recent.get(k as usize - 10) {
                new_session(Some(f.clone()));
                remember_folder(f);
            }
        }
        Some(1) => {
            if let Some(f) = pick(hwnd, true) {
                remember_folder(&f);
                new_session(Some(f));
            }
        }
        Some(2) => _ = windows::Win32::UI::Shell::ShellExecuteW(None, w!("open"), w!("explorer.exe"), &windows::core::HSTRING::from(format!("\"{cur}\"")), PCWSTR::null(), SW_SHOWNORMAL),
        Some(3) => {
            UI.with(|u| u.borrow_mut().pane = Some(Pane::Terminal));
            *TERM_DIR.lock().unwrap() = cur;
            click_inner(hwnd, Act::TermNew);
        }
        Some(4) => crate::settings::copy_text(&cur),
        _ => {}
    }
}

/// The branch row's menu: the folder's branches (a pick switches to it) and a new one.
unsafe fn branch_menu(hwnd: HWND) {
    use crate::menu::Item;
    use std::os::windows::process::CommandExt;
    let folder = settings().folder;
    let git = |args: &[&str]| std::process::Command::new("git").arg("-C").arg(&folder).args(args).creation_flags(0x0800_0000).output();
    let list: Vec<String> = git(&["branch", "--format=%(refname:short)"]).map(|o| String::from_utf8_lossy(&o.stdout).lines().map(str::trim).filter(|l| !l.is_empty()).map(String::from).collect()).unwrap_or_default();
    let cur = branch_of(&folder).unwrap_or_default();
    let mut items = vec![Item { enabled: false, ..Item::new(999, 0, "Switch branch") }];
    items.extend(list.iter().take(30).enumerate().map(|(k, b)| Item::new(k as u32 + 1, 0, b).checked(*b == cur)));
    items.push(Item::sep());
    items.push(Item::new(500, 0, "New branch..."));
    let mut pt = POINT::default();
    let _ = GetCursorPos(&mut pt);
    let pickd = crate::menu::pick(hwnd, items, pt.x, pt.y);
    let args: Vec<String> = match pickd {
        Some(500) => match crate::dialog::ask_text(Some(hwnd), "New branch", "Its name. Your changes come along to it.", "", "Create").map(|s| s.trim().replace(' ', "-")).filter(|s| !s.is_empty()) {
            Some(n) => vec!["switch".into(), "-c".into(), n],
            None => return,
        },
        Some(k) if (1..=30).contains(&k) => match list.get(k as usize - 1).filter(|b| **b != cur) {
            Some(b) => vec!["switch".into(), b.clone()],
            None => return,
        },
        _ => return,
    };
    let a: Vec<&str> = args.iter().map(String::as_str).collect();
    let note = match git(&a) {
        Ok(o) if o.status.success() => format!("Now on {}.", args.last().unwrap()),
        Ok(o) => format!("Git couldn't switch: {}", String::from_utf8_lossy(&o.stderr).lines().find(|l| !l.trim().is_empty()).unwrap_or("unknown error").trim()),
        Err(e) => format!("Git couldn't run: {e}"),
    };
    LOG.lock().unwrap().push(Entry::new(Kind::Info, note));
    BRANCH_STALE.store(true, Relaxed);
    notify();
}

/// Do what a page's button or row says.
unsafe fn page_act(hwnd: HWND, a: PageAct) {
    let say = |t: String| {
        LOG.lock().unwrap().push(Entry::new(Kind::Info, t));
        notify();
    };
    match a {
        PageAct::Open(f) => open_file(&f),
        PageAct::NewSkill => new_skill(hwnd),
        PageAct::NewAgent => new_agent(hwnd),
        PageAct::RunAgent(n) => run_agent(hwnd, &n),
        PageAct::DeleteAgent(f) => {
            let name = std::path::Path::new(&f).file_stem().unwrap_or_default().to_string_lossy().into_owned();
            if crate::dialog::ask(Some(hwnd), "Delete agent?", &format!("The {name} agent's file goes to the Recycle Bin."), &["Delete", "Cancel"], 1) == Some(0) {
                use windows::Win32::UI::Shell::*;
                let mut from: Vec<u16> = f.encode_utf16().collect();
                from.extend([0, 0]);
                let mut op = SHFILEOPSTRUCTW { hwnd, wFunc: FO_DELETE, pFrom: PCWSTR(from.as_ptr()), fFlags: (FOF_ALLOWUNDO | FOF_NOCONFIRMATION | FOF_SILENT).0 as u16, ..Default::default() };
                let _ = SHFileOperationW(&mut op);
            }
        }
        PageAct::AddMcp => add_mcp(hwnd),
        PageAct::RemoveMcp(n) => {
            if crate::dialog::ask(Some(hwnd), "Remove MCP server?", &format!("{n} is taken out of Vibe's config.toml (a copy of the old file is kept as config.toml.bak-mistral-code) and Vibe restarts."), &["Remove", "Cancel"], 1) == Some(0) {
                if let Err(e) = edit_config(|t| mcp_remove(t, &n)) {
                    say(format!("Couldn't remove {n}: {e}"));
                }
            }
        }
        PageAct::ToggleMcp(n, off) => {
            if let Err(e) = edit_config(|t| mcp_set_disabled(t, &n, off)) {
                say(format!("Couldn't change {n}: {e}"));
            }
        }
        PageAct::Cloud(n, op) => cloud_act(n, op),
        PageAct::CloudRefresh => fetch_abilities(true),
        PageAct::NewLoop => new_loop(hwnd),
        PageAct::DeleteLoop(id) => {
            if let Some(sid) = live_session() {
                std::thread::spawn(move || {
                    if let Err(e) = call("_loops/delete", serde_json::json!({ "sessionId": sid, "loopId": id })) {
                        LOG.lock().unwrap().push(Entry::new(Kind::Info, format!("Couldn't stop the loop: {e}")));
                    }
                    fetch_abilities(true);
                });
            }
        }
        PageAct::RestartVibe => restart_vibe(),
        PageAct::Computer(on) => {
            let r = if on {
                computer_exe().and_then(|exe| edit_config(|t| Some(mcp_add_list(t, COMPUTER, &[&exe, "--computer-mcp"]))))
            } else {
                edit_config(|t| mcp_remove(t, COMPUTER))
            };
            say(match r {
                Ok(_) if on => "Mouse and keyboard control is on. Vibe is restarting; then ask Mistral to use your computer (it asks before each action in Ask mode).".into(),
                Ok(_) => "Mouse and keyboard control is off.".into(),
                Err(e) => format!("Couldn't change mouse and keyboard control: {e}"),
            });
        }
    }
}

/// The Skills and connectors page (2) or the Agents and loops page (3), over `area`.
unsafe fn draw_page(rt: &ID2D1RenderTarget, g: &Gfx, page: u8, area: D2D_RECT_F, cw: f32, hits: &mut Vec<(D2D_RECT_F, Act)>, hover: Option<Act>) -> windows::core::Result<()> {
    let b = |c: u32| rt.CreateSolidColorBrush(&rgb(c), None);
    let (white, soft, dim, red, green, amber) = (b(0xF0F0F0)?, b(0xC8C8C8)?, b(C_DIM)?, b(0xF0806F)?, b(0xD0D0D0)?, b(0xFFFFFF)?);
    let txt = |s: &str, f: &IDWriteTextFormat, r: D2D_RECT_F, br: &ID2D1SolidColorBrush| rt.DrawText(&utf16(s), f, &r, br, D2D1_DRAW_TEXT_OPTIONS_CLIP, DWRITE_MEASURING_MODE_NATURAL);
    rt.FillRectangle(&area, &b(C_MAIN)?);
    hits.push((area, Act::PageBg));
    let folder = settings().folder;
    let w = (area.right - area.left - 64.0).min(860.0);
    let x0 = ((area.left + cw) / 2.0 - w / 2.0).min(area.right - w - 16.0);
    let scroll = {
        let mut s = PAGE_SCROLL.lock().unwrap();
        *s = s.clamp(0.0, (*PAGE_H.lock().unwrap() - (area.bottom - area.top) + 40.0).max(0.0));
        *s
    };
    rt.PushAxisAlignedClip(&area, D2D1_ANTIALIAS_MODE_ALIASED);
    let top0 = area.top + 48.0 - scroll;
    let mut y = top0;
    let mut acts: Vec<PageAct> = Vec::new();
    let visible = |y: f32, h: f32| y + h > area.top && y < area.bottom;
    // a button whose right edge is at `right`; returns its left edge
    let mut button = |right: f32, y: f32, label: &str, primary: bool, a: PageAct, hits: &mut Vec<(D2D_RECT_F, Act)>, acts: &mut Vec<PageAct>| -> windows::core::Result<f32> {
        let bw = measure(g, label) + 22.0;
        let r = rect(right - bw, y, right, y + 28.0);
        let act = Act::PageItem(acts.len());
        acts.push(a);
        if visible(r.top, 28.0) {
            let hot = hover == Some(act);
            rt.FillRoundedRectangle(&rrect(r, 7.0), &b(match (primary, hot) { (true, true) => 0xFFFFFF, (true, false) => 0xE8E8E8, (false, true) => 0x3A3A3A, (false, false) => 0x2C2C2C })?);
            txt(label, &g.small, rect(r.left + 11.0, r.top, r.right, r.bottom), &if primary { b(0x141414)? } else { white.clone() });
            hits.push((r, act));
        }
        Ok(r.left - 8.0)
    };
    // a section heading with its buttons at the right, and a hairline under it
    let title = g.dw.CreateTextFormat(w!("Georgia"), None, DWRITE_FONT_WEIGHT_NORMAL, DWRITE_FONT_STYLE_NORMAL, DWRITE_FONT_STRETCH_NORMAL, 25.0, w!("en-us"))?;
    let (heading, sub) = if page == 3 { ("Agents and loops", "Agents Mistral can delegate to, and work it repeats on a schedule") } else { ("Skills and connectors", "What Mistral can use in this folder") };
    txt(heading, &title, rect(x0, y, x0 + w, y + 36.0), &white);
    txt(sub, &g.small, rect(x0, y + 38.0, x0 + w, y + 58.0), &dim);
    y += 84.0;
    let section = |y: &mut f32, name: &str, note: &str| -> windows::core::Result<()> {
        txt(name, &g.head, rect(x0, *y + 2.0, x0 + w * 0.6, *y + 26.0), &white);
        if !note.is_empty() {
            txt(note, &g.small, rect(x0 + measure_side(g, name) + 16.0, *y + 2.0, x0 + w - 260.0, *y + 26.0), &dim);
        }
        *y += 36.0;
        rt.FillRectangle(&rect(x0, *y - 4.0, x0 + w, *y - 3.0), &b(C_LINE)?);
        *y += 4.0;
        Ok(())
    };
    // a row: name, a line under it, a status at the right; clicking the row does `a`
    let row = |y: f32, h: f32, name: &str, line: &str, status: &str, colour: &ID2D1SolidColorBrush, right_room: f32, a: Option<PageAct>, hits: &mut Vec<(D2D_RECT_F, Act)>, acts: &mut Vec<PageAct>| -> windows::core::Result<()> {
        if !visible(y, h) {
            if let Some(a) = a { acts.push(a); }
            return Ok(());
        }
        let r = rect(x0 - 10.0, y, x0 + w + 10.0, y + h - 4.0);
        if let Some(a) = a {
            let act = Act::PageItem(acts.len());
            acts.push(a);
            if hover == Some(act) {
                rt.FillRoundedRectangle(&rrect(r, 8.0), &b(0x232323)?);
            }
            hits.push((r, act));
        }
        let text_right = x0 + w - right_room;
        // a row without a second line has its name in the middle
        let ny = if line.is_empty() { y + (h - 4.0 - 22.0) / 2.0 } else { y + 5.0 };
        txt(name, &g.side, rect(x0, ny, text_right, ny + 22.0), &white);
        if !line.is_empty() {
            txt(line, &g.small, rect(x0, y + 27.0, text_right, y + 47.0), &soft);
        }
        if !status.is_empty() {
            let sw = measure(g, status) + 4.0;
            txt(status, &g.small, rect(text_right - sw - 8.0, ny + 1.0, text_right, ny + 21.0), colour);
        }
        Ok(())
    };
    if page == 3 {
        // ---- agents ----
        let list = agent_list(&folder);
        let bl = button(x0 + w, y, "New agent", true, PageAct::NewAgent, hits, &mut acts)?;
        let _ = bl;
        section(&mut y, "Subagents", "Mistral hands them a task with its task tool")?;
        for a in list.iter().filter(|a| a.sub) {
            let mut right = x0 + w;
            if visible(y, 52.0) {
                if !a.file.is_empty() {
                    right = button(right, y + 12.0, "Delete", false, PageAct::DeleteAgent(a.file.clone()), hits, &mut acts)?;
                }
                right = button(right, y + 12.0, "Run", true, PageAct::RunAgent(a.name.clone()), hits, &mut acts)?;
            }
            row(y, 54.0, &a.title, &a.desc, if a.file.is_empty() { "Built in" } else { "" }, &dim, x0 + w - right, (!a.file.is_empty()).then(|| PageAct::Open(a.file.clone())), hits, &mut acts)?;
            y += 54.0;
        }
        y += 24.0;
        section(&mut y, "Modes", "Agents you switch to in the Mode picker")?;
        let modes: Vec<&AgentInfo> = list.iter().filter(|a| !a.sub).collect();
        if modes.is_empty() {
            txt("None of your own yet. New agent > Mode makes one.", &g.small, rect(x0, y + 6.0, x0 + w, y + 28.0), &dim);
            y += 40.0;
        }
        for a in modes {
            let mut right = x0 + w;
            if visible(y, 52.0) {
                right = button(right, y + 12.0, "Delete", false, PageAct::DeleteAgent(a.file.clone()), hits, &mut acts)?;
            }
            row(y, 54.0, &a.title, &a.desc, "", &dim, x0 + w - right, Some(PageAct::Open(a.file.clone())), hits, &mut acts)?;
            y += 54.0;
        }
        y += 24.0;
        // ---- abilities: what Mistral may do beyond files and commands ----
        section(&mut y, "Abilities", "Extra powers for Mistral on this PC")?;
        let on = folder_connectors(&folder).iter().any(|c| c.0 == COMPUTER);
        let right = if visible(y, 54.0) { button(x0 + w, y + 12.0, if on { "Turn off" } else { "Turn on" }, !on, PageAct::Computer(!on), hits, &mut acts)? } else { x0 + w };
        row(y, 54.0, "Mouse and keyboard", "Mistral sees your screen and uses the mouse and keyboard to work in any app", if on { "On" } else { "Off" }, if on { &green } else { &dim }, x0 + w - right, None, hits, &mut acts)?;
        y += 54.0;
        y += 24.0;
        // ---- loops ----
        fetch_abilities(false);
        let _ = button(x0 + w, y, "New loop", true, PageAct::NewLoop, hits, &mut acts)?;
        section(&mut y, "Scheduled loops", "Mistral repeats a prompt in this session on a timer")?;
        match (live_session(), LOOPS.lock().unwrap().clone()) {
            (None, _) => {
                txt("Open a session (or send a first message) to see and add its loops.", &g.small, rect(x0, y + 6.0, x0 + w, y + 28.0), &dim);
                y += 40.0;
            }
            (Some(_), Some((_, l))) if !l.is_empty() => {
                for (id, prompt, secs) in l {
                    let right = if visible(y, 52.0) { button(x0 + w, y + 12.0, "Stop", false, PageAct::DeleteLoop(id.clone()), hits, &mut acts)? } else { x0 + w };
                    row(y, 54.0, &prompt, &every(secs), "", &dim, x0 + w - right, None, hits, &mut acts)?;
                    y += 54.0;
                }
            }
            _ => {
                txt("No loops in this session.", &g.small, rect(x0, y + 6.0, x0 + w, y + 28.0), &dim);
                y += 40.0;
            }
        }
    } else {
        // ---- skills ----
        let skills = skills(&folder);
        let _ = button(x0 + w, y, "New skill", true, PageAct::NewSkill, hits, &mut acts)?;
        section(&mut y, &format!("Skills  {}", skills.len()), "Type / in the message box to use one")?;
        for (name, desc, file) in &skills {
            row(y, 54.0, name, desc, "", &dim, 0.0, Some(PageAct::Open(file.clone())), hits, &mut acts)?;
            y += 54.0;
        }
        y += 24.0;
        // ---- cloud connectors ----
        fetch_abilities(false);
        let _ = button(x0 + w, y, "Check again", false, PageAct::CloudRefresh, hits, &mut acts)?;
        section(&mut y, "Connectors", "Mistral's hosted integrations for your account")?;
        let cloud = CLOUD.lock().unwrap().clone().filter(|c| Some(&c.0) == live_session().as_ref()).map(|c| c.1);
        match (live_session(), cloud) {
            (None, _) => {
                txt("Open a session (or send a first message) to see your connectors.", &g.small, rect(x0, y + 6.0, x0 + w, y + 28.0), &dim);
                y += 40.0;
            }
            (Some(_), Some(c)) if c["loading"] == true => {
                txt("Reading your connectors\u{2026}", &g.small, rect(x0, y + 6.0, x0 + w, y + 28.0), &dim);
                y += 40.0;
            }
            (Some(_), Some(c)) => {
                if let Some(e) = c["error"].as_str() {
                    txt(&format!("Vibe couldn't list connectors: {e}"), &g.small, rect(x0, y + 6.0, x0 + w, y + 28.0), &red);
                    y += 40.0;
                }
                let list = c["connectors"].as_array().cloned().unwrap_or_default();
                if list.is_empty() && c["error"].is_null() {
                    txt("No connectors on your Mistral account.", &g.small, rect(x0, y + 6.0, x0 + w, y + 28.0), &dim);
                    y += 40.0;
                }
                for k in list {
                    let name = k["name"].as_str().unwrap_or("").to_string();
                    let state = reach_label(&k);
                    let tools = k["tools"].as_array().map_or(0, |t| t.len());
                    let line = k["error"].as_str().map(String::from).unwrap_or_else(|| if tools > 0 { format!("{tools} tools") } else { String::new() });
                    let rh = if line.is_empty() { 44.0 } else { 54.0 };
                    let mut right = x0 + w;
                    if visible(y, rh) {
                        let (label, op) = match k["reachability"].as_str().unwrap_or("") {
                            _ if k["enabled"] == false => ("Turn on", "on"),
                            "needs_auth" => ("Sign in", "auth"),
                            "needs_connect" => ("Connect", "connect"),
                            _ => ("Turn off", "off"),
                        };
                        right = button(right, y + (rh - 32.0) / 2.0, label, label != "Turn off", PageAct::Cloud(name.clone(), op), hits, &mut acts)?;
                    }
                    let colour = match state { "Connected" => &green, "Off" | "Checking\u{2026}" => &dim, "Unavailable" => &red, _ => &amber };
                    row(y, rh, &pretty(&name), &line, state, colour, x0 + w - right, Some(PageAct::Cloud(name.clone(), "refresh")), hits, &mut acts)?;
                    y += rh;
                }
            }
            (Some(_), None) => y += 40.0,
        }
        y += 24.0;
        // ---- local MCP servers ----
        let servers = folder_connectors(&folder);
        let off = mcp_disabled(&std::fs::read_to_string(vibe_home().join("config.toml")).unwrap_or_default());
        check_mcp(&folder);
        let bl = button(x0 + w, y, "Add server", true, PageAct::AddMcp, hits, &mut acts)?;
        let _ = button(bl, y, "Restart Vibe", false, PageAct::RestartVibe, hits, &mut acts)?;
        section(&mut y, &format!("MCP servers  {}", servers.len()), "Programs on this PC that give Mistral tools")?;
        for (name, kind) in &servers {
            let is_off = off.contains(name);
            let mut right = x0 + w;
            if visible(y, 52.0) {
                right = button(right, y + 12.0, "Remove", false, PageAct::RemoveMcp(name.clone()), hits, &mut acts)?;
                right = button(right, y + 12.0, if is_off { "Turn on" } else { "Turn off" }, false, PageAct::ToggleMcp(name.clone(), !is_off), hits, &mut acts)?;
            }
            // a server that failed says why under its name
            let (state, _, why) = mcp_state(name, is_off);
            let colour = match state { "On" => &green, "Failed" => &red, _ => &dim };
            let sub = if why.is_empty() { kind.clone() } else { why };
            row(y, 54.0, name, &sub, state, colour, x0 + w - right, Some(PageAct::Open(vibe_home().join("config.toml").display().to_string())), hits, &mut acts)?;
            y += 54.0;
        }
    }
    rt.PopAxisAlignedClip();
    *PAGE_H.lock().unwrap() = y - top0 + 40.0;
    *PAGE_ACTS.lock().unwrap() = acts;
    Ok(())
}


/// Keep computer awake (the "..." menu), for as long as this window runs.
static AWAKE: AtomicBool = AtomicBool::new(false);
static UNREAD: Mutex<Option<Vec<String>>> = Mutex::new(None);

fn unread_file() -> std::path::PathBuf {
    state_file("mistral-unread.txt")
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
    unread_file().with_file_name("mistral-seen.txt")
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

/// The session menu (row "...", right-click, and the title's chevron): Open in >, Pin / Unpin,
/// Mark as unread, Rename, Fork, Archive, Delete (+ Transcript > export in the title's).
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
    // your own groups: the ones in use (this session's ticked), a new one, or none
    let cats = categories();
    let names = category_names(&cats);
    let mine = cats.iter().find(|c| c.0 == s.id).map(|c| c.1.clone());
    let mut sub: Vec<Item> = names.iter().enumerate().map(|(k, n)| Item::new(100 + k as u32, 0, n).checked(mine.as_deref().is_some_and(|m| m.eq_ignore_ascii_case(n)))).collect();
    if !sub.is_empty() {
        sub.push(Item::sep());
    }
    sub.push(Item::new(20, 0xE710, "New category\u{2026}"));
    if mine.is_some() {
        sub.push(Item::new(21, 0xE711, "No category"));
    }
    items.push(Item { sub, ..Item::new(9, 0, "Category") });
    items.push(Item::new(4, 0, if title { "Rename" } else { "Rename\tR" }));
    items.push(Item::new(5, 0, if title { "Fork" } else { "Fork\tF" }));
    if title {
        items.push(Item::sep());
        items.push(Item { sub: vec![Item::new(15, 0xE8C8, "Copy as Markdown"), Item::new(13, 0xE792, "Export to Markdown..."), Item::new(14, 0xE8C8, "Copy session ID")], ..Item::new(6, 0, "Transcript") });
    } else {
        items.push(Item::new(14, 0, "Copy session ID"));
    }
    items.push(Item::sep());
    let arch = archived().contains(&s.id);
    items.push(Item::new(7, 0, &format!("{}{}", if arch { "Unarchive" } else { "Archive" }, if title { "" } else { "\tA" })));
    items.push(Item::new(8, 0, if title { "Delete" } else { "Delete\tD" }));
    let Some(id) = crate::menu::pick(hwnd, items, x, y) else { return };
    let say = |e: String| {
        LOG.lock().unwrap().push(Entry::new(Kind::Info, e));
        notify();
    };
    match id {
        11 => {
            windows::Win32::UI::Shell::ShellExecuteW(None, w!("open"), w!("explorer.exe"), &windows::core::HSTRING::from(format!("\"{}\"", s.cwd)), PCWSTR::null(), SW_SHOWNORMAL);
        }
        12 => {
            windows::Win32::UI::Shell::ShellExecuteW(None, w!("open"), w!("cmd.exe"), PCWSTR::null(), &windows::core::HSTRING::from(s.cwd.as_str()), SW_SHOWNORMAL);
        }
        2 => toggle_pin(&s.id),
        3 => set_unread(&s.id, !is_unread),
        4 => {
            if let Some(name) = crate::dialog::ask_text(Some(hwnd), "Rename session", "", &s.title, "Rename").map(|n| n.trim().to_string()).filter(|n| !n.is_empty()) {
                // shown at once; put back if Vibe says no
                if let Some(x) = SESSIONS.lock().unwrap().iter_mut().find(|x| x.id == s.id) {
                    x.title = name.clone();
                }
                std::thread::spawn(move || {
                    if let Err(e) = call("_session/set_title", serde_json::json!({ "sessionId": s.id, "title": name })) {
                        if let Some(x) = SESSIONS.lock().unwrap().iter_mut().find(|x| x.id == s.id) {
                            x.title = s.title.clone();
                        }
                        say(format!("Couldn't rename the session: {e}"));
                    }
                });
            }
        }
        5 => {
            // a copy of the conversation under a new id, opened here
            LOG.lock().unwrap().push(Entry::new(Kind::Info, format!("Forking \u{201c}{}\u{201d}\u{2026}", s.title)));
            notify();
            std::thread::spawn(move || {
                match ready(&s.id, &s.cwd).and_then(|_| call("session/fork", serde_json::json!({ "sessionId": s.id, "cwd": s.cwd, "mcpServers": [] }))) {
                    Ok(r) => {
                        let Some(new) = r["sessionId"].as_str().map(String::from) else { return };
                        let title = format!("{} (fork)", s.title);
                        let _ = call("_session/set_title", serde_json::json!({ "sessionId": new, "title": title }));
                        open_session(SessionInfo { id: new, title, cwd: s.cwd.clone(), modified: 0 });
                        refresh_sessions();
                    }
                    Err(e) => say(format!("Couldn't fork the session: {e}")),
                }
            });
        }
        20 => {
            if let Some(typed) = crate::dialog::ask_text(Some(hwnd), "New category", "Sessions in a category are listed together under its name, above Today.", "", "Create") {
                match clean_category(&typed) {
                    Some(n) => set_category(&s.id, Some(&n)),
                    None => say("That name can't be used for a category: it is empty, or one of the sidebar's own headings.".to_string()),
                }
            }
        }
        21 => set_category(&s.id, None),
        k if k >= 100 => {
            if let Some(n) = names.get(k as usize - 100) {
                set_category(&s.id, Some(n));
            }
        }
        13 => export_markdown(hwnd),
        15 => crate::settings::copy_text(&conversation_markdown(&LOG.lock().unwrap())),
        14 => crate::settings::copy_text(&s.id),
        7 => {
            archive(&s.id);
            UI.with(|u| u.borrow_mut().items_key = None);
        }
        8 => {
            if crate::dialog::ask(Some(hwnd), "Delete session?", &format!("\u{201c}{}\u{201d} is deleted from Vibe, with its history. This can't be undone.", s.title), &["Delete", "Cancel"], 1) == Some(0) {
                std::thread::spawn(move || match ready(&s.id, &s.cwd).and_then(|_| call("_session/delete", serde_json::json!({ "sessionId": s.id }))) {
                    Ok(_) => {
                        if settings().session.as_deref() == Some(s.id.as_str()) {
                            new_session(None);
                        }
                        refresh_sessions();
                    }
                    Err(e) => say(format!("Couldn't delete the session: {e}")),
                });
            }
        }
        _ => {}
    }
    let _ = InvalidateRect(Some(hwnd), None, false);
}

/// The account button: signing in, or switching account once signed in (Vibe's setup does both).
fn sign_in_label() -> &'static str {
    if PLAN_LABEL.lock().unwrap().is_some() { "Switch Mistral account\u{2026}" } else { "Sign in to Mistral\u{2026}" }
}

/// The Settings pane's lines (label, value): your Mistral account, Vibe, and what new sessions start with.
fn vibe_settings(folder: &str) -> Vec<(String, String)> {
    let plan = PLAN_LABEL.lock().unwrap().clone();
    let version = VIBE_VERSION.lock().unwrap().clone();
    let servers = folder_connectors(folder);
    let off = mcp_disabled(&std::fs::read_to_string(vibe_home().join("config.toml")).unwrap_or_default());
    let failed = servers.iter().filter(|s| mcp_state(&s.0, off.contains(&s.0)).0 == "Failed").count();
    let or = |s: String, d: &str| if s.is_empty() { d.to_string() } else { s };
    vec![
        ("Mistral account".into(), plan.map(|p| format!("Signed in \u{00B7} {p} plan")).unwrap_or_else(|| "Not signed in: use Sign in below".into())),
        ("Mistral Vibe".into(), if version.is_empty() { VIBE_ERR.lock().unwrap().clone().unwrap_or_else(|| "Starting\u{2026}".into()) } else { format!("Version {version}") }),
        ("Model".into(), or(config_name("model"), "Vibe's default")),
        ("Mode".into(), or(config_name("mode"), "Vibe's default")),
        ("Connectors (MCP servers)".into(), if failed > 0 { format!("{} set up, {failed} failed to connect", servers.len()) } else { format!("{} set up", servers.len()) }),
        ("Skills".into(), format!("{} available in this folder", skills(folder).len())),
    ]
}

/// Signing in is your own step: Vibe's own setup runs in a console and asks in the browser.
unsafe fn sign_in() {
    let vibe = format!("{}\\.local\\bin\\vibe.exe", std::env::var("USERPROFILE").unwrap_or_default());
    let vibe = if std::path::Path::new(&vibe).exists() { format!("\"{vibe}\"") } else { "vibe".into() };
    windows::Win32::UI::Shell::ShellExecuteW(None, w!("open"), w!("cmd.exe"), &windows::core::HSTRING::from(format!("/k {vibe} --setup")), PCWSTR::null(), SW_SHOWNORMAL);
}

/// The name in the footer: the one chosen in the settings menu (kept in mistral-name.txt), else the
/// Windows account's.
fn shown_name() -> String {
    let chosen = CHOSEN_NAME.lock().unwrap().get_or_insert_with(|| std::fs::read_to_string(state_file("mistral-name.txt")).unwrap_or_default().trim().to_string()).clone();
    if chosen.is_empty() { crate::launcher::display_name() } else { chosen }
}
static CHOSEN_NAME: Mutex<Option<String>> = Mutex::new(None);

/// Keep `name` as the footer's name; "" goes back to the Windows account's. At most 40 characters,
/// on one line.
pub fn clean_name(name: &str) -> String {
    name.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(40).collect()
}

unsafe fn gear_menu(hwnd: HWND) {
    use crate::menu::Item;
    let items = vec![
        Item::new(1, 0xE713, "Settings\tCtrl+,"),
        Item::new(2, 0xE77B, sign_in_label()),
        Item::new(3, 0xE72C, "Restart Vibe"),
        Item::sep(),
        Item::new(4, 0xE8A5, "Open Vibe's config file"),
        Item::new(5, 0xE8B7, "Open Vibe's folder"),
        Item::new(13, 0xE8B7, "Open memory folder"),
        Item::sep(),
        Item::new(6, 0xE7C4, if SHOW_ARCHIVED.load(Relaxed) { "Hide archived sessions" } else { "Show archived sessions" }),
        Item::new(7, 0xE78B, "New window\tCtrl+Shift+N"),
        Item::new(8, 0xE756, if crate::term::uses_powershell() { "Terminal pane: use Command Prompt" } else { "Terminal pane: use PowerShell" }),
        Item::sep(),
        Item::new(12, 0xE77B, "Change display name\u{2026}"),
        Item::new(9, 0xE765, "Keyboard shortcuts"),
        Item::new(10, 0xE736, "Mistral documentation\t\u{2197}"),
        Item::new(11, 0xE946, "About"),
    ];
    let mut pt = POINT::default();
    let _ = GetCursorPos(&mut pt);
    let Some(id) = crate::menu::pick_up(hwnd, items, pt.x - 12, pt.y - 10) else { return };
    let say = |title: &str, text: &str| {
        crate::dialog::ask(Some(hwnd), title, text, &["OK"], 0);
    };
    match id {
        1 => {
            UI.with(|u| u.borrow_mut().pane = Some(Pane::Settings));
            place_edit(hwnd);
        }
        2 => sign_in(),
        3 => restart_vibe(),
        4 => open_file(&vibe_home().join("config.toml").display().to_string()),
        5 => {
            windows::Win32::UI::Shell::ShellExecuteW(None, w!("open"), w!("explorer.exe"), &windows::core::HSTRING::from(format!("\"{}\"", vibe_home().display())), PCWSTR::null(), SW_SHOWNORMAL);
        }
        6 => {
            SHOW_ARCHIVED.fetch_xor(true, Relaxed);
            UI.with(|u| u.borrow_mut().items_key = None);
        }
        7 => new_window(),
        13 => {
            // what Mistral remembers between sessions (the memory skill's folder), made if it is not there yet
            let dir = vibe_home().join("memory");
            let _ = std::fs::create_dir_all(&dir);
            windows::Win32::UI::Shell::ShellExecuteW(None, w!("open"), &windows::core::HSTRING::from(dir.as_os_str()), PCWSTR::null(), PCWSTR::null(), SW_SHOWNORMAL);
        }
        12 => {
            if let Some(n) = crate::dialog::ask_text(Some(hwnd), "Display name", "Shown at the bottom of the sidebar. Leave it empty to use your Windows account's name.", &shown_name(), "Save") {
                let n = clean_name(&n);
                let _ = std::fs::write(state_file("mistral-name.txt"), &n);
                *CHOSEN_NAME.lock().unwrap() = Some(n);
            }
        }
        8 => {
            crate::term::set_powershell(!crate::term::uses_powershell());
            CONSOLE.lock().unwrap().clear(); // the next keystroke in the pane starts the chosen shell
            TERM_TAB.store(0, Relaxed);
        }
        9 => say("Keyboard shortcuts", "Enter  send\nShift+Enter  new line\nCtrl+Enter  queue while Mistral is working\nEsc  stop the reply (or turn down a waiting card)\n1-9  answer a waiting card\nUp (empty box)  edit your last message\nShift+Tab  switch mode\n/  commands and skills\n@  mention a file\nCtrl+F  find in the conversation\nCtrl+K  search sessions\nCtrl+N  new session\nCtrl+Up / Ctrl+Down  previous / next session\nCtrl+Shift+N  new window\nCtrl+,  settings\nCtrl+= / Ctrl+- / Ctrl+0  zoom\nRight-click a session  pin, rename, fork, archive\nRight-click a message  copy, edit, ask again"),
        10 => {
            windows::Win32::UI::Shell::ShellExecuteW(None, w!("open"), w!("https://docs.mistral.ai/"), PCWSTR::null(), PCWSTR::null(), SW_SHOWNORMAL);
        }
        _ => {
            let v = VIBE_VERSION.lock().unwrap().clone();
            say("About", &format!("Mistral Code {} (Rusty Windows)\nMistral Vibe {}\n{}\n\nIt runs Vibe's own agent (vibe-acp): your sessions, settings, skills and MCP servers are Vibe's.", env!("CARGO_PKG_VERSION"), if v.is_empty() { "not started yet".into() } else { v }, vibe_acp_exe()));
        }
    }
    let _ = InvalidateRect(Some(hwnd), None, false);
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

/// A new conversation (it starts in Vibe with its first message), in `folder` or the current one.
fn new_session(folder: Option<String>) {
    if BUSY.load(Relaxed) {
        interrupt();
    }
    clear_conversation();
    LOADING.store(false, Relaxed);
    // a new session never starts in Auto Approve unasked
    if config_value("mode") == "auto-approve" {
        set_current(&mut CONFIG.lock().unwrap(), "mode", "accept-edits");
    }
    set_settings(|s| {
        s.session = None;
        if let Some(f) = folder {
            s.folder = f;
        }
    });
    notify();
}

/// Sessions that had a message sent from this window since the list was last read.
static PROMPTED: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// A fresh list in the order the shown one had: Vibe moves a session's time when it is only opened,
/// which made rows jump under the pointer. Only sessions given a message here (or new ones) move up.
pub fn stable_order(old: &[SessionInfo], mut new: Vec<SessionInfo>, prompted: &[String]) -> Vec<SessionInfo> {
    if !old.is_empty() {
        for s in new.iter_mut() {
            if let Some(o) = old.iter().find(|o| o.id == s.id).filter(|_| !prompted.contains(&s.id)) {
                s.modified = o.modified;
            }
        }
    }
    new.sort_by(|a, b| b.modified.cmp(&a.modified));
    new
}

/// A session list read in the background replaces the shown one here, on the window's thread.
unsafe fn take_scanned(hwnd: HWND) {
    if let Some(list) = SCANNED.lock().unwrap().take() {
        let list = stable_order(&SESSIONS.lock().unwrap(), list, &std::mem::take(&mut *PROMPTED.lock().unwrap()));
        let _ = std::fs::write(state_file("mistral-sessions.json"), sessions_json(&list).to_string());
        *SESSIONS.lock().unwrap() = list;
        let _ = InvalidateRect(Some(hwnd), None, false);
    }
}


/// Groups start open (Agent runs starts folded) and fold for this run only. The set holds
/// explicit choices: a name = folded by the user, "+name" = opened by the user.
pub fn is_folded(set: &std::collections::HashSet<String>, name: &str) -> bool {
    if set.contains(name) {
        true
    } else if set.contains(&format!("+{name}")) {
        false
    } else {
        name == AGENT_RUNS
    }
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
            // a filter on: Search clears it; else it asks what to look for (session titles)
            if UI.with(|u| !u.borrow().filter.is_empty()) {
                UI.with(|u| u.borrow_mut().filter.clear());
            } else if let Some(q) = crate::dialog::ask_text(Some(hwnd), "Search sessions", "Shows the sessions whose title has this. Click Search again to show all.", "", "Search") {
                UI.with(|u| u.borrow_mut().filter = q.trim().to_string());
                UI.with(|u| u.borrow_mut().side_scroll = 0.0);
            }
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
            let _ = SetWindowTextW(e, &windows::core::HSTRING::from(draft));
            if settings().session.as_deref() != Some(info.id.as_str()) {
                open_session(info);
            }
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
        Act::Allow(i) => pick_option(i, 0),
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
        Act::SettingsAct(k) => match k {
            0 => sign_in(),
            1 => open_file(&vibe_home().join("config.toml").display().to_string()),
            _ => restart_vibe(),
        },
        Act::Trust(k) => {
            // Vibe's own trust decision for the folder (or its repository); Not now just hides the strip
            UNTRUSTED.store(false, Relaxed);
            if let (true, Some(sid)) = (k < 2, settings().session) {
                let folder = settings().folder;
                std::thread::spawn(move || {
                    let r = call("_trust/decision", serde_json::json!({ "sessionId": sid, "cwd": folder, "decision": if k == 0 { "trust_cwd" } else { "trust_repo" } }));
                    let note = match r {
                        Ok(_) => "Folder trusted. New sessions here use its AGENTS.md, skills and config.".to_string(),
                        Err(e) => {
                            UNTRUSTED.store(true, Relaxed);
                            format!("Couldn't trust the folder: {e}")
                        }
                    };
                    LOG.lock().unwrap().push(Entry::new(Kind::Info, note));
                    notify();
                });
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
                Item::new(4, 0xEA86, "Skills and connectors"),
                Item::new(5, 0xE99A, "Run an agent..."),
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
                Some(4) => PAGE.store(2, Relaxed),
                Some(5) => pick_agent_to_run(hwnd),
                _ => {}
            }
        }
        Act::Model | Act::Effort | Act::Mode => {
            // Vibe's own choices for this session: models (with Thinking > under them), thinking levels, modes
            use crate::menu::Item;
            let cfg = CONFIG.lock().unwrap().clone();
            let id = match act { Act::Model => "model", Act::Effort => "thinking", _ => "mode" };
            let Some((cur, opts)) = config_of(&cfg, id) else {
                LOG.lock().unwrap().push(Entry::new(Kind::Info, "Vibe hasn't listed its choices yet: send a message first (and check you're signed in: gear menu > Sign in to Mistral)."));
                notify();
                return;
            };
            let mut items: Vec<Item> = Vec::new();
            let head = |t: &str| Item { enabled: false, ..Item::new(999, 0, t) };
            items.push(head(match id { "model" => "Model", "thinking" => "Thinking", _ => "Mode" }));
            // names only (Vibe's model descriptions are API ids); modes get one short line each
            items.extend(opts.iter().enumerate().map(|(k, (v, n, _))| {
                let label = if id == "mode" { format!("{n}\t{}", mode_help(v)) } else { n.clone() };
                Item::new(k as u32 + 1, 0, label.trim_end_matches('\t')).checked(*v == cur)
            }));
            if id == "model" {
                // the rest of Mistral's models: shown, greyed, with why
                let locked = locked_extra(&catalog_models(&std::fs::read_to_string(vibe_home().join("model_catalog_cache.json")).unwrap_or_default()), &opts);
                if !locked.is_empty() {
                    items.push(Item::sep());
                    items.push(head("Needs a higher Mistral plan"));
                    items.extend(locked.iter().map(|n| Item { enabled: false, ..Item::new(999, 0xE72E, n) }));
                }
            }
            let thinking = if id == "model" { config_of(&cfg, "thinking") } else { None };
            if let Some((tc, topts)) = &thinking {
                items.push(Item::sep());
                items.push(head("Thinking"));
                items.extend(topts.iter().enumerate().map(|(k, (v, n, _))| Item::new(100 + k as u32, 0, n).checked(v == tc)));
            }
            let mut pt = POINT::default();
            let _ = GetCursorPos(&mut pt);
            match crate::menu::pick_up(hwnd, items, pt.x - 12, pt.y - 14) {
                Some(k) if k >= 100 => {
                    if let Some(v) = thinking.and_then(|t| t.1.get(k as usize - 100).map(|o| o.0.clone())) {
                        choose("thinking", v);
                    }
                }
                Some(k) if k >= 1 && (k as usize) <= opts.len() => choose(id, opts[k as usize - 1].0.clone()),
                _ => {}
            }
        }
        Act::Folder => folder_menu(hwnd),
        Act::Work => work_toggle(),
        Act::Loop => {
            let on = !LOOP.load(Relaxed);
            LOOP.store(on, Relaxed);
            LOOP_ROUNDS.store(0, Relaxed);
        }
        Act::Usage => refresh_account(true),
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
        // the Context rows that list their parts: Skills opens the Skills page, Memory files its list
        Act::CtxPart(0) => {
            *PAGE_SCROLL.lock().unwrap() = 0.0;
            PAGE.store(2, Relaxed);
        }
        Act::CtxPart(1) => _ = MEM_OPEN.fetch_xor(true, Relaxed),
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
            // the sidebar slides away or back
            let from = side();
            let hidden = !SIDE_HIDDEN.fetch_xor(true, Relaxed);
            *SIDE_ANIM.lock().unwrap() = Some((std::time::Instant::now(), from, if hidden { 0.0 } else { side_full() }));
            animate(220);
            UI.with(|u| u.borrow_mut().items_key = None); // the conversation is laid out for the new width
            let _ = InvalidateRect(Some(hwnd), None, false);
        }
        Act::Suggest(k) => take_suggestion(k),
        Act::Split(_) => {}
        Act::Starter(k) => {
            if let Some((_, _, text)) = STARTERS.get(k as usize) {
                let e = HWND(EDIT.load(Relaxed) as *mut c_void);
                let _ = SetWindowTextW(e, &windows::core::HSTRING::from(*text));
                let n = text.encode_utf16().count();
                SendMessageW(e, EM_SETSEL, Some(WPARAM(n)), Some(LPARAM(n as isize)));
                let _ = SetFocus(Some(e));
            }
        }
        Act::Skills => {
            *PAGE_SCROLL.lock().unwrap() = 0.0;
            PAGE.store(if PAGE.load(Relaxed) == 2 { 0 } else { 2 }, Relaxed);
        }
        Act::PageItem(k) => {
            if let Some(a) = PAGE_ACTS.lock().unwrap().get(k).cloned() {
                page_act(hwnd, a);
            }
        }
        Act::TermTab(k) => {
            TERM_TAB.store(k, Relaxed);
            UI.with(|u| u.borrow_mut().pane_scroll = f32::MAX);
            let _ = SetFocus(Some(HWND(TEDIT.load(Relaxed) as *mut c_void)));
        }
        Act::TermNew => {
            let n = CONSOLE.lock().unwrap().len();
            TERM_TAB.store(n, Relaxed);
            *TERM_DIR.lock().unwrap() = settings().folder;
            term_send("");
            UI.with(|u| u.borrow_mut().pane_scroll = f32::MAX);
            let _ = SetFocus(Some(HWND(TEDIT.load(Relaxed) as *mut c_void)));
        }
        Act::TermClear => term_send(if crate::term::uses_powershell() { "Clear-Host\r" } else { "cls\r" }),
        Act::TermCopy => crate::settings::copy_text(&term_text()),
        Act::TermKill => {
            let mut c = CONSOLE.lock().unwrap();
            let k = TERM_TAB.load(Relaxed);
            if k < c.len() {
                c.remove(k); // its Drop ends the shell
            }
            TERM_TAB.store(k.min(c.len().saturating_sub(1)), Relaxed);
            if c.is_empty() {
                drop(c);
                UI.with(|u| u.borrow_mut().pane = None);
            }
        }
        Act::Cube(i) => {
            AGENT_SEL.store(i, Relaxed);
            UI.with(|u| {
                let u = &mut *u.borrow_mut();
                u.pane = Some(Pane::Agent);
                u.pane_scroll = 0.0;
            });
        }
        Act::Conn(k) => connector_menu(hwnd, k),
        Act::Branch => branch_menu(hwnd),
        Act::Agents => {
            *PAGE_SCROLL.lock().unwrap() = 0.0;
            PAGE.store(if PAGE.load(Relaxed) == 3 { 0 } else { 3 }, Relaxed);
        }
        Act::PageBg => {}
        Act::Tool(k) => {
            let folder = settings().folder;
            let _run = |file: &str, args: &str| {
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
                        if CONSOLE.lock().unwrap().is_empty() {
                            *TERM_DIR.lock().unwrap() = folder.clone();
                            term_send(""); // start it so the prompt shows
                        }
                        place_edit(hwnd);
                        let _ = SetFocus(Some(HWND(TEDIT.load(Relaxed) as *mut c_void)));
                    } else {
                        place_edit(hwnd);
                    }
                    if open && k == 2 {
                        DETECTED.store(true, Relaxed);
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
                    let plan = config_value("mode") == "planner";
                    let items = vec![
                        Item::new(2, 0xE9D5, "Plan first (read-only)").checked(plan),
                        Item { enabled: settings().session.is_some(), ..Item::new(6, 0xE73E, "Trust this folder	Load its AGENTS.md, skills, config") },
                        Item::sep(),
                        Item::new(3, 0xE7E8, "Keep computer awake\tOnly for this session").checked(awake),
                        Item::sep(),
                        Item::new(4, 0xE72C, "Reload sessions"),
                        Item::new(5, 0xE72C, "Restart Vibe"),
                    ];
                    let mut pt = POINT::default();
                    let _ = GetCursorPos(&mut pt);
                    let sc = eff_dpi(hwnd) / 96.0;
                    match crate::menu::pick(hwnd, items, pt.x - (200.0 * sc) as i32, pt.y + (16.0 * sc) as i32) {
                        Some(1) => UI.with(|u| u.borrow_mut().pane = Some(Pane::Terminal)),
                        Some(2) => choose("mode", if plan { "accept-edits".into() } else { "planner".into() }),
                        Some(3) => {
                            // Windows stays awake (the screen may still turn off) while this window runs
                            AWAKE.store(!awake, Relaxed);
                            let flags = if awake { windows::Win32::System::Power::ES_CONTINUOUS } else { windows::Win32::System::Power::ES_CONTINUOUS | windows::Win32::System::Power::ES_SYSTEM_REQUIRED };
                            let _ = windows::Win32::System::Power::SetThreadExecutionState(flags);
                        }
                        Some(4) => refresh_sessions(),
                        Some(6) => click_inner(hwnd, Act::Trust(0)),
                        Some(5) => restart_vibe(),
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
            let _ = PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0));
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
            refresh_sessions(); // starts Vibe too
            // PR badges: the folders of listed sessions that are git checkouts
            std::thread::spawn(|| {
                std::thread::sleep(std::time::Duration::from_secs(3));
                let mut f: Vec<String> = SESSIONS.lock().unwrap().iter().map(|s| s.cwd.clone()).filter(|c| std::path::Path::new(c).join(".git").exists()).collect();
                f.sort();
                f.dedup();
                fetch_prs(f);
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
                refresh_sessions();
            }
            take_scanned(hwnd);
            let busy = BUSY.load(Relaxed);
            if busy {
                UI.with(|u| u.borrow_mut().anim += 1);
                animate(500); // the spinner and the pulsing dot move every frame while Mistral works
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
            if lp.0 == TEDIT.load(Relaxed) {
                SetBkColor(dc, COLORREF(0x1A1A1A));
                thread_local! { static BRT: HBRUSH = unsafe { CreateSolidBrush(COLORREF(0x1A1A1A)) }; }
                return LRESULT(BRT.with(|b| b.0 as isize));
            }
            SetBkColor(dc, COLORREF(C_COMPOSER));
            thread_local! { static BR: HBRUSH = unsafe { CreateSolidBrush(COLORREF(C_COMPOSER)) }; }
            return LRESULT(BR.with(|b| b.0 as isize));
        }
        WM_CC_DATA => {
            take_scanned(hwnd);
            if let Some(t) = REFILL.lock().unwrap().take() {
                let e = HWND(EDIT.load(Relaxed) as *mut c_void);
                let _ = SetWindowTextW(e, &windows::core::HSTRING::from(t.replace('\n', "\r\n")));
                let _ = SetFocus(Some(e));
            }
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
                if PAGE.load(Relaxed) != 0 && !over_list {
                    let mut s = PAGE_SCROLL.lock().unwrap();
                    *s = (*s - d * 84.0).max(0.0); // clamped when drawn
                } else if over_pane {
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
        WM_LBUTTONDOWN => {
            let (x, y) = dips(lp);
            if let Some(Act::Split(k)) = hit(x, y) {
                DRAG.store(k as i32, Relaxed);
                SetCapture(hwnd);
            } else if let Some(Act::Session(i)) = hit(x, y) {
                // perhaps the start of a drag to another group; a click if it does not move
                *DRAG_SES.lock().unwrap() = Some((i, x, y, false));
                SetCapture(hwnd);
            }
        }
        WM_SETCURSOR if (lp.0 & 0xFFFF) as u32 == HTCLIENT => {
            let mut pt = POINT::default();
            let _ = GetCursorPos(&mut pt);
            let _ = ScreenToClient(hwnd, &mut pt);
            if DRAG.load(Relaxed) >= 0 || matches!(hit(pt.x as f32 / s, pt.y as f32 / s), Some(Act::Split(_))) {
                SetCursor(LoadCursorW(None, IDC_SIZEWE).ok());
                return LRESULT(1);
            }
            if DRAG_SES.lock().unwrap().is_some_and(|d| d.3) {
                SetCursor(LoadCursorW(None, IDC_SIZEALL).ok()); // carrying a session
                return LRESULT(1);
            }
            return DefWindowProcW(hwnd, msg, wp, lp);
        }
        WM_TIMER if wp.0 == T_FRAME => {
            if ANIM_UNTIL.lock().unwrap().is_none_or(|t| std::time::Instant::now() > t) {
                *ANIM_UNTIL.lock().unwrap() = None;
                let _ = KillTimer(Some(hwnd), T_FRAME);
                *SIDE_ANIM.lock().unwrap() = None;
                UI.with(|u| u.borrow_mut().items_key = None);
            }
            if SIDE_ANIM.lock().unwrap().is_some() {
                UI.with(|u| u.borrow_mut().items_key = None);
            }
            place_edit(hwnd);
            let _ = InvalidateRect(Some(hwnd), None, false);
        }
        WM_MOUSEMOVE if DRAG.load(Relaxed) >= 0 => {
            let (x, _) = dips(lp);
            let mut rc = RECT::default();
            let _ = GetClientRect(hwnd, &mut rc);
            let k = DRAG.load(Relaxed);
            let v = drag_to(k, x, rc.right as f32 / s);
            match k {
                0 => SIDE_PX.store(v.to_bits(), Relaxed),
                1 => RIGHT_PX.store(v.to_bits(), Relaxed),
                _ => {
                    PANE_FULL.store(false, Relaxed);
                    PANE_FRAC.store(v.to_bits(), Relaxed);
                }
            }
            UI.with(|u| u.borrow_mut().items_key = None);
            place_edit(hwnd);
            let _ = InvalidateRect(Some(hwnd), None, false);
        }
        WM_MOUSEMOVE => {
            let (x, y) = dips(lp);
            if let Some(d) = DRAG_SES.lock().unwrap().as_mut() {
                if !d.3 && ((x - d.1).abs() > 6.0 || (y - d.2).abs() > 6.0) {
                    d.3 = true;
                    SetCursor(LoadCursorW(None, IDC_SIZEALL).ok());
                }
            }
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
        WM_LBUTTONUP if DRAG.load(Relaxed) >= 0 => {
            DRAG.store(-1, Relaxed);
            let _ = ReleaseCapture();
            save_layout();
            let _ = InvalidateRect(Some(hwnd), None, false);
        }
        WM_LBUTTONUP => {
            let (x, y) = dips(lp);
            if let Some((from, _, _, moved)) = DRAG_SES.lock().unwrap().take() {
                let _ = ReleaseCapture();
                if moved {
                    // a drag: the session goes where it was dropped, and nothing is clicked
                    drop_session(from, x, y);
                    let _ = InvalidateRect(Some(hwnd), None, false);
                    return LRESULT(0);
                }
            }
            match hit(x, y) {
                Some(a) => click(hwnd, a),
                None => {
                    // a click on the terminal's output is a click into the terminal
                    let mut rc = RECT::default();
                    let _ = GetClientRect(hwnd, &mut rc);
                    let cw = rc.right as f32 / s;
                    TERM_FOCUS.store(UI.with(|u| u.borrow().pane == Some(Pane::Terminal)) && x >= cw - pane_w(cw), Relaxed);
                    focus_home();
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
                // your own message, as Vibe knows it: it can be rewound to
                let mid = LOG.lock().unwrap().iter().rev().find(|e| e.kind == Kind::User && e.text == text && !e.request_id.is_empty()).map(|e| e.request_id.clone());
                let mut items = vec![("Copy", "copy"), ("Copy whole chat as Markdown", "md"), ("Edit in message box", "edit"), ("Ask again", "again")];
                if mid.is_some() && settings().session.is_some() && !BUSY.load(Relaxed) {
                    items.push(("", ""));
                    items.push(("Rewind to here\tUndo this message, what came after, and its file changes", "rewind"));
                }
                match menu(hwnd, &items, "").as_deref() {
                    Some("rewind") => rewind(hwnd, mid.unwrap_or_default()),
                    Some("copy") => crate::settings::copy_text(&text),
                    Some("md") => crate::settings::copy_text(&conversation_markdown(&LOG.lock().unwrap())),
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
            } else if hit(x, y).is_none() && x > side() && PAGE.load(Relaxed) == 0 && !LOG.lock().unwrap().is_empty() {
                // right-click on the conversation itself (not a message, a button or a pane): the whole chat
                match menu(hwnd, &[("Copy chat as Markdown", "md"), ("Export to Markdown...", "file")], "").as_deref() {
                    Some("md") => crate::settings::copy_text(&conversation_markdown(&LOG.lock().unwrap())),
                    Some("file") => export_markdown(hwnd),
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
        WM_SETFOCUS => focus_home(),
        WM_ERASEBKGND => return LRESULT(1),
        WM_PAINT => paint(hwnd),
        WM_CLOSE => {
            let mut wpl = WINDOWPLACEMENT { length: size_of::<WINDOWPLACEMENT>() as u32, ..Default::default() };
            if GetWindowPlacement(hwnd, &mut wpl).is_ok() {
                let r = wpl.rcNormalPosition;
                let _ = std::fs::write(place_file(), format!("{} {} {} {} {}", r.left, r.top, r.right - r.left, r.bottom - r.top, (wpl.showCmd == SW_SHOWMAXIMIZED.0 as u32) as i32));
            }
            let _ = DestroyWindow(hwnd);
        }
        WM_DESTROY => {
            WIN.store(0, Relaxed);
            PostQuitMessage(0);
        }
        _ => return DefWindowProcW(hwnd, msg, wp, lp),
    }
    LRESULT(0)
}

fn place_file() -> std::path::PathBuf {
    state_file("mistral-place.txt")
}

pub unsafe fn show(inst: HINSTANCE) {
    let mut h = HWND(WIN.load(Relaxed) as *mut c_void);
    if h.is_invalid() {
        let icon = logo_icon(32).unwrap_or_default();
        let wc = WNDCLASSW { lpfnWndProc: Some(proc), hInstance: inst, lpszClassName: w!("shellbits_mistral"), hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(), hIcon: icon, ..Default::default() };
        RegisterClassW(&wc);
        let Ok(w_) = CreateWindowExW(WINDOW_EX_STYLE(0), w!("shellbits_mistral"), w!("Mistral Code"), WS_OVERLAPPEDWINDOW | WS_CLIPCHILDREN, CW_USEDEFAULT, CW_USEDEFAULT, 1400, 900, None, None, Some(inst), None) else { return };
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
        // the mark in the title bar, taskbar and Alt+Tab
        if let Some(i) = logo_icon(GetSystemMetrics(SM_CXSMICON).max(16) as u32) {
            SendMessageW(h, WM_SETICON, Some(WPARAM(ICON_SMALL as usize)), Some(LPARAM(i.0 as isize)));
        }
        if let Some(i) = logo_icon(48) {
            SendMessageW(h, WM_SETICON, Some(WPARAM(ICON_BIG as usize)), Some(LPARAM(i.0 as isize)));
        }
        place_edit(h);
    }
    crate::flyout::show_painted(h, SW_SHOW); // painted before it appears: never an empty frame
    crate::flyout::force_foreground(h);
    let _ = SetFocus(Some(HWND(EDIT.load(Relaxed) as *mut c_void)));
}


/// Where the window opens: the folder given, else the folder it was started from (a terminal), else
/// the last folder a session was started in, else your user folder.
pub fn start_folder(arg: Option<&str>, cwd: Option<&str>, exe_dir: Option<&str>, saved: Option<&str>, home: &str) -> String {
    let usable = |d: &&str| {
        let l = d.to_lowercase();
        std::path::Path::new(d).is_dir() && !l.ends_with("\\system32") && Some(l.as_str()) != exe_dir.map(|e| e.to_lowercase()).as_deref()
    };
    if let Some(a) = arg.filter(|a| std::path::Path::new(a).is_dir()) {
        return std::path::absolute(a).map(|p| p.display().to_string()).unwrap_or_else(|_| a.to_string());
    }
    cwd.filter(usable).filter(|c| !c.eq_ignore_ascii_case(home)).or(saved.map(str::trim).filter(|s| std::path::Path::new(s).is_dir())).unwrap_or(home).to_string()
}

/// `shellbits --mistral [folder]`, or this program renamed mistral-code.exe: the window on its own
/// with its own message loop. Closing it ends the program, and Vibe with it.
pub unsafe fn run(folder: Option<String>) -> windows::core::Result<()> {
    use windows::Win32::System::Com::*;
    let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
    let _ = windows::Win32::UI::HiDpi::SetProcessDpiAwarenessContext(windows::Win32::UI::HiDpi::DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    BufferedPaintInit()?;
    crate::dialog::set_theme(crate::dialog::MISTRAL); // this window's own dialogs: black and white, flat, animated
    crate::menu::set_theme(0x151515, 0x262626, 0x2A2A2A); // and its menus: the same black surface
    let home = std::env::var("USERPROFILE").unwrap_or_else(|_| "C:\\".into());
    let cwd = std::env::current_dir().ok().map(|d| d.display().to_string());
    let exe_dir = std::env::current_exe().ok().and_then(|e| e.parent().map(|p| p.display().to_string()));
    let saved = std::fs::read_to_string(state_file("mistral-folder.txt")).ok();
    let f = start_folder(folder.as_deref(), cwd.as_deref(), exe_dir.as_deref(), saved.as_deref(), &home);
    set_settings(|s| s.folder = f);
    load_saved_config();
    let _ = std::fs::remove_file(state_file("mistral-layout.txt")); // widths from the old dividers
    let _ = std::fs::remove_file(state_file("mistral-folded.txt")); // groups folded by the old folder-based sidebar
    if let Some(v) = std::fs::read_to_string(state_file("mistral-sessions.json")).ok().and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok()) {
        *SESSIONS.lock().unwrap() = sessions_from_json(&v);
    }
    if config_value("mode") == "auto-approve" {
        set_current(&mut CONFIG.lock().unwrap(), "mode", "accept-edits"); // never unasked
    }
    let inst: HINSTANCE = windows::Win32::System::LibraryLoader::GetModuleHandleW(None)?.into();
    show(inst);
    let mut msg = MSG::default();
    while GetMessageW(&mut msg, None, 0, 0).as_bool() {
        let _ = TranslateMessage(&msg);
        DispatchMessageW(&msg);
    }
    stop_acp();
    Ok(())
}

/// `shellbits --snapshot-mistral out.bmp`: the window drawn off-screen at 1920x1032 with your newest
/// session open (MISTRAL_SESSION=<words of a title> picks another; MISTRAL_PANE=files|diff|settings
/// opens a pane; SHELLBITS_PAGE=2 the Skills page). Nothing is sent to the model.
pub unsafe fn snapshot(path: &str) -> windows::core::Result<()> {
    std::env::set_var("SHELLBITS_SNAPSHOT", "1");
    let (w, h) = (1920, 1032);
    load_saved_config();
    fetch_plan();
    let sessions = match list_sessions() {
        Ok(s) => s,
        Err(e) => {
            *VIBE_ERR.lock().unwrap() = Some(e);
            Vec::new()
        }
    };
    SIDE_HIDDEN.store(std::env::var_os("MISTRAL_SIDE_HIDDEN").is_some(), Relaxed);
    let want = std::env::var("MISTRAL_SESSION").unwrap_or_default().to_lowercase();
    let pick = sessions.iter().position(|s| !want.is_empty() && s.title.to_lowercase().contains(&want)).unwrap_or(0);
    *SESSIONS.lock().unwrap() = sessions.clone();
    if let Some(first) = sessions.get(pick).cloned().filter(|_| want != "none") {
        set_settings(|s| {
            s.folder = first.cwd.clone();
            s.session = Some(first.id.clone());
        });
        if let Err(e) = load_session(&first.id, &first.cwd, true) {
            open_failed(&first.id, &e);
        }
        match std::env::var("MISTRAL_PANE").unwrap_or_default().as_str() {
            "files" => UI.with(|u| {
                let u = &mut *u.borrow_mut();
                (u.pane, u.pane_files, u.pane_dir) = (Some(Pane::Files), list_dir(&first.cwd), first.cwd.clone());
            }),
            "settings" => UI.with(|u| u.borrow_mut().pane = Some(Pane::Settings)),
            "diff" => {
                UI.with(|u| u.borrow_mut().pane = Some(Pane::Diff));
                load_diff(first.cwd.clone());
                std::thread::sleep(std::time::Duration::from_millis(1500)); // let git answer
            }
            _ => {}
        }
    }
    std::thread::sleep(std::time::Duration::from_millis(300)); // the plan label and git counts
    if std::env::var_os("MISTRAL_WAIT_MCP").is_some() {
        // render the connectors once every server has answered or failed (up to 2 minutes)
        check_mcp(&settings().folder);
        for _ in 0..1200 {
            if MCP_LIVE.lock().unwrap().as_ref().is_none_or(|x| x.1.values().all(|v| v.0 != 0)) { break; }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
    }
    let r = UI.with(|u| -> windows::core::Result<()> {
        let mut ui = u.borrow_mut();
        ui.gfx = Some(make_gfx(None)?);
        let bi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER { biSize: size_of::<BITMAPINFOHEADER>() as u32, biWidth: w, biHeight: -h, biPlanes: 1, biBitCount: 32, ..Default::default() },
            ..Default::default()
        };
        let mut bits = std::ptr::null_mut();
        let dib = CreateDIBSection(None, &bi, DIB_RGB_COLORS, &mut bits, None, 0)?;
        let dc = CreateCompatibleDC(None);
        let old = SelectObject(dc, dib.into());
        let rt = ui.gfx.as_ref().unwrap().dc_rt.clone().unwrap();
        rt.BindDC(dc, &RECT { left: 0, top: 0, right: w, bottom: h })?;
        rt.SetDpi(96.0, 96.0);
        rt.BeginDraw();
        draw(&mut ui, w as f32, h as f32, true)?;
        draw(&mut ui, w as f32, h as f32, true)?; // the second frame has the git counts and laid-out items
        rt.EndDraw(None, None)?;
        let _ = GdiFlush();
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
    });
    stop_acp();
    r
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn chunks_stream_into_one_reply_and_one_thought() {
        let mut log = Vec::new();
        let up = |kind: &str, id: &str, t: &str| json!({ "sessionUpdate": kind, "messageId": id, "content": { "type": "text", "text": t } });
        assert!(apply_update(&up("agent_thought_chunk", "r1", "The user"), &mut log, false));
        apply_update(&up("agent_thought_chunk", "r1", " wants a file"), &mut log, false);
        apply_update(&up("agent_message_chunk", "a1", "Created"), &mut log, false);
        apply_update(&up("agent_message_chunk", "a1", " hello.txt."), &mut log, false);
        assert_eq!(log.len(), 2);
        assert_eq!((log[0].kind.clone(), log[0].tool.as_str(), log[0].text.as_str()), (Kind::Tool, "Thinking", "The user wants a file"));
        assert_eq!((log[1].kind.clone(), log[1].text.as_str()), (Kind::Assistant, "Created hello.txt."));
        // a new message id is a new reply
        apply_update(&up("agent_message_chunk", "a2", "Next"), &mut log, false);
        assert_eq!(log.len(), 3);
    }

    #[test]
    fn text_after_stop_joins_its_message() {
        let mut log = Vec::new();
        let up = |t: &str| json!({ "sessionUpdate": "agent_message_chunk", "messageId": "a1", "content": { "type": "text", "text": t } });
        apply_update(&up("The keeper"), &mut log, false);
        log.push(Entry::new(Kind::Info, "a note"));
        apply_update(&up(" slept."), &mut log, false);
        assert_eq!((log.len(), log[0].text.as_str()), (2, "The keeper slept."));
    }

    #[test]
    fn your_message_comes_from_history_only() {
        let mut log = Vec::new();
        let u = json!({ "sessionUpdate": "user_message_chunk", "messageId": "u1", "content": { "type": "text", "text": "hi" } });
        assert!(!apply_update(&u, &mut log, false)); // live: already shown when sent
        assert!(log.is_empty());
        assert!(apply_update(&u, &mut log, true));
        apply_update(&json!({ "sessionUpdate": "user_message_chunk", "messageId": "u1", "content": { "type": "image", "data": "AAAA" } }), &mut log, true);
        assert_eq!((log.len(), log[0].text.as_str(), log[0].images.len()), (1, "hi", 1));
    }

    #[test]
    fn steps_take_title_diff_result_and_failure() {
        let mut log = Vec::new();
        apply_update(&json!({ "sessionUpdate": "tool_call", "toolCallId": "t1", "title": "Writing C:\\p\\a.txt", "kind": "edit", "status": "in_progress",
            "content": [{ "type": "diff", "path": "/p/a.txt", "newText": "one\ntwo" }], "locations": [{ "path": "C:\\p\\a.txt" }] }), &mut log, false);
        apply_update(&json!({ "sessionUpdate": "tool_call_update", "toolCallId": "t1", "status": "completed" }), &mut log, false);
        assert_eq!(log.len(), 1);
        let e = &log[0];
        assert_eq!((e.tool.as_str(), e.input.as_str(), e.changes, e.failed), ("edit", "C:\\p\\a.txt", (2, 0), false));
        assert_eq!(e.text, "Writing C:\\p\\a.txt\n+ one\n+ two");
        apply_update(&json!({ "sessionUpdate": "tool_call", "toolCallId": "t2", "title": "bash: ls", "kind": "execute", "status": "in_progress" }), &mut log, false);
        apply_update(&json!({ "sessionUpdate": "tool_call_update", "toolCallId": "t2", "status": "failed", "rawOutput": { "stdout": "", "stderr": "no such file\n" } }), &mut log, false);
        assert_eq!((log[1].text.as_str(), log[1].result.as_str(), log[1].failed), ("bash: ls", "no such file", true));
        assert_eq!(outputs(&log), vec!["C:\\p\\a.txt".to_string()]);
        assert_eq!(session_changes(&log), (2, 0));
        assert_eq!(summary(&[log[0].tool.as_str(), log[1].tool.as_str()]), "Edited a file, ran a command");
        assert_eq!(single_step("edit", "C:\\p\\a.txt"), Some(("Edited", "a.txt".to_string())));
    }

    #[test]
    fn failed_mcp_server_is_a_note_not_a_reply() {
        let mut log = Vec::new();
        let u = json!({ "sessionUpdate": "agent_message_chunk", "messageId": "m", "content": { "type": "text", "text": "MCP server 'desktop' failed to connect: mcp_transport_failed." } });
        assert!(!apply_update(&u, &mut log, false));
        assert!(log.is_empty());
        assert!(MCP_FAILED.lock().unwrap().contains(&"desktop".to_string()));
    }

    #[test]
    fn question_cards_ask_one_at_a_time_then_answer() {
        let p = json!({ "message": "Pick", "requestedSchema": { "properties": {
            "a": { "type": "string", "description": "Which colour?", "oneOf": [{ "const": "r", "title": "Red" }, { "const": "g", "title": "Green" }] },
            "b": { "type": "array", "description": "Sizes?", "items": { "anyOf": [{ "const": "s", "title": "Small" }] } } } } });
        let (t, o) = elicit_card(&p, &[]).unwrap();
        assert!(t.starts_with("Pick\n\nQuestion 1 of 2\nWhich colour?"));
        assert_eq!(o, vec!["Red", "Green"]);
        assert_eq!(elicit_card(&p, &["Green".into()]).unwrap().1, vec!["Small"]);
        assert!(elicit_card(&p, &["Green".into(), "Small".into()]).is_none());
        assert_eq!(elicit_answer(&p, &["Green".into(), "Small".into()]), json!({ "action": "accept", "content": { "a": "g", "b": ["s"] } }));
    }

    #[test]
    fn config_options_and_mode_cycle() {
        let cfg = json!([{ "id": "model", "currentValue": "m1", "options": [{ "value": "m1", "name": "Mistral Large 4" }, { "value": "m2", "name": "GLM" }] }]);
        let (cur, opts) = config_of(&cfg, "model").unwrap();
        assert_eq!((cur.as_str(), opts[0].1.as_str(), opts.len()), ("m1", "Mistral Large 4", 2));
        let mut c = cfg.clone();
        set_current(&mut c, "model", "m2");
        assert_eq!(config_of(&c, "model").unwrap().0, "m2");
        // a model the local config and the catalog both list shows once
        let dup = json!([{ "id": "model", "currentValue": "g1", "options": [
            { "value": "l1", "name": "Mistral Large 4" }, { "value": "g1", "name": "GLM-5.3" },
            { "value": "l2", "name": "Mistral Large 4" }, { "value": "g2", "name": "GLM 5.3" }, { "value": "d", "name": "DeepSeek V4.1" }] }]);
        let v: Vec<String> = config_of(&dup, "model").unwrap().1.into_iter().map(|o| o.0).collect();
        assert_eq!(v, ["l2", "g1", "d"]);
        // the same model's other id: what is tried when Vibe refuses the one shown
        assert_eq!(same_named(&dup, "model", "l2"), ["l1"]);
        assert_eq!(same_named(&dup, "model", "g1"), ["g2"]);
        assert!(same_named(&dup, "model", "d").is_empty() && same_named(&dup, "model", "nope").is_empty() && same_named(&dup, "mode", "l2").is_empty());
        let modes: Vec<String> = ["ask", "accept-edits", "auto-approve", "planner"].iter().map(|s| s.to_string()).collect();
        assert_eq!(next_mode(&modes, "accept-edits").as_deref(), Some("planner")); // auto-approve is skipped
        assert_eq!(next_mode(&modes, "planner").as_deref(), Some("ask"));
    }

    #[test]
    fn sidebar_groups_by_time_and_folds_agent_runs() {
        let now = 1_795_900_000u64; // 2026-11-28 21:06 UTC
        let at = |id: &str, cwd: &str, ago: u64| SessionInfo { id: id.into(), title: id.into(), cwd: cwd.into(), modified: now - ago };
        let s = vec![
            at("a", "C:/Tools/app", 60),
            at("b", "C:/Tools/app", 86_400),
            at("c", "E:/MySimGodot-wt-hud", 60),
            at("d", "C:/Users/x/7c29e3f3-77d9-455b-8fe5-3fcef82a6259", 60),
            at("e", "C:/Desktop", 3 * 86_400),
            at("f", "C:/Desktop", 30 * 86_400),
            at("p", "E:/MySimGodot-wt-car", 30 * 86_400),
        ];
        let (none, no_hidden) = (std::collections::HashSet::new(), Vec::<String>::new());
        let g = group_by_time(&s, &["p".into()], "", &no_hidden, false, now, 0, &[]);
        let names: Vec<(&str, usize)> = g.iter().map(|g| (g.0.as_str(), g.1.len())).collect();
        assert_eq!(names, [("Pinned", 1), ("Today", 1), ("Yesterday", 1), ("This week", 1), ("Earlier", 1), (AGENT_RUNS, 2)]);
        assert!(is_folded(&none, AGENT_RUNS) && !is_folded(&none, "Today"));
        assert!(!agent_run_folder("C:/Tools/rusty-windows"));
        // the day turns at local midnight, not UTC's
        let late = vec![at("x", "C:/a", 3 * 3600)]; // 18:06 UTC, now 21:06 UTC: in India 23:36 and 02:36 the next day
        assert_eq!(group_by_time(&late, &[], "", &no_hidden, false, now, 0, &[])[0].0, "Today");
        assert_eq!(group_by_time(&late, &[], "", &no_hidden, false, now, 19_800, &[])[0].0, "Yesterday");
    }

    #[test]
    fn times_titles_and_sessions() {
        assert_eq!(iso_secs("1970-01-02T00:00:00Z"), 86_400);
        assert_eq!(iso_secs("2026-11-28T07:07:51.376000+00:00"), 1_795_849_671);
        assert_eq!(iso_secs("2026-11-28T12:37:51+05:30"), 1_795_849_671);
        assert_eq!(clean_title("\u{feff}\n  You are careful.\nMore"), "You are careful.");
        assert_eq!(clean_title(""), "New session");
        let r = json!({ "sessions": [{ "sessionId": "s1", "cwd": "C:\\x", "title": "T", "updatedAt": "1970-01-01T00:01:00Z" }] });
        let s = sessions_of(&r);
        assert_eq!((s[0].id.as_str(), s[0].modified), ("s1", 60));
    }

    #[test]
    fn mcp_servers_and_skills_from_files() {
        let toml = "active_model = \"x\"\n[[mcp_servers]]\nname = \"fetch\"\ntransport = \"stdio\"\n[[mcp_servers]]\nname = 'web'\ntransport = \"http\"\n[tools.bash]\nname = \"not a server\"\n";
        assert_eq!(mcp_servers(toml), vec![("fetch".to_string(), "stdio".to_string()), ("web".to_string(), "http".to_string())]);
        assert_eq!(skill_meta("---\nname: debug\ndescription: \"Find the cause\"\n---\nbody"), (Some("debug".to_string()), "Find the cause".to_string()));
        assert_eq!(plan_from_cache(r#"{"a":{"stored_at_timestamp":1,"payload":{"plan_name":"free"}},"b":{"stored_at_timestamp":2,"payload":{"plan_name":"pro"}}}"#).as_deref(), Some("Pro"));
    }

    #[test]
    fn messages_carry_pictures_and_text_files() {
        let read = |p: &str| match p.rsplit(['\\', '/']).next() { Some("a.png") => Some(vec![1, 2, 3]), Some("n.txt") => Some(b"notes".to_vec()), _ => None };
        let (shown, blocks) = message_content("see @a.png and @n.txt please", "C:\\w", read);
        assert_eq!(shown, "see [image: a.png] and @n.txt please");
        let b = blocks.as_array().unwrap();
        assert_eq!((b[0]["type"].as_str(), b[0]["mimeType"].as_str(), b[0]["data"].as_str()), (Some("image"), Some("image/png"), Some("AQID")));
        assert_eq!(b[1]["text"], shown);
        assert_eq!((b[2]["resource"]["uri"].as_str(), b[2]["resource"]["text"].as_str()), (Some("file:///C:/w/n.txt"), Some("notes")));
    }

    #[test]
    fn opening_a_session_does_not_reorder_the_list() {
        let s = |id: &str, m: u64| SessionInfo { id: id.into(), title: id.into(), cwd: String::new(), modified: m };
        let ids = |v: Vec<SessionInfo>| v.into_iter().map(|x| x.id).collect::<Vec<_>>();
        let old = vec![s("a", 20), s("b", 10)];
        // Vibe moved b's time because it was opened: the order stays
        assert_eq!(ids(stable_order(&old, vec![s("a", 20), s("b", 30)], &[])), ["a", "b"]);
        // b had a message here: it moves up; a new session comes in by its own time
        assert_eq!(ids(stable_order(&old, vec![s("a", 20), s("b", 30), s("c", 25)], &["b".into()])), ["b", "c", "a"]);
    }

    #[test]
    fn session_cache_round_trips() {
        let l = vec![SessionInfo { id: "a".into(), title: "T \"q\"".into(), cwd: "C:\\x".into(), modified: 5 }];
        let back = sessions_from_json(&serde_json::from_str(&sessions_json(&l).to_string()).unwrap());
        assert_eq!((back[0].id.as_str(), back[0].title.as_str(), back[0].cwd.as_str(), back[0].modified), ("a", "T \"q\"", "C:\\x", 5));
    }

    #[test]
    fn suggestion_list_filters_as_you_type() {
        let cmds: Vec<(String, String)> = [("clear", "New"), ("compact", "Shrink"), ("code-review", "Review"), ("debug", "Fix")].iter().map(|(a, b)| (a.to_string(), b.to_string())).collect();
        let files = vec!["src/".to_string(), "src/main.rs".to_string(), "my notes.md".to_string()];
        let (tok, v) = suggestions("/co", &cmds, &files).unwrap();
        assert_eq!((tok.as_str(), v.iter().map(|x| x.0.as_str()).collect::<Vec<_>>()), ("/co", vec!["/compact", "/code-review"]));
        assert!(suggestions("/co x", &cmds, &files).is_none()); // past the command: no list
        assert!(suggestions("hello", &cmds, &files).is_none());
        let (tok, v) = suggestions("look at @main", &cmds, &files).unwrap();
        assert_eq!((tok.as_str(), v[0].0.as_str()), ("@main", "@src/main.rs"));
        assert_eq!(complete("look at @main", "@main", "@src/main.rs"), "look at @src/main.rs ");
        assert_eq!(complete("@my", "@my", "@my notes.md"), "@\"my notes.md\" ");
        assert_eq!(complete("/co", "/co", "/compact"), "/compact ");
        assert_eq!(complete(" ", "@a", "@b"), " @b "); // once a crash: the text no longer ends with the token
    }

    #[test]
    fn folder_servers_count_only_in_trusted_folders() {
        let t = "trusted = ['C:\\Users\\me\\Projects', \"D:\\\\work\"]\nuntrusted = [\n  'C:\\Users\\me\\Projects\\odd',\n]\n";
        assert!(folder_trusted(t, r"C:\Users\me\Projects\app"));
        assert!(folder_trusted(t, r"c:/users/me/projects/"));
        assert!(folder_trusted(t, r"D:\work\x\y"));
        assert!(!folder_trusted(t, r"C:\Users\me\Projects\odd\deeper")); // the closest decision wins
        assert!(!folder_trusted(t, r"C:\Users\me\Downloads"));
        assert!(!folder_trusted("", r"C:\a"));
    }

    #[test]
    fn mcp_servers_start_as_vibe_starts_them() {
        let toml = r#"active_model = "x"
[[mcp_servers]]
name = "desktop"
transport = "stdio"
command = "C:\\Program Files\\nodejs\\node.exe"
args = [
    "C:\\a b\\index.js",
    '--flag=[1]',
]
startup_timeout_sec = 90

[[mcp_servers]]
name = "web"
transport = "http"
url = "https://example.com/mcp"

[[mcp_servers]]
name = "computer"
command = ["C:\\x\\mistral-code.exe", "--computer-mcp"] # the app itself

[[mcp_servers]]
name = "files"
transport = "stdio"
command = "npx -y @mcp/server-filesystem \"C:\\my work\""
env = { API_KEY = "a,b", "MODE" = 'x' }
cwd = 'C:\w'

[[mcp_servers]]
name = "gh"
command = "gh-mcp"
[mcp_servers.env]
TOKEN = "t"
[tools.bash]
shell = "bash"
"#;
        let l = mcp_launch(toml);
        assert_eq!(l.len(), 4, "{l:?}"); // the http one is not started
        assert_eq!((l[0].name.as_str(), &l[0].argv, l[0].secs), ("desktop", &vec![r"C:\Program".to_string(), r"Files\nodejs\node.exe".into(), r"C:\a b\index.js".into(), "--flag=[1]".into()], 90));
        assert_eq!((l[1].name.as_str(), &l[1].argv, l[1].secs), ("computer", &vec![r"C:\x\mistral-code.exe".to_string(), "--computer-mcp".into()], 60));
        // a command line written as one string (as "Add server" saves it) is split as Vibe splits it
        assert_eq!(l[2].argv, vec!["npx", "-y", "@mcp/server-filesystem", r"C:\my work"]);
        assert_eq!(l[2].env, vec![("API_KEY".to_string(), "a,b".to_string()), ("MODE".into(), "x".into())]);
        assert_eq!(l[2].cwd.as_deref(), Some(r"C:\w"));
        assert_eq!(l[3].env, vec![("TOKEN".to_string(), "t".to_string())]);
        assert_eq!(split_command(r#"a  "b c" d'e f'g """#), vec!["a", "b c", "de fg", ""]);
        // a program that is not there, or one that exits with an error, fails with the reason
        let run = |argv: &[&str], env: &[(&str, &str)]| McpRun { argv: argv.iter().map(|s| s.to_string()).collect(), env: env.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect(), secs: 5, ..Default::default() };
        let tmp = std::env::temp_dir().display().to_string();
        assert!(mcp_answers(&run(&["C:\\no\\such\\program.exe"], &[]), &tmp).unwrap_err().contains("could not start"));
        assert!(mcp_answers(&run(&["cmd.exe", "/c", "echo broken 1>&2"], &[]), &tmp).unwrap_err().contains("broken"));
        // its environment reaches it, and a bare name is found on PATH ("cmd" is cmd.exe)
        assert!(mcp_answers(&run(&["cmd", "/c", "echo %MCP_TEST_VAR% 1>&2"], &[("MCP_TEST_VAR", "seen-it")]), &tmp).unwrap_err().contains("seen-it"));
        // a path split at its space is joined back, as Windows does for Vibe
        let node = std::env::var("ProgramFiles").unwrap_or_default() + r"\nodejs\node.exe";
        if node.contains(' ') && std::path::Path::new(&node).is_file() {
            let words: Vec<&str> = node.split(' ').chain(["-e", "console.error('joined')"]).collect();
            assert!(mcp_answers(&run(&words, &[]), &tmp).unwrap_err().contains("joined"));
        }
    }

    #[test]
    fn mcp_servers_are_added_switched_and_removed_in_config() {
        let base = "active_model = \"x\"\n\n[[mcp_servers]]\nname = \"fetch\"\ntransport = \"stdio\"\ncommand = \"uvx\"\nargs = [\"mcp-server-fetch\"]\n\n[tools.bash]\nallow = [\"echo\"]\n";
        let added = mcp_add(base, "files", "npx -y @mcp/server-filesystem \"C:\\work\"");
        assert!(added.contains("[[mcp_servers]]\nname = \"files\"\ntransport = \"stdio\"\ncommand = \"npx -y @mcp/server-filesystem \\\"C:\\\\work\\\"\"\n"));
        assert_eq!(mcp_servers(&added).iter().map(|x| x.0.as_str()).collect::<Vec<_>>(), ["fetch", "files"]);
        let web = mcp_add(base, "web", "https://example.com/mcp");
        assert!(web.contains("transport = \"streamable-http\"\nurl = \"https://example.com/mcp\""));
        let off = mcp_set_disabled(&added, "fetch", true).unwrap();
        assert_eq!(mcp_disabled(&off), vec!["fetch".to_string()]);
        let on = mcp_set_disabled(&off, "fetch", false).unwrap();
        assert!(mcp_disabled(&on).is_empty());
        let gone = mcp_remove(&added, "fetch").unwrap();
        assert!(!gone.contains("mcp-server-fetch") && gone.contains("[tools.bash]") && gone.contains("name = \"files\""));
        assert!(mcp_remove(base, "nope").is_none());
    }

    #[test]
    fn agent_files_round_trip() {
        let t = agent_toml("Test writer", "Writes \"good\" tests", true, Some(&["read_file", "grep"]), "Be careful.");
        let a = agent_from_toml("test-writer", &t, "f.toml");
        assert_eq!((a.title.as_str(), a.desc.as_str(), a.sub), ("Test writer", "Writes \"good\" tests", true));
        assert!(t.contains("enabled_tools = [\"read_file\", \"grep\"]") && t.contains("instructions = \"\"\"\nBe careful.\n\"\"\""));
        assert!(!agent_from_toml("m", &agent_toml("M", "d", false, None, "x"), "").sub);
        assert_eq!(slug("  Test Writer!! v2 "), "test-writer-v2");
        assert_eq!((every(600), every(7200), every(45)), ("every 10 min".to_string(), "every 2 h".to_string(), "every 45 s".to_string()));
        assert_eq!(reach_label(&json!({ "enabled": true, "reachability": "needs_auth" })), "Needs sign-in");
        assert_eq!(reach_label(&json!({ "enabled": false, "reachability": "unknown" })), "Off");
        assert_eq!(loops_of(&json!({ "loops": [{ "id": "l1", "prompt": "check CI", "interval_seconds": 600 }] })), vec![("l1".to_string(), "check CI".to_string(), 600)]);
    }

    #[test]
    fn subagent_steps_carry_agent_task_and_answer() {
        let mut log = Vec::new();
        apply_update(&json!({ "sessionUpdate": "tool_call", "toolCallId": "t", "title": "task", "kind": "other", "status": "in_progress", "_meta": { "tool_name": "task", "agent": "explore", "task": "Find the config loader" } }), &mut log, false);
        assert_eq!((log[0].agent.as_str(), log[0].task.as_str(), log[0].status.as_str()), ("explore", "Find the config loader", "in_progress"));
        apply_update(&json!({ "sessionUpdate": "tool_call_update", "toolCallId": "t", "status": "completed", "_meta": { "agent": "explore", "turn_count": 4, "response": "It is in src/config.rs." } }), &mut log, false);
        assert_eq!((log[0].status.as_str(), log[0].turns, log[0].result.as_str()), ("completed", 4, "It is in src/config.rs."));
    }

    #[test]
    fn your_sent_message_learns_its_id_for_rewind() {
        let mut log = vec![Entry::new(Kind::User, "hi")];
        apply_update(&json!({ "sessionUpdate": "user_message_chunk", "messageId": "m1", "content": { "type": "text", "text": "hi" } }), &mut log, false);
        assert_eq!((log.len(), log[0].request_id.as_str()), (1, "m1"));
    }

    #[test]
    fn dividers_stay_within_reason() {
        assert_eq!(drag_to(0, 120.0, 1400.0), 200.0);
        assert_eq!(drag_to(0, 300.0, 1400.0), 300.0);
        assert_eq!(drag_to(1, 1000.0, 1400.0), 400.0);
        assert_eq!(drag_to(1, 1300.0, 1400.0), 260.0);
        assert!((drag_to(2, 700.0, 1400.0) - 0.5).abs() < 1e-6);
        assert_eq!(pretty("github_app"), "Github app");
    }

    #[test]
    fn only_what_changed_is_laid_out_again() {
        let spans = vec![(0, 1), (1, 4), (4, 5)];
        assert_eq!(relayout_from(&[1, 2, 3, 4, 5], &[1, 2, 3, 4, 5], &spans), None);
        assert_eq!(relayout_from(&[1, 2, 3, 4, 5], &[1, 2, 3, 4, 9], &spans), Some((1, 1))); // the group ending at 4 may grow
        assert_eq!(relayout_from(&[1, 2, 3, 4, 5], &[1, 2, 7, 4, 5], &spans), Some((1, 1)));
        assert_eq!(relayout_from(&[1, 2, 3, 4, 5], &[1, 2, 3, 4, 5, 6], &spans), Some((2, 4)));
        assert_eq!(relayout_from(&[], &[1], &[]), Some((0, 0)));
        let mut e = Entry::new(Kind::Assistant, "abc");
        let a = entry_sig(&e, false);
        e.text.push('d');
        assert_ne!(a, entry_sig(&e, false));
    }

    #[test]
    fn conversation_cache_round_trips() {
        let mut t = Entry::new(Kind::Tool, "bash: ls");
        (t.tool, t.result, t.failed, t.agent, t.task, t.status, t.turns) = ("execute".into(), "a\nb".into(), true, "explore".into(), "look".into(), "completed".into(), 3);
        let log = vec![Entry::new(Kind::User, "hi"), Entry::new(Kind::Assistant, "hello"), t, Entry::new(Kind::Permission, "Allow?")];
        let back = log_from_json(&serde_json::from_str(&log_to_json(&log).to_string()).unwrap());
        assert_eq!(back.len(), 3); // a waiting card is not kept
        assert_eq!((back[2].kind.clone(), back[2].result.as_str(), back[2].failed, back[2].agent.as_str(), back[2].turns), (Kind::Tool, "a\nb", true, "explore", 3));
    }

    #[test]
    fn subagent_work_reads_from_vibes_projection() {
        let e = serde_json::json!([
            { "type": "message", "role": "user", "content": [{ "type": "text", "text": "Find the loader" }] },
            { "type": "reasoning" },
            { "type": "effect", "detail": { "toolName": "file_system.grep", "input": { "pattern": "load_config" }, "display": { "verb": "Searching", "settledVerb": "Searched" } }, "state": { "status": "completed" } },
            { "type": "effect", "detail": { "toolName": "file_system.read_file", "input": { "path": "src/a.rs" }, "display": { "verb": "Reading" } }, "state": { "status": "running" } },
            { "type": "message", "role": "assistant", "content": [{ "type": "text", "text": "It is in src/config.rs." }] },
        ]);
        assert_eq!(work_lines(e.as_array().unwrap()), vec![
            (0, "Find the loader".to_string()),
            (1, "Searched grep: load_config".to_string()),
            (1, "Reading read file: src/a.rs".to_string()),
            (2, "It is in src/config.rs.".to_string()),
        ]);
        let t = mcp_add_list("a = 1\n", "computer", &["C:\\Tools\\x.exe", "--computer-mcp"]);
        assert!(t.contains("command = [\"C:\\\\Tools\\\\x.exe\", \"--computer-mcp\"]"), "{t}");
        assert_eq!(mcp_servers(&t), vec![("computer".to_string(), "stdio".to_string())]);
        assert!(mcp_add_list(&t, "computer", &["y"]).matches("[[mcp_servers]]").count() == 1); // replaced, not doubled
    }

    #[test]
    fn start_folder_order() {
        let home = std::env::temp_dir().display().to_string();
        assert_eq!(start_folder(None, Some(&home), None, Some("C:\\Windows"), &home), "C:\\Windows"); // from the shortcut
        assert_eq!(start_folder(None, Some("C:\\Windows\\System32"), None, None, &home), home);
        assert_eq!(start_folder(None, Some("C:\\Windows"), None, None, &home), "C:\\Windows");
        assert_eq!(start_folder(None, Some("C:\\Windows"), Some("c:\\windows"), Some("C:\\"), &home), "C:\\");
    }
    #[test]
    fn the_plan_budget_and_work_settings_read_as_given() {
        let r = json!({ "plan": { "title": "Free" }, "budget": { "usagePercentage": 81.89942814, "resetAt": "2027-01-01T00:00:00Z", "paygEnabled": false } });
        assert_eq!(account_of(&r), Some(("Free".to_string(), Some(81.89942814), "1 Jan".to_string())));
        // no budget (the model in use is not Mistral's): the plan is still known
        assert_eq!(account_of(&json!({ "plan": { "title": "Free" }, "budget": null })), Some(("Free".to_string(), None, String::new())));
        assert_eq!(account_of(&json!({ "status": "signed_out" })), None);
        assert_eq!(usage_chip(Some(81.9), 0.5, "Free"), "82% used  \u{00B7}  18% left");
        assert_eq!((usage_chip(None, 0.034, "Free"), usage_chip(None, 0.0, "Free"), usage_chip(None, 0.0, "")), ("$0.03 this session".to_string(), "Free plan".to_string(), String::new()));
        assert_eq!(usage_label(81.89942814), "82% used  \u{00B7}  18% left");
        assert_eq!((usage_label(0.0), usage_label(140.0)), ("0% used  \u{00B7}  100% left".to_string(), "100% used  \u{00B7}  0% left".to_string()));
        assert_eq!((reset_day("2026-12-31T23:00:00Z"), reset_day("soon"), reset_day("2026-13-01")), ("31 Dec".to_string(), String::new(), String::new()));
        assert_eq!(work_config(""), ("https://chat.mistral.ai/chat".to_string(), None, None));
        assert_eq!(work_config("port = 8765\nbridge=C:\\x\\start.vbs\n# note\nurl=\n"), ("https://chat.mistral.ai/chat".to_string(), Some("C:\\x\\start.vbs".to_string()), Some(8765)));
    }

    #[test]
    fn locked_models_are_listed_not_hidden() {
        let cache = r#"{
            "old": { "stored_at_timestamp": 1, "payload": { "models": [ { "label": "Old Model", "requires": null } ] } },
            "new": { "stored_at_timestamp": 9, "payload": { "models": [
                { "label": "Mistral Large 4", "requires": { "kind": "higher_plan" } },
                { "label": "Mistral Medium 3.5", "requires": null },
                { "label": "GLM 5.3 Flash (Mistral Hosted)", "requires": { "kind": "higher_plan" } },
                { "label": "GLM 5.3 Flash (Mistral Hosted)", "requires": null },
                { "label": "DeepSeek V4.1 Flash (Mistral Hosted)", "requires": { "kind": "higher_plan" } } ] } } }"#;
        let cat = catalog_models(cache);
        assert_eq!(cat.len(), 5); // the newest entry only
        let offered = vec![("mistral-medium-3.5".to_string(), "Mistral Medium 3.5".to_string(), String::new()), ("zai-glm-5-3-flash".to_string(), "GLM-5.3 Flash (Mistral Hosted)".to_string(), String::new())];
        // a locked twin of a model already offered is not listed again
        assert_eq!(locked_extra(&cat, &offered), ["Mistral Large 4", "DeepSeek V4.1 Flash (Mistral Hosted)"]);
        assert!(catalog_models("not json").is_empty() && catalog_models("{}").is_empty());
    }

    #[test]
    fn your_categories_group_sessions_after_pinned() {
        let now = 1_795_900_000u64;
        let at = |id: &str, ago: u64| SessionInfo { id: id.into(), title: id.into(), cwd: "C:/Desktop".into(), modified: now - ago };
        let s = vec![at("a", 60), at("b", 86_400), at("c", 60), at("p", 60), at("h", 60), at("w", 60)];
        let cats: Vec<(String, String)> = [("b", "School"), ("c", "games"), ("p", "School"), ("h", "School"), ("gone", "Old"), ("w", "school")].iter().map(|(i, n)| (i.to_string(), n.to_string())).collect();
        // "School" and "school" are one category; "Old" has no session left, so it has no heading
        let g = group_by_time(&s, &["p".into()], "", &["h".to_string()], true, now, 0, &cats);
        let shape: Vec<(&str, Vec<&str>)> = g.iter().map(|g| (g.0.as_str(), g.1.iter().map(|i| s[*i].id.as_str()).collect())).collect();
        assert_eq!(shape, [("Pinned", vec!["p"]), ("games", vec!["c"]), ("School", vec!["b", "w"]), ("Today", vec!["a"]), ("Archived", vec!["h"])]);
        assert_eq!(category_names(&cats), ["games", "Old", "School"]);
        assert_eq!(parse_categories("a\tSchool\n\nbad line\nb\t  Work stuff \n\tno id\nc\t"), [("a".to_string(), "School".to_string()), ("b".to_string(), "Work stuff".to_string())]);
        assert_eq!(clean_category("  My \n games  "), Some("My games".to_string()));
        assert_eq!((clean_category(""), clean_category("today"), clean_category("PINNED"), clean_category("Agent Runs")), (None, None, None, None));
        assert_eq!(clean_category(&"x".repeat(80)).unwrap().chars().count(), 32);
    }

    #[test]
    fn a_dropped_session_goes_where_the_group_says() {
        let cats = vec!["Games".to_string(), "School".to_string()];
        assert_eq!(drop_on("games", &cats), Drop::Category("Games".to_string()));
        assert_eq!(drop_on("Pinned", &cats), Drop::Pin);
        assert_eq!((drop_on("Today", &cats), drop_on("Earlier", &cats)), (Drop::NoCategory, Drop::NoCategory));
        assert_eq!((drop_on(AGENT_RUNS, &cats), drop_on("Archived", &cats), drop_on("Nowhere", &cats)), (Drop::Nothing, Drop::Nothing, Drop::Nothing));
    }

    #[test]
    fn loop_goes_again_only_after_a_normal_unfinished_reply() {
        assert_eq!(loop_step(true, Some("end_turn"), "Did step 2, moving on.", 0), LoopStep::Again);
        assert_eq!(loop_step(true, Some("end_turn"), "All checked.\n\nTASK COMPLETE", 3), LoopStep::Done);
        assert_eq!(loop_step(true, Some("end_turn"), "Done.\n**TASK COMPLETE.**\n", 3), LoopStep::Done);
        assert_eq!(loop_step(true, Some("end_turn"), "I will write TASK COMPLETE when finished.", 3), LoopStep::Again); // not on its own line
        assert_eq!(loop_step(true, Some("end_turn"), "still going", LOOP_CAP), LoopStep::Capped);
        for reason in [Some("cancelled"), Some("refusal"), Some("max_tokens"), None] {
            assert_eq!(loop_step(true, reason, "x", 0), LoopStep::Off); // Stop, an error or a limit ends the loop
        }
        assert_eq!(loop_step(false, Some("end_turn"), "x", 0), LoopStep::Off);
        assert!(LOOP_SAYS.starts_with("Carry on and keep working.") && LOOP_SAYS.ends_with(LOOP_DONE));
    }

    #[test]
    fn a_chosen_name_is_one_short_line() {
        assert_eq!(clean_name("  Ada \n the\tBuilder  "), "Ada the Builder");
        assert_eq!(clean_name(""), "");
        assert_eq!(clean_name(&"x".repeat(90)).chars().count(), 40);
    }

    #[test]
    fn a_session_from_a_newer_vibe_says_so() {
        let e = "invalid session checkpoint JSON: unknown field `committed_token_usage`, expected one of `checkpoint_version`, `context` at line 1 column 47";
        let m = open_error(e, "3.1.5");
        assert!(m.starts_with("Vibe 3.1.5 can't read this session's saved state") && m.ends_with(e));
        assert_eq!(open_error("no such session", ""), "Couldn't open this session: no such session");
    }
    #[test]
    fn highlight_ends_on_a_dollar_sign() {
        // "C:\$Recycle.Bin" once never returned: '$' starts a word but was not stepped over
        assert!(highlight("C:\\$Recycle.Bin\\$RYTAQZS.mkv 13.1 GB\n$ $$ a$b", "").iter().all(|t| t.2 == Tok::Number));
        let ps = highlight("$name = 1", "powershell");
        assert_eq!((ps[0].0, ps[0].1, ps[0].2), (0, 5, Tok::Keyword));
        assert!(crate::claude::highlight("$Recycle $", "").is_empty());
    }
}
