//! Notepad, laid out like Windows 11's: tab strip in the title bar, File / Edit / View row, the text,
//! and a status bar (line and column, character count, zoom, line ending, encoding).
//! The text itself is a standard Windows edit control, so typing, selection, undo and the clipboard
//! behave exactly as everywhere else.
//! ponytail: one document per window (no extra tabs, no session restore) and the plain edit control
//! (slow beyond a few MB); move to RichEdit and real tabs when that matters.

use std::cell::RefCell;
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
use windows::Win32::UI::Controls::*;
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::Shell::*;
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::flyout::{glyph, rect, rrect, utf16};
use crate::quick::rgb;

pub static WIN: AtomicIsize = AtomicIsize::new(0);

// ======================= text files =======================

#[derive(Clone, Copy, PartialEq, Debug, Default)]
pub enum Eol {
    #[default]
    Crlf,
    Lf,
    Cr,
}
#[derive(Clone, Copy, PartialEq, Debug, Default)]
pub enum Enc {
    #[default]
    Utf8,
    Utf8Bom,
    Utf16Le,
}
impl Eol {
    fn label(self) -> &'static str {
        ["Windows (CRLF)", "Unix (LF)", "Macintosh (CR)"][self as usize]
    }
    fn text(self) -> &'static str {
        ["\r\n", "\n", "\r"][self as usize]
    }
}
impl Enc {
    fn label(self) -> &'static str {
        ["UTF-8", "UTF-8 with BOM", "UTF-16 LE"][self as usize]
    }
}

/// A file's bytes as text, and how it was encoded.
pub fn decode(b: &[u8]) -> (String, Enc) {
    match b {
        [0xEF, 0xBB, 0xBF, rest @ ..] => (String::from_utf8_lossy(rest).into_owned(), Enc::Utf8Bom),
        [0xFF, 0xFE, rest @ ..] => (String::from_utf16_lossy(&rest.chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect::<Vec<_>>()), Enc::Utf16Le),
        _ => (String::from_utf8_lossy(b).into_owned(), Enc::Utf8),
    }
}

pub fn encode(s: &str, enc: Enc) -> Vec<u8> {
    match enc {
        Enc::Utf8 => s.as_bytes().to_vec(),
        Enc::Utf8Bom => [&[0xEF, 0xBB, 0xBF], s.as_bytes()].concat(),
        Enc::Utf16Le => [0xFF, 0xFE].into_iter().chain(s.encode_utf16().flat_map(u16::to_le_bytes)).collect(),
    }
}

/// The line ending a text uses (its first one; Windows' if it has none).
pub fn eol_of(s: &str) -> Eol {
    match s.find(['\r', '\n']).map(|i| &s[i..]) {
        Some(r) if r.starts_with("\r\n") => Eol::Crlf,
        Some(r) if r.starts_with('\n') => Eol::Lf,
        Some(_) => Eol::Cr,
        None => Eol::Crlf,
    }
}

/// Any mix of line endings -> `eol` everywhere. (The edit control wants CRLF; files get theirs back on save.)
pub fn with_eol(s: &str, eol: Eol) -> String {
    s.replace("\r\n", "\n").replace('\r', "\n").replace('\n', eol.text())
}

/// 1-based line and column of the caret, and the character count, for text as the edit control holds it
/// (UTF-16, CRLF). A line break counts as one character.
pub fn position(text: &[u16], caret: usize) -> (usize, usize, usize) {
    let before = &text[..caret.min(text.len())];
    let line = before.iter().filter(|c| **c == 10).count() + 1;
    let col = before.len() - before.iter().rposition(|c| *c == 10).map_or(0, |i| i + 1) + 1;
    (line, col, text.iter().filter(|c| **c != 13).count())
}

/// Where `needle` next occurs in `text`, ignoring letter case: forward from `from`, or backward
/// ending before `from`; the search wraps around the end of the text. Both are UTF-16.
/// ponytail: case folding is per UTF-16 unit (fine for everything but a few special letters).
pub fn find(text: &[u16], needle: &[u16], from: usize, forward: bool) -> Option<usize> {
    find_opts(text, needle, from, forward, false, false)
}

/// `find` with Notepad's two options: match case, and whole words only (no letter or digit on either side).
pub fn find_opts(text: &[u16], needle: &[u16], from: usize, forward: bool, case: bool, whole: bool) -> Option<usize> {
    let (t, n) = if case { (text.to_vec(), needle.to_vec()) } else { (folded(text), folded(needle)) };
    let wordy = |c: u16| char::from_u32(c as u32).is_some_and(|c| c.is_alphanumeric() || c == '_');
    if n.is_empty() || n.len() > t.len() {
        return None;
    }
    let last = t.len() - n.len();
    let at = |i: &usize| t[*i..*i + n.len()] == n[..] && (!whole || ((*i == 0 || !wordy(t[*i - 1])) && (*i + n.len() >= t.len() || !wordy(t[*i + n.len()]))));
    if forward {
        (from.min(last + 1)..=last).chain(0..from.min(last + 1)).find(at)
    } else {
        (0..from.min(last + 1)).rev().chain((from.min(last + 1)..=last).rev()).find(at)
    }
}

/// Lower-cased copy, unit by unit (so positions stay the same).
fn folded(t: &[u16]) -> Vec<u16> {
    t.iter().map(|c| char::from_u32(*c as u32).and_then(|c| c.to_lowercase().next()).filter(|l| (*l as u32) < 0x10000).map_or(*c, |l| l as u16)).collect()
}

/// Every occurrence of `needle` (letter case ignored, no overlaps) replaced by `with`; also how many.
pub fn replace_all(text: &[u16], needle: &[u16], with: &[u16]) -> (Vec<u16>, usize) {
    let (t, n) = (folded(text), folded(needle));
    let (mut out, mut i, mut count) = (Vec::with_capacity(text.len()), 0, 0);
    while i < text.len() {
        if !n.is_empty() && t[i..].starts_with(&n) {
            out.extend_from_slice(with);
            i += n.len();
            count += 1;
        } else {
            out.push(text[i]);
            i += 1;
        }
    }
    (out, count)
}

/// Where line `n` (1-based) starts in the text, if it has that many lines.
pub fn line_start(text: &[u16], n: usize) -> Option<usize> {
    match n {
        0 => None,
        1 => Some(0),
        _ => text.iter().enumerate().filter(|(_, c)| **c == 10).nth(n - 2).map(|(i, _)| i + 1),
    }
}

/// What is remembered between runs: zoom percent, word wrap, status bar ("zoom=120 wrap=0 status=1").
pub fn parse_prefs(s: &str) -> (i32, bool, bool) {
    let get = |key: &str, default: i32| s.split_whitespace().find_map(|t| t.strip_prefix(key)).and_then(|v| v.parse().ok()).unwrap_or(default);
    (get("zoom=", 100).clamp(10, 500), get("wrap=", 1) != 0, get("status=", 1) != 0)
}
fn prefs_file() -> std::path::PathBuf {
    std::path::PathBuf::from(std::env::var("LOCALAPPDATA").unwrap_or_default()).join("shellbits").join("notepad.txt")
}
fn save_prefs() {
    let Some((zoom, wrap, status)) = ST.with(|st| st.borrow().as_ref().map(|s| (s.zoom, s.wrap, s.status))) else { return };
    let f = prefs_file();
    if let Some(d) = f.parent() {
        let _ = std::fs::create_dir_all(d);
    }
    let _ = std::fs::write(f, format!("zoom={zoom} wrap={} status={}", wrap as u8, status as u8));
}

fn thousands(n: usize) -> String {
    crate::calc::grouped(&n.to_string())
}

// ======================= window =======================

const TABS: f32 = 42.0; // title bar with the tab strip
const MENU: f32 = 33.0; // File / Edit / View
const STATUS: f32 = 33.0;
const TAB_W: f32 = 200.0;
const MENUS: [(&str, f32, f32); 3] = [("File", 4.0, 48.0), ("Edit", 52.0, 100.0), ("View", 104.0, 156.0)];
const BASE_FONT: i32 = 15; // Consolas 11pt at 100%
const TIME_DATE: usize = 16;
const SPELL: usize = 25;
const FONT: usize = 26;
const MATCH_CASE: usize = 38;
const WHOLE_WORD: usize = 39;
static OPT_CASE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
static OPT_WORD: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
static OPT_SPELL: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);
/// The text font: face and pixel size at 100% zoom.
static TEXT_FONT: std::sync::Mutex<(String, i32)> = std::sync::Mutex::new((String::new(), BASE_FONT));

/// Extra settings: "spell=1", "case=0", "word=0", "font=Consolas", "size=15".
pub fn parse_extra(t: &str) -> (bool, bool, bool, String, i32) {
    let mut o = (true, false, false, "Consolas".to_string(), BASE_FONT);
    for l in t.lines() {
        match l.split_once('=') {
            Some(("spell", v)) => o.0 = v.trim() != "0",
            Some(("case", v)) => o.1 = v.trim() == "1",
            Some(("word", v)) => o.2 = v.trim() == "1",
            Some(("font", v)) if !v.trim().is_empty() => o.3 = v.trim().to_string(),
            Some(("size", v)) => o.4 = v.trim().parse().unwrap_or(BASE_FONT).clamp(8, 72),
            _ => {}
        }
    }
    o
}

fn extra_file() -> std::path::PathBuf {
    std::path::PathBuf::from(std::env::var("LOCALAPPDATA").unwrap_or_default()).join("shellbits").join("notepad-extra.txt")
}

fn load_extra() {
    let (spell, case, word, face, size) = parse_extra(&std::fs::read_to_string(extra_file()).unwrap_or_default());
    OPT_SPELL.store(spell, Relaxed);
    OPT_CASE.store(case, Relaxed);
    OPT_WORD.store(word, Relaxed);
    *TEXT_FONT.lock().unwrap() = (face, size);
}

fn save_extra() {
    let (face, size) = TEXT_FONT.lock().unwrap().clone();
    let b = |v: bool| if v { "1" } else { "0" };
    let _ = std::fs::create_dir_all(extra_file().parent().unwrap());
    let _ = std::fs::write(extra_file(), format!("spell={}\ncase={}\nword={}\nfont={face}\nsize={size}\n", b(OPT_SPELL.load(Relaxed)), b(OPT_CASE.load(Relaxed)), b(OPT_WORD.load(Relaxed))));
}

// command ids (menus, shortcuts)
const NEW: usize = 1;
const OPEN: usize = 2;
const SAVE: usize = 3;
const SAVE_AS: usize = 4;
const EXIT: usize = 5;
const PRINT: usize = 6;
const UNDO: usize = 10;
const CUT: usize = 11;
const COPY: usize = 12;
const PASTE: usize = 13;
const DELETE: usize = 14;
const SELECT_ALL: usize = 15;
const ZOOM_IN: usize = 20;
const ZOOM_OUT: usize = 21;
const ZOOM_RESET: usize = 22;
const STATUS_BAR: usize = 23;
const WRAP: usize = 24;
const FIND: usize = 30;
const FIND_NEXT: usize = 31;
const FIND_PREV: usize = 32;
const FIND_CLOSE: usize = 33;
const REPLACE: usize = 34;
const REPLACE_ONE: usize = 35;
const REPLACE_ALL: usize = 36;
const GOTO: usize = 37;
const CLOSE_TAB: usize = 40;
const NEXT_TAB: usize = 41;
const PREV_TAB: usize = 42;
const ROW2: f32 = 38.0; // the replace row under the find row
const FIND_H: f32 = 44.0; // the find bar, between the menu row and the text
const FIND_W: f32 = 260.0; // its text field

#[derive(Clone, Copy, PartialEq, Debug)]
enum Hit {
    Menu(usize),
    Min,
    Max,
    Close,
    Tab(usize),
    TabClose(usize),
    NewTab,
    FindNext,
    FindPrev,
    FindClose,
    ReplaceOne,
    ReplaceAll,
}

/// A tab that is not on screen: its document and where the caret was.
#[derive(Clone, Default)]
struct Doc {
    path: Option<String>,
    eol: Eol,
    enc: Enc,
    dirty: bool,
    text: Vec<u16>,
    sel: (u32, u32),
}

struct State {
    tabs: Vec<Doc>, // every tab; the one at `cur` is live in the fields below and the edit control
    cur: usize,
    edit: HWND,
    find: HWND,       // the find bar's text field (hidden until Ctrl+F)
    repl: HWND,       // the "replace with" field (Ctrl+H)
    mode: u8,         // what the bar is for: 0 find, 1 find and replace, 2 go to line
    note: String,     // shown in the bar: "3 replaced", "No such line"
    finding: bool,    // the find bar is open
    find_miss: bool,  // the last search found nothing
    font: HFONT,
    bg: HBRUSH,
    path: Option<String>,
    eol: Eol,
    enc: Enc,
    dirty: bool,
    zoom: i32, // percent
    status: bool,
    wrap: bool, // long lines wrap at the window edge (else a horizontal scroll bar)
    hover: Option<Hit>,
    pos: (usize, usize, usize), // line, column, characters
    gfx: Option<(ID2D1DCRenderTarget, IDWriteFactory, Option<ID2D1Bitmap>)>,
}

thread_local! {
    static ST: RefCell<Option<State>> = const { RefCell::new(None) };
}

fn name(path: &Option<String>) -> String {
    path.as_ref().and_then(|p| std::path::Path::new(p).file_name()).map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "Untitled".into())
}

/// Lines as printed: long ones broken at `cols` characters (the printer page has no word wrap of its own).
pub fn print_lines(text: &str, cols: usize) -> Vec<String> {
    let mut out = Vec::new();
    for line in text.replace("\r\n", "\n").split('\n') {
        let chars: Vec<char> = line.chars().collect();
        if chars.is_empty() {
            out.push(String::new());
        }
        for chunk in chars.chunks(cols.max(1)) {
            out.push(chunk.iter().collect());
        }
    }
    out
}

/// File > Print (Ctrl+P): Windows' print dialog, then the text in Consolas 10 pt with 1-inch margins and
/// the file name + page number at the foot of each page, like Notepad.
unsafe fn print(hwnd: HWND) {
    use windows::Win32::Storage::Xps::{EndDoc, EndPage, StartDocW, StartPage, DOCINFOW};
    use windows::Win32::UI::Controls::Dialogs::{PrintDlgW, PD_RETURNDC, PD_NOSELECTION, PD_NOPAGENUMS, PRINTDLGW};
    let edit = ST.with(|st| st.borrow().as_ref().map(|s| s.edit)).unwrap_or_default();
    let title = ST.with(|st| st.borrow().as_ref().map(|s| name(&s.path))).unwrap_or_default();
    let text = String::from_utf16_lossy(&edit_text(edit));
    let mut pd = PRINTDLGW { lStructSize: size_of::<PRINTDLGW>() as u32, hwndOwner: hwnd, Flags: PD_RETURNDC | PD_NOSELECTION | PD_NOPAGENUMS, ..Default::default() };
    if !PrintDlgW(&mut pd).as_bool() || pd.hDC.is_invalid() {
        return;
    }
    let dc = pd.hDC;
    let (dpx, dpy) = (GetDeviceCaps(Some(dc), LOGPIXELSX), GetDeviceCaps(Some(dc), LOGPIXELSY));
    let (pw, ph) = (GetDeviceCaps(Some(dc), HORZRES), GetDeviceCaps(Some(dc), VERTRES));
    let font = CreateFontW(-(10 * dpy / 72), 0, 0, 0, 400, 0, 0, 0, DEFAULT_CHARSET, OUT_DEFAULT_PRECIS, CLIP_DEFAULT_PRECIS, DEFAULT_QUALITY, 0, w!("Consolas"));
    let old = SelectObject(dc, font.into());
    let mut tm = TEXTMETRICW::default();
    let _ = GetTextMetricsW(dc, &mut tm);
    let (mx, my) = (dpx, dpy); // one inch
    let line_h = tm.tmHeight + tm.tmExternalLeading;
    let cols = ((pw - 2 * mx) / tm.tmAveCharWidth.max(1)).max(10) as usize;
    let per_page = ((ph - 2 * my - 2 * line_h) / line_h.max(1)).max(1) as usize;
    let lines = print_lines(&text, cols);
    let doc_name = HSTRING::from(title.as_str());
    let di = DOCINFOW { cbSize: size_of::<DOCINFOW>() as i32, lpszDocName: PCWSTR(doc_name.as_ptr()), ..Default::default() };
    if StartDocW(dc, &di) > 0 {
        for (page, chunk) in lines.chunks(per_page).enumerate() {
            let _ = StartPage(dc);
            for (i, l) in chunk.iter().enumerate() {
                let w: Vec<u16> = l.encode_utf16().collect();
                let _ = TextOutW(dc, mx, my + i as i32 * line_h, &w);
            }
            let foot: Vec<u16> = format!("{title}    Page {}", page + 1).encode_utf16().collect();
            let _ = TextOutW(dc, mx, ph - my, &foot);
            let _ = EndPage(dc);
        }
        let _ = EndDoc(dc);
    }
    SelectObject(dc, old);
    let _ = DeleteObject(font.into());
    let _ = DeleteDC(dc);
}

unsafe fn edit_text(edit: HWND) -> Vec<u16> {
    let n = GetWindowTextLengthW(edit) as usize;
    let mut buf = vec![0u16; n + 1];
    let got = GetWindowTextW(edit, &mut buf) as usize;
    buf.truncate(got);
    buf
}

unsafe fn retitle(hwnd: HWND) {
    let (title, _) = ST.with(|s| s.borrow().as_ref().map(|st| (format!("{}{} - Notepad", if st.dirty { "*" } else { "" }, name(&st.path)), ())).unwrap_or_default());
    let _ = SetWindowTextW(hwnd, &HSTRING::from(title));
    let _ = InvalidateRect(Some(hwnd), None, false);
}

/// Put the edit control between the menu row and the status bar, with its font at the current zoom.
unsafe fn arrange(hwnd: HWND) {
    let s = GetDpiForWindow(hwnd) as f32 / 96.0;
    let mut rc = RECT::default();
    let _ = GetClientRect(hwnd, &mut rc);
    let Some((edit, find, repl, finding, mode, status)) = ST.with(|st| st.borrow().as_ref().map(|s| (s.edit, s.find, s.repl, s.finding, s.mode, s.status))) else { return };
    let bar = if !finding { 0.0 } else if mode == 1 { FIND_H + ROW2 } else { FIND_H };
    let top = ((TABS + MENU + bar) * s) as i32;
    let bottom = rc.bottom - if status { (STATUS * s) as i32 } else { 0 };
    let _ = SetWindowPos(edit, None, 1, top, rc.right - 2, (bottom - top).max(0), SWP_NOZORDER);
    let f = find_field(rc.right as f32 / s);
    let place = |h: HWND, dy: f32, show: bool| {
        let _ = SetWindowPos(h, None, ((f.left + 8.0) * s) as i32, ((f.top + dy + 6.0) * s) as i32, ((f.right - f.left - 16.0) * s) as i32, ((f.bottom - f.top - 12.0) * s) as i32, SWP_NOZORDER | if show { SWP_SHOWWINDOW } else { SWP_HIDEWINDOW });
    };
    place(find, 0.0, finding);
    place(repl, ROW2, finding && mode == 1);
}

/// The find bar's field and its three buttons (next, previous, close), right-aligned.
fn find_field(w: f32) -> D2D_RECT_F {
    rect(w - FIND_W - 124.0, TABS + MENU + 6.0, w - 124.0, TABS + MENU + FIND_H - 6.0)
}
fn find_button(w: f32, k: usize) -> D2D_RECT_F {
    let x = w - 116.0 + k as f32 * 36.0;
    rect(x, TABS + MENU + 6.0, x + 32.0, TABS + MENU + FIND_H - 6.0)
}

fn replace_button(w: f32, k: usize) -> D2D_RECT_F {
    let (x0, x1) = [(w - 116.0, w - 58.0), (w - 54.0, w - 12.0)][k];
    rect(x0, TABS + MENU + ROW2 + 6.0, x1, TABS + MENU + ROW2 + FIND_H - 6.0)
}

/// Search from the selection for the find bar's text and select the match.
unsafe fn search(hwnd: HWND, forward: bool) {
    // nothing of ours is borrowed while the edit control is driven: it can call back into proc
    let Some((edit, field)) = ST.with(|st| st.borrow().as_ref().map(|s| (s.edit, s.find))) else { return };
    let (mut a, mut b) = (0u32, 0u32);
    SendMessageW(edit, EM_GETSEL, Some(WPARAM(&mut a as *mut _ as usize)), Some(LPARAM(&mut b as *mut _ as isize)));
    let needle = edit_text(field);
    let goto = ST.with(|st| st.borrow().as_ref().is_some_and(|s| s.mode == 2));
    let hit = if goto {
        // "go to line": the field holds a line number
        String::from_utf16_lossy(&needle).trim().parse().ok().and_then(|n| line_start(&edit_text(edit), n)).map(|i| (i, i))
    } else {
        // forward: after the current match; backward: before it
        find_opts(&edit_text(edit), &needle, if forward { b as usize } else { a as usize }, forward, OPT_CASE.load(Relaxed), OPT_WORD.load(Relaxed)).map(|i| (i, i + needle.len()))
    };
    if let Some((from, to)) = hit {
        SendMessageW(edit, EM_SETSEL, Some(WPARAM(from)), Some(LPARAM(to as isize)));
        SendMessageW(edit, EM_SCROLLCARET, None, None);
    }
    ST.with(|st| {
        if let Some(st) = st.borrow_mut().as_mut() {
            st.find_miss = hit.is_none(); // the bar then says so
            st.note = if hit.is_some() { String::new() } else if goto { "No such line".into() } else { "No results".into() };
        }
    });
    if goto && hit.is_some() {
        command(hwnd, FIND_CLOSE); // the caret is on the line: back to the text
        return;
    }
    refresh_position();
    let _ = InvalidateRect(Some(hwnd), None, false);
}

/// Replace the selected match (or everything, with `all`) with the replace field's text.
unsafe fn replace(hwnd: HWND, all: bool) {
    let Some((edit, field, repl)) = ST.with(|st| st.borrow().as_ref().map(|s| (s.edit, s.find, s.repl))) else { return };
    let (text, needle, mut with) = (edit_text(edit), edit_text(field), edit_text(repl));
    if needle.is_empty() {
        return;
    }
    with.push(0);
    let put = |from: usize, to: isize, new: &[u16]| {
        // through the control's own "replace selection", so Ctrl+Z undoes it
        SendMessageW(edit, EM_SETSEL, Some(WPARAM(from)), Some(LPARAM(to)));
        SendMessageW(edit, EM_REPLACESEL, Some(WPARAM(1)), Some(LPARAM(new.as_ptr() as isize)));
    };
    if all {
        let (mut new, count) = replace_all(&text, &needle, &with[..with.len() - 1]);
        if count > 0 {
            new.push(0);
            put(0, -1, &new);
        }
        ST.with(|st| {
            if let Some(st) = st.borrow_mut().as_mut() {
                (st.find_miss, st.note) = (count == 0, if count == 0 { "No results".into() } else { format!("{} replaced", thousands(count)) });
            }
        });
        refresh_position();
        let _ = InvalidateRect(Some(hwnd), None, false);
        return;
    }
    let (mut a, mut b) = (0u32, 0u32);
    SendMessageW(edit, EM_GETSEL, Some(WPARAM(&mut a as *mut _ as usize)), Some(LPARAM(&mut b as *mut _ as isize)));
    let (a, b) = (a as usize, (b as usize).min(text.len()));
    if b > a && folded(&text[a..b]) == folded(&needle) {
        put(a, b as isize, &with);
    }
    search(hwnd, true); // on to the next match
}

/// Format > Font: Windows' font dialog; the choice is kept for next time.
unsafe fn pick_font(hwnd: HWND) {
    use windows::Win32::UI::Controls::Dialogs::*;
    let (face, size) = TEXT_FONT.lock().unwrap().clone();
    let mut lf = LOGFONTW { lfHeight: -size, lfWeight: 400, ..Default::default() };
    for (d, c) in lf.lfFaceName.iter_mut().zip(face.encode_utf16().take(31)) { *d = c; }
    let mut cf = CHOOSEFONTW { lStructSize: std::mem::size_of::<CHOOSEFONTW>() as u32, hwndOwner: hwnd, lpLogFont: &mut lf, Flags: CF_SCREENFONTS | CF_INITTOLOGFONTSTRUCT | CF_NOVERTFONTS, ..Default::default() };
    if ChooseFontW(&mut cf).as_bool() {
        let n = lf.lfFaceName.iter().position(|&c| c == 0).unwrap_or(32);
        let px = (cf.iPointSize as f32 / 10.0 * 96.0 / 72.0).round() as i32;
        *TEXT_FONT.lock().unwrap() = (String::from_utf16_lossy(&lf.lfFaceName[..n]), px.clamp(8, 72));
        save_extra();
        set_font(hwnd);
    }
}

/// The word around position `at` in `text`: (start, end).
pub fn word_at(text: &[u16], at: usize) -> Option<(usize, usize)> {
    let wordy = |c: u16| char::from_u32(c as u32).is_some_and(|c| c.is_alphabetic() || c == '\'');
    if text.is_empty() { return None; }
    let at = at.min(text.len() - 1);
    if !wordy(text[at]) { return None; }
    let a = (0..at).rev().take_while(|&i| wordy(text[i])).last().unwrap_or(at);
    let b = (at..text.len()).take_while(|&i| wordy(text[i])).last().map_or(at, |i| i + 1);
    Some((a, b))
}

/// Up to five spellings Windows suggests for a word.
unsafe fn suggestions(word: &[u16]) -> Vec<String> {
    let Some(sc) = checker() else { return Vec::new() };
    let mut z = word.to_vec();
    z.push(0);
    let Ok(en) = sc.Suggest(PCWSTR(z.as_ptr())) else { return Vec::new() };
    let mut out = Vec::new();
    while out.len() < 5 {
        let mut s = [windows::core::PWSTR::null()];
        let mut got = 0u32;
        if en.Next(&mut s, Some(&mut got)).is_err() || got == 0 { break; }
        out.push(s[0].to_string().unwrap_or_default());
        CoTaskMemFree(Some(s[0].0 as *const c_void));
    }
    out
}

/// Right-click on a misspelled word: Windows' suggestions, add to dictionary, ignore, then the usual edit commands.
/// Returns false when the click is not on a misspelling (the control's own menu shows then).
unsafe fn spell_menu(edit: HWND, lp: LPARAM) -> bool {
    if !OPT_SPELL.load(Relaxed) || lp.0 == -1 {
        return false;
    }
    let mut pt = POINT { x: (lp.0 & 0xFFFF) as i16 as i32, y: ((lp.0 >> 16) & 0xFFFF) as i16 as i32 };
    let screen = pt;
    let _ = ScreenToClient(edit, &mut pt);
    let r = SendMessageW(edit, EM_CHARFROMPOS, None, Some(LPARAM(((pt.y as isize) << 16) | (pt.x as isize & 0xFFFF)))).0 as usize;
    // the answer carries 16 bits each: rebuild the full index from the line's start
    let line = (r >> 16) & 0xFFFF;
    let start = SendMessageW(edit, EM_LINEINDEX, Some(WPARAM(line)), None).0.max(0) as usize;
    let at = start + (((r & 0xFFFF) as isize - (start & 0xFFFF) as isize).rem_euclid(0x10000) as usize);
    let text = edit_text(edit);
    let Some((a, b)) = word_at(&text, at) else { return false };
    let word = &text[a..b];
    if misspelled(word).is_empty() {
        return false;
    }
    let list = suggestions(word);
    let m = CreatePopupMenu().unwrap_or_default();
    for (k, s) in list.iter().enumerate() {
        let _ = AppendMenuW(m, MF_STRING, 1000 + k, &HSTRING::from(s.as_str()));
    }
    if list.is_empty() {
        let _ = AppendMenuW(m, MF_STRING | MF_GRAYED, 0, w!("No suggestions"));
    }
    let _ = AppendMenuW(m, MF_SEPARATOR, 0, PCWSTR::null());
    let _ = AppendMenuW(m, MF_STRING, 990, w!("Add to dictionary"));
    let _ = AppendMenuW(m, MF_STRING, 991, w!("Ignore"));
    let _ = AppendMenuW(m, MF_SEPARATOR, 0, PCWSTR::null());
    for (t, id) in [("Undo", UNDO), ("Cut", CUT), ("Copy", COPY), ("Paste", PASTE), ("Delete", DELETE), ("Select all", SELECT_ALL)] {
        let _ = AppendMenuW(m, MF_STRING, id, &HSTRING::from(t));
    }
    let pick = crate::menu::track(m, edit, screen.x, screen.y, None) as i32 as usize;
    let _ = DestroyMenu(m);
    let w16 = String::from_utf16_lossy(word);
    match pick {
        k @ 1000..=1004 => {
            let rep = utf16(&format!("{}\0", list[k - 1000]));
            SendMessageW(edit, EM_SETSEL, Some(WPARAM(a)), Some(LPARAM(b as isize)));
            SendMessageW(edit, EM_REPLACESEL, Some(WPARAM(1)), Some(LPARAM(rep.as_ptr() as isize)));
        }
        990 | 991 => {
            if let Some(sc) = checker() {
                let _ = if pick == 990 { sc.Add(&HSTRING::from(&w16)) } else { sc.Ignore(&HSTRING::from(&w16)) };
            }
        }
        0 => {}
        id => _ = PostMessageW(GetParent(edit).ok(), WM_COMMAND, WPARAM(id), LPARAM(0)),
    }
    CHECKED.with(|c| c.borrow_mut().0.clear()); // check the screen again
    let _ = InvalidateRect(Some(edit), None, true);
    true
}

unsafe fn set_font(hwnd: HWND) {
    let s = GetDpiForWindow(hwnd) as f32 / 96.0;
    let Some((edit, zoom)) = ST.with(|st| st.borrow().as_ref().map(|s| (s.edit, s.zoom))) else { return };
    let (face, base) = TEXT_FONT.lock().unwrap().clone();
    let face = if face.is_empty() { "Consolas".to_string() } else { face };
    let px = (base as f32 * s * zoom as f32 / 100.0).round() as i32;
    let f = CreateFontW(-px, 0, 0, 0, 400, 0, 0, 0, DEFAULT_CHARSET, OUT_DEFAULT_PRECIS, CLIP_DEFAULT_PRECIS, CLEARTYPE_QUALITY, 0, &HSTRING::from(face));
    SendMessageW(edit, WM_SETFONT, Some(WPARAM(f.0 as usize)), Some(LPARAM(1)));
    SendMessageW(edit, EM_SETMARGINS, Some(WPARAM((EC_LEFTMARGIN | EC_RIGHTMARGIN) as usize)), Some(LPARAM((((16.0 * s) as isize) << 16) | (16.0 * s) as isize)));
    let old = ST.with(|st| st.borrow_mut().as_mut().map(|s| std::mem::replace(&mut s.font, f)));
    if let Some(old) = old {
        let _ = DeleteObject(old.into());
    }
}

/// Line / column / character count from the edit control. Returns true if they changed.
/// ponytail: copies the whole text each time; fine for ordinary files.
unsafe fn refresh_position() -> bool {
    let Some(edit) = ST.with(|st| st.try_borrow().ok().and_then(|s| s.as_ref().map(|s| s.edit))) else { return false };
    let mut caret = 0u32;
    SendMessageW(edit, EM_GETSEL, None, Some(LPARAM(&mut caret as *mut _ as isize)));
    let p = position(&edit_text(edit), caret as usize);
    ST.with(|st| st.try_borrow_mut().ok().and_then(|mut s| s.as_mut().map(|s| std::mem::replace(&mut s.pos, p) != p)).unwrap_or(false))
}

/// Replace the text and what we know about its file. The control is filled with nothing borrowed
/// (it can call back into proc), and the document is marked unchanged afterwards.
unsafe fn set_document(text: &str, path: Option<String>, eol: Eol, enc: Enc) {
    let Some(edit) = ST.with(|st| st.borrow().as_ref().map(|s| s.edit)) else { return };
    let _ = SetWindowTextW(edit, &HSTRING::from(text));
    ST.with(|st| {
        if let Some(st) = st.borrow_mut().as_mut() {
            (st.path, st.eol, st.enc, st.dirty) = (path, eol, enc, false);
        }
    });
}

/// Open a file in its own tab - or bring its tab forward when it is already open.
unsafe fn open_file(hwnd: HWND, path: &str) {
    let same = |p: &Option<String>| p.as_deref().is_some_and(|q| q.eq_ignore_ascii_case(path));
    let found = ST.with(|st| st.borrow().as_ref().and_then(|s| if same(&s.path) { Some(s.cur) } else { s.tabs.iter().position(|d| same(&d.path)) }));
    if let Some(i) = found {
        let cur = ST.with(|st| st.borrow().as_ref().map(|s| s.cur)).unwrap_or(0);
        if i != cur {
            switch_tab(hwnd, i);
        }
        return;
    }
    if !blank_live() {
        new_tab(hwnd);
    }
    load(hwnd, path);
}

/// Load `path` into the window. An unreadable file leaves everything as it was.
unsafe fn load(hwnd: HWND, path: &str) {
    let Ok(bytes) = std::fs::read(path) else {
        crate::dialog::ask(Some(hwnd), "Notepad", &format!("Cannot open {path}"), &["OK"], 0);
        return;
    };
    let (text, enc) = decode(&bytes);
    set_document(&with_eol(&text, Eol::Crlf), Some(path.to_string()), eol_of(&text), enc);
    refresh_position();
    retitle(hwnd);
}

/// Write the text to `path` in the document's own encoding and line endings. False if that failed.
unsafe fn write(hwnd: HWND, path: &str) -> bool {
    let ok = ST.with(|st| {
        let mut st = st.borrow_mut();
        let Some(st) = st.as_mut() else { return false };
        let text = with_eol(&String::from_utf16_lossy(&edit_text(st.edit)), st.eol);
        let ok = std::fs::write(path, encode(&text, st.enc)).is_ok();
        if ok {
            (st.path, st.dirty) = (Some(path.to_string()), false);
        }
        ok
    });
    if !ok {
        crate::dialog::ask(Some(hwnd), "Notepad", &format!("Cannot save {path}"), &["OK"], 0);
    }
    retitle(hwnd);
    ok
}

/// Windows' own Open / Save dialog. None = cancelled.
unsafe fn pick(hwnd: HWND, save: bool, suggested: &str) -> Option<String> {
    let d: IFileDialog = if save { CoCreateInstance::<_, IFileSaveDialog>(&FileSaveDialog, None, CLSCTX_INPROC_SERVER).ok()?.into() } else { CoCreateInstance::<_, IFileOpenDialog>(&FileOpenDialog, None, CLSCTX_INPROC_SERVER).ok()?.into() };
    let types = [windows::Win32::UI::Shell::Common::COMDLG_FILTERSPEC { pszName: w!("Text documents (*.txt)"), pszSpec: w!("*.txt") }, windows::Win32::UI::Shell::Common::COMDLG_FILTERSPEC { pszName: w!("All files"), pszSpec: w!("*.*") }];
    let _ = d.SetFileTypes(&types);
    if save {
        let _ = d.SetFileName(&HSTRING::from(suggested));
        let _ = d.SetDefaultExtension(w!("txt"));
    }
    d.Show(Some(hwnd)).ok()?;
    let p = d.GetResult().ok()?.GetDisplayName(SIGDN_FILESYSPATH).ok()?;
    let s = p.to_string().ok();
    CoTaskMemFree(Some(p.0 as *const c_void));
    s
}

unsafe fn save(hwnd: HWND, ask_name: bool) -> bool {
    let (path, title) = ST.with(|st| st.borrow().as_ref().map(|s| (s.path.clone(), name(&s.path))).unwrap_or_default());
    match path.filter(|_| !ask_name).or_else(|| pick(hwnd, true, &title)) {
        Some(p) => write(hwnd, &p),
        None => false,
    }
}

/// Before the text is thrown away: offer to save changes. False = the user cancelled.
unsafe fn may_discard(hwnd: HWND) -> bool {
    let (dirty, title) = ST.with(|st| st.borrow().as_ref().map(|s| (s.dirty, name(&s.path))).unwrap_or_default());
    if !dirty {
        return true;
    }
    match crate::dialog::ask(Some(hwnd), "Notepad", &format!("Do you want to save changes to {title}?"), &["Save", "Don't save", "Cancel"], 0) {
        Some(0) => save(hwnd, false),
        Some(1) => true,
        _ => false,
    }
}

/// Tab x position: tabs side by side from 48 px, each TAB_W wide (narrower when many).
fn tab_w(n: usize, w: f32) -> f32 {
    TAB_W.min(((w - 48.0 - 190.0) / n.max(1) as f32).max(80.0))
}
fn tab_rect(i: usize, n: usize, w: f32) -> D2D_RECT_F {
    let tw = tab_w(n, w);
    rect(48.0 + i as f32 * tw, 10.0, 48.0 + (i + 1) as f32 * tw - 2.0, TABS + 4.0)
}

/// Move the live document into its tab slot and put tab `to` on screen.
unsafe fn switch_tab(hwnd: HWND, to: usize) {
    let Some(edit) = ST.with(|st| st.borrow().as_ref().map(|s| s.edit)) else { return };
    let mut sel = (0u32, 0u32);
    SendMessageW(edit, EM_GETSEL, Some(WPARAM(&mut sel.0 as *mut _ as usize)), Some(LPARAM(&mut sel.1 as *mut _ as isize)));
    let text = edit_text(edit);
    let next = ST.with(|st| {
        let mut st = st.borrow_mut();
        let st = st.as_mut()?;
        let cur = st.cur;
        st.tabs[cur] = Doc { path: st.path.clone(), eol: st.eol, enc: st.enc, dirty: st.dirty, text, sel };
        let to = to.min(st.tabs.len() - 1);
        st.cur = to;
        Some(st.tabs[to].clone())
    });
    let Some(d) = next else { return };
    let _ = SetWindowTextW(edit, &HSTRING::from_wide(&d.text));
    ST.with(|st| {
        if let Some(st) = st.borrow_mut().as_mut() {
            (st.path, st.eol, st.enc, st.dirty) = (d.path, d.eol, d.enc, d.dirty);
        }
    });
    SendMessageW(edit, EM_SETSEL, Some(WPARAM(d.sel.0 as usize)), Some(LPARAM(d.sel.1 as isize)));
    SendMessageW(edit, EM_SCROLLCARET, None, None);
    refresh_position();
    retitle(hwnd);
    let _ = SetFocus(Some(edit));
}

/// A new empty tab after the others, on screen.
unsafe fn new_tab(hwnd: HWND) {
    let n = ST.with(|st| st.borrow_mut().as_mut().map(|s| { s.tabs.push(Doc::default()); s.tabs.len() - 1 }));
    if let Some(n) = n {
        switch_tab(hwnd, n);
    }
}

/// Close tab `i` (asking about unsaved changes first); the last tab closes the window.
unsafe fn close_tab(hwnd: HWND, i: usize) {
    let (cur, n) = ST.with(|st| st.borrow().as_ref().map(|s| (s.cur, s.tabs.len()))).unwrap_or((0, 1));
    if i != cur {
        switch_tab(hwnd, i);
    }
    if !may_discard(hwnd) {
        return;
    }
    if n == 1 {
        set_document("", None, Eol::Crlf, Enc::Utf8);
        let _ = DestroyWindow(hwnd);
        return;
    }
    ST.with(|st| {
        if let Some(st) = st.borrow_mut().as_mut() {
            st.tabs.remove(i);
            st.cur = usize::MAX; // nothing live to stash
        }
    });
    let to = i.min(n - 2);
    show_tab(hwnd, to);
}

/// Put tab `to` on screen without stashing the live one (it was just removed).
unsafe fn show_tab(hwnd: HWND, to: usize) {
    let Some((edit, d)) = ST.with(|st| st.borrow_mut().as_mut().map(|s| { s.cur = to; (s.edit, s.tabs[to].clone()) })) else { return };
    let _ = SetWindowTextW(edit, &HSTRING::from_wide(&d.text));
    ST.with(|st| {
        if let Some(st) = st.borrow_mut().as_mut() {
            (st.path, st.eol, st.enc, st.dirty) = (d.path, d.eol, d.enc, d.dirty);
        }
    });
    SendMessageW(edit, EM_SETSEL, Some(WPARAM(d.sel.0 as usize)), Some(LPARAM(d.sel.1 as isize)));
    refresh_position();
    retitle(hwnd);
}

fn session_dir() -> std::path::PathBuf {
    std::path::PathBuf::from(std::env::var("LOCALAPPDATA").unwrap_or_default()).join("shellbits").join("notepad-tabs")
}

/// One line per tab: "<1 if unsaved>\t<path or empty>"; the active tab's index on the first line.
pub fn session_text(cur: usize, tabs: &[(Option<String>, bool)]) -> String {
    let mut s = format!("{cur}\n");
    for (p, dirty) in tabs {
        s += &format!("{}\t{}\n", if *dirty { 1 } else { 0 }, p.as_deref().unwrap_or(""));
    }
    s
}
pub fn parse_session(s: &str) -> (usize, Vec<(Option<String>, bool)>) {
    let mut lines = s.lines();
    let cur = lines.next().and_then(|l| l.trim().parse().ok()).unwrap_or(0);
    let tabs = lines.filter_map(|l| l.split_once('\t')).map(|(d, p)| ((!p.is_empty()).then(|| p.to_string()), d == "1")).collect();
    (cur, tabs)
}

/// Like Windows 11 Notepad: closing keeps every tab, unsaved text included, for next time.
unsafe fn save_session(hwnd: HWND) {
    if ST.with(|st| st.borrow().as_ref().map(|s| s.cur)) == Some(usize::MAX) {
        return;
    }
    let cur = ST.with(|st| st.borrow().as_ref().map(|s| s.cur)).unwrap_or(0);
    switch_tab(hwnd, cur); // stash the live tab
    let Some((cur, tabs)) = ST.with(|st| st.borrow().as_ref().map(|s| (s.cur, s.tabs.clone()))) else { return };
    let dir = session_dir();
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::create_dir_all(&dir);
    for (i, d) in tabs.iter().enumerate() {
        if d.dirty || d.path.is_none() {
            let _ = std::fs::write(dir.join(format!("{i}.txt")), String::from_utf16_lossy(&d.text));
        }
    }
    let list: Vec<(Option<String>, bool)> = tabs.iter().map(|d| (d.path.clone(), d.dirty)).collect();
    let _ = std::fs::write(dir.join("session.txt"), session_text(cur, &list));
}

unsafe fn restore_session(hwnd: HWND) {
    let dir = session_dir();
    let Ok(t) = std::fs::read_to_string(dir.join("session.txt")) else { return };
    let (cur, list) = parse_session(&t);
    let mut tabs = Vec::new();
    for (i, (path, dirty)) in list.into_iter().enumerate() {
        let stash = std::fs::read_to_string(dir.join(format!("{i}.txt"))).ok();
        let (text, enc, eol) = match (&path, stash) {
            (_, Some(t)) if dirty || path.is_none() => (t, Enc::Utf8, Eol::Crlf),
            (Some(p), _) => match std::fs::read(p) {
                Ok(b) => { let (t, e) = decode(&b); let eol = eol_of(&t); (with_eol(&t, Eol::Crlf), e, eol) }
                Err(_) => continue, // the file is gone
            },
            _ => continue,
        };
        // an empty untitled tab is not worth keeping
        if path.is_none() && text.is_empty() {
            continue;
        }
        tabs.push(Doc { path, eol, enc, dirty, text: text.encode_utf16().collect(), sel: (0, 0) });
    }
    if tabs.is_empty() {
        return;
    }
    let to = cur.min(tabs.len() - 1);
    ST.with(|st| {
        if let Some(st) = st.borrow_mut().as_mut() {
            st.tabs = tabs;
        }
    });
    show_tab(hwnd, to);
}

/// The live tab is an untouched, empty Untitled one (a file opened then takes its place).
fn blank_live() -> bool {
    ST.with(|st| st.borrow().as_ref().is_some_and(|s| s.path.is_none() && !s.dirty && unsafe { GetWindowTextLengthW(s.edit) } == 0))
}

unsafe fn command(hwnd: HWND, id: usize) {
    let edit = ST.with(|st| st.borrow().as_ref().map(|s| s.edit)).unwrap_or_default();
    let to_edit = |m: u32, w: usize, l: isize| _ = SendMessageW(edit, m, Some(WPARAM(w)), Some(LPARAM(l)));
    match id {
        NEW => new_tab(hwnd),
        OPEN => {
            if let Some(p) = pick(hwnd, false, "") {
                open_file(hwnd, &p);
            }
        }
        CLOSE_TAB => {
            let cur = ST.with(|st| st.borrow().as_ref().map(|s| s.cur)).unwrap_or(0);
            close_tab(hwnd, cur);
        }
        NEXT_TAB | PREV_TAB => {
            let (cur, n) = ST.with(|st| st.borrow().as_ref().map(|s| (s.cur, s.tabs.len()))).unwrap_or((0, 1));
            switch_tab(hwnd, if id == NEXT_TAB { (cur + 1) % n } else { (cur + n - 1) % n });
        }
        SAVE => _ = save(hwnd, false),
        SAVE_AS => _ = save(hwnd, true),
        PRINT => print(hwnd),
        EXIT => _ = PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0)),
        UNDO => to_edit(EM_UNDO, 0, 0),
        CUT => to_edit(WM_CUT, 0, 0),
        COPY => to_edit(WM_COPY, 0, 0),
        PASTE => to_edit(WM_PASTE, 0, 0),
        DELETE => to_edit(WM_CLEAR, 0, 0),
        SELECT_ALL => to_edit(EM_SETSEL, 0, -1),
        ZOOM_IN | ZOOM_OUT | ZOOM_RESET => {
            ST.with(|st| {
                if let Some(st) = st.borrow_mut().as_mut() {
                    st.zoom = match id {
                        ZOOM_IN => (st.zoom + 10).min(500),
                        ZOOM_OUT => (st.zoom - 10).max(10),
                        _ => 100,
                    };
                }
            });
            set_font(hwnd);
            save_prefs();
            let _ = InvalidateRect(Some(hwnd), None, false);
        }
        FIND | REPLACE | GOTO | FIND_CLOSE => {
            let mode = [FIND, REPLACE, GOTO].iter().position(|m| *m == id).map(|m| m as u8);
            let Some((edit, field, clear)) = ST.with(|st| {
                let mut st = st.borrow_mut();
                let st = st.as_mut()?;
                // the line-number field and the search field are one control: empty it when its meaning changes
                let clear = mode.is_some_and(|m| (m == 2) != (st.mode == 2)) || (mode.is_none() && st.mode == 2);
                (st.finding, st.find_miss, st.note) = (mode.is_some(), false, String::new());
                st.mode = mode.unwrap_or(st.mode);
                Some((st.edit, st.find, clear))
            }) else { return };
            if clear {
                let _ = SetWindowTextW(field, w!(""));
            }
            arrange(hwnd);
            let target = if mode.is_some() { field } else { edit };
            let _ = SetFocus(Some(target));
            if mode.is_some() {
                SendMessageW(field, EM_SETSEL, Some(WPARAM(0)), Some(LPARAM(-1)));
            }
            let _ = InvalidateRect(Some(hwnd), None, false);
        }
        REPLACE_ONE => replace(hwnd, false),
        REPLACE_ALL => replace(hwnd, true),
        FIND_NEXT | FIND_PREV => {
            if ST.with(|st| st.borrow().as_ref().is_some_and(|s| GetWindowTextLengthW(s.find) == 0)) {
                return command(hwnd, FIND); // nothing to look for yet: open the bar
            }
            search(hwnd, id == FIND_NEXT);
        }
        SPELL | MATCH_CASE | WHOLE_WORD => {
            let f = match id { SPELL => &OPT_SPELL, MATCH_CASE => &OPT_CASE, _ => &OPT_WORD };
            f.fetch_xor(true, Relaxed);
            save_extra();
            if let Some(e) = ST.with(|st| st.borrow().as_ref().map(|s| s.edit)) {
                let _ = InvalidateRect(Some(e), None, true);
            }
        }
        FONT => pick_font(hwnd),
        TIME_DATE => {
            // like Notepad's F5: "9:41 PM 11/13/2026" in your own formats
            use windows::Win32::Globalization::*;
            let mut t = [0u16; 64];
            let mut d = [0u16; 64];
            let tn = GetTimeFormatEx(PCWSTR::null(), TIME_NOSECONDS, None, PCWSTR::null(), Some(&mut t)) as usize;
            let dn = GetDateFormatEx(PCWSTR::null(), DATE_SHORTDATE, None, PCWSTR::null(), Some(&mut d), PCWSTR::null()) as usize;
            let text = format!("{} {}", String::from_utf16_lossy(&t[..tn.saturating_sub(1)]), String::from_utf16_lossy(&d[..dn.saturating_sub(1)]));
            if let Some(e) = ST.with(|st| st.borrow().as_ref().map(|s| s.edit)) {
                let w = utf16(&format!("{text}\0"));
                SendMessageW(e, EM_REPLACESEL, Some(WPARAM(1)), Some(LPARAM(w.as_ptr() as isize)));
            }
        }
        WRAP => {
            let now = ST.with(|st| st.borrow().as_ref().is_some_and(|s| s.wrap));
            set_wrap(hwnd, !now);
            save_prefs();
        }
        STATUS_BAR => {
            ST.with(|st| {
                if let Some(st) = st.borrow_mut().as_mut() {
                    st.status = !st.status;
                }
            });
            arrange(hwnd);
            save_prefs();
            let _ = InvalidateRect(Some(hwnd), None, false);
        }
        _ => {}
    }
}

/// The drop-down under a menu-row word. Runs the chosen command.
unsafe fn open_menu(hwnd: HWND, which: usize) {
    let s = GetDpiForWindow(hwnd) as f32 / 96.0;
    let (status, wrap) = ST.with(|st| st.borrow().as_ref().map(|s| (s.status, s.wrap))).unwrap_or((true, true));
    let items: &[(&str, usize)] = match which {
        0 => &[("New tab\tCtrl+N", NEW), ("Open\tCtrl+O", OPEN), ("Save\tCtrl+S", SAVE), ("Save as\tCtrl+Shift+S", SAVE_AS), ("", 0), ("Close tab\tCtrl+W", CLOSE_TAB), ("", 0), ("Print\tCtrl+P", PRINT), ("", 0), ("Exit", EXIT)],
        1 => &[("Undo\tCtrl+Z", UNDO), ("", 0), ("Cut\tCtrl+X", CUT), ("Copy\tCtrl+C", COPY), ("Paste\tCtrl+V", PASTE), ("Delete\tDel", DELETE), ("", 0), ("Find\tCtrl+F", FIND), ("Find next\tF3", FIND_NEXT), ("Find previous\tShift+F3", FIND_PREV), ("Replace\tCtrl+H", REPLACE), ("Go to\tCtrl+G", GOTO), ("Match case", MATCH_CASE), ("Whole word", WHOLE_WORD), ("", 0), ("Select all\tCtrl+A", SELECT_ALL), ("Time/Date\tF5", TIME_DATE)],
        _ => &[("Zoom in\tCtrl+Plus", ZOOM_IN), ("Zoom out\tCtrl+Minus", ZOOM_OUT), ("Restore default zoom\tCtrl+0", ZOOM_RESET), ("", 0), ("Word wrap", WRAP), ("Status bar", STATUS_BAR), ("Spell check", SPELL), ("", 0), ("Font...", FONT)],
    };
    let Ok(m) = CreatePopupMenu() else { return };
    for (label, id) in items {
        if label.is_empty() {
            let _ = AppendMenuW(m, MF_SEPARATOR, 0, PCWSTR::null());
        } else {
            let wide = utf16(&format!("{label}\0"));
            let on = match *id { STATUS_BAR => status, WRAP => wrap, SPELL => OPT_SPELL.load(Relaxed), MATCH_CASE => OPT_CASE.load(Relaxed), WHOLE_WORD => OPT_WORD.load(Relaxed), _ => false };
            let _ = AppendMenuW(m, if on { MF_STRING | MF_CHECKED } else { MF_STRING }, *id, PCWSTR(wide.as_ptr()));
        }
    }
    let mut pt = POINT { x: (MENUS[which].1 * s) as i32, y: ((TABS + MENU - 2.0) * s) as i32 };
    let _ = ClientToScreen(hwnd, &mut pt);
    let id = crate::menu::track(m, hwnd, pt.x, pt.y, None) as i32;
    let _ = DestroyMenu(m);
    if id > 0 {
        command(hwnd, id as usize);
    }
}

fn hit(x: f32, y: f32, w: f32, finding: bool, n: usize) -> Option<Hit> {
    if finding {
        let inside = |r: D2D_RECT_F| x >= r.left && x < r.right && y >= r.top && y < r.bottom;
        if let Some(k) = (0..3).find(|k| inside(find_button(w, *k))) {
            return Some([Hit::FindNext, Hit::FindPrev, Hit::FindClose][k]);
        }
        // the replace row (it is only on screen in replace mode; otherwise the text covers this spot)
        if let Some(k) = (0..2).find(|k| inside(replace_button(w, *k))) {
            return Some([Hit::ReplaceOne, Hit::ReplaceAll][k]);
        }
    }
    if y < 32.0 && x >= w - 138.0 {
        return Some([Hit::Min, Hit::Max, Hit::Close][(((x - (w - 138.0)) / 46.0) as usize).min(2)]);
    }
    if (10.0..TABS).contains(&y) && x >= 48.0 {
        let tw = tab_w(n, w);
        let i = ((x - 48.0) / tw) as usize;
        if i < n {
            let r = tab_rect(i, n, w);
            return Some(if x >= r.right - 32.0 && x < r.right - 6.0 && (14.0..38.0).contains(&y) { Hit::TabClose(i) } else { Hit::Tab(i) });
        }
        let plus = 48.0 + n as f32 * tw;
        if x >= plus + 4.0 && x < plus + 40.0 {
            return Some(Hit::NewTab);
        }
    }
    if (TABS..TABS + MENU).contains(&y) {
        return MENUS.iter().position(|m| x >= m.1 && x < m.2).map(Hit::Menu);
    }
    None
}

unsafe fn draw(st: &State, w: f32, h: f32, maximized: bool) -> windows::core::Result<()> {
    let Some((rt, dw, icon)) = &st.gfx else { return Ok(()) };
    rt.Clear(Some(&rgb(0x0A0A0A)));
    let b = |v: u32| rt.CreateSolidColorBrush(&rgb(v), None);
    let font = |name: PCWSTR, size: f32, align| -> windows::core::Result<IDWriteTextFormat> {
        let t = dw.CreateTextFormat(name, None, DWRITE_FONT_WEIGHT_NORMAL, DWRITE_FONT_STYLE_NORMAL, DWRITE_FONT_STRETCH_NORMAL, size, w!("en-us"))?;
        t.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER)?;
        t.SetTextAlignment(align)?;
        t.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP)?;
        let trim = DWRITE_TRIMMING { granularity: DWRITE_TRIMMING_GRANULARITY_CHARACTER, ..Default::default() };
        t.SetTrimming(&trim, None)?;
        Ok(t)
    };
    let (ui, icons) = (w!("Segoe UI Variable Text"), w!("Segoe Fluent Icons"));
    let (lead, mid) = (DWRITE_TEXT_ALIGNMENT_LEADING, DWRITE_TEXT_ALIGNMENT_CENTER);
    let text = |s: &str, f: &IDWriteTextFormat, r: D2D_RECT_F, br: &ID2D1SolidColorBrush| rt.DrawText(&utf16(s), f, &r, br, D2D1_DRAW_TEXT_OPTIONS_CLIP, DWRITE_MEASURING_MODE_NATURAL);
    let ico = |cp: u32, f: &IDWriteTextFormat, r: D2D_RECT_F, br: &ID2D1SolidColorBrush| rt.DrawText(&glyph(cp), f, &r, br, D2D1_DRAW_TEXT_OPTIONS_NONE, DWRITE_MEASURING_MODE_NATURAL);
    let (white, dim) = (b(0xFFFFFF)?, b(0xC7C7C7)?);
    let (small, body, icon10, icon8) = (font(ui, 12.0, lead)?, font(ui, 14.0, lead)?, font(icons, 10.0, mid)?, font(icons, 8.0, mid)?);

    // title bar: app icon, the document's tab, new-tab plus, caption buttons
    if let Some(i) = icon {
        crate::flyout::draw_icon(&rt, i, 16.0, 16.0, 16.0);
    }
    // one tab per document: the live one raised, the others flat (lighter under the mouse)
    let n = st.tabs.len();
    for k in 0..n {
        let tab = tab_rect(k, n, w);
        let live = k == st.cur;
        let (path, dirty) = if live { (st.path.clone(), st.dirty) } else { (st.tabs[k].path.clone(), st.tabs[k].dirty) };
        if live {
            rt.FillRoundedRectangle(&rrect(tab, 6.0), &b(0x1F1F1F)?);
        } else if st.hover == Some(Hit::Tab(k)) || st.hover == Some(Hit::TabClose(k)) {
            rt.FillRoundedRectangle(&rrect(rect(tab.left, tab.top, tab.right, TABS - 4.0), 6.0), &b(0x1A1A1A)?);
        }
        text(&name(&path), &small, rect(tab.left + 12.0, 10.0, tab.right - 36.0, TABS), if live { &white } else { &dim });
        let x_box = rect(tab.right - 32.0, 14.0, tab.right - 6.0, 38.0);
        if st.hover == Some(Hit::TabClose(k)) {
            rt.FillRoundedRectangle(&rrect(x_box, 4.0), &b(0x2D2D2D)?);
        }
        if dirty && st.hover != Some(Hit::TabClose(k)) {
            rt.FillEllipse(&D2D1_ELLIPSE { point: windows_numerics::Vector2 { X: tab.right - 19.0, Y: 26.0 }, radiusX: 3.0, radiusY: 3.0 }, &dim); // unsaved changes
        } else if live || st.hover == Some(Hit::Tab(k)) || st.hover == Some(Hit::TabClose(k)) {
            ico(0xE8BB, &icon8, x_box, &white);
        }
    }
    let plus = 48.0 + n as f32 * tab_w(n, w);
    if st.hover == Some(Hit::NewTab) {
        rt.FillRoundedRectangle(&rrect(rect(plus + 4.0, 12.0, plus + 40.0, TABS - 4.0), 4.0), &b(0x1F1F1F)?);
    }
    ico(0xE710, &icon10, rect(plus + 6.0, 10.0, plus + 38.0, TABS), &dim);
    for (k, (cp, which)) in [(0xE921u32, Hit::Min), (if maximized { 0xE923 } else { 0xE922 }, Hit::Max), (0xE8BB, Hit::Close)].into_iter().enumerate() {
        let r = rect(w - 138.0 + k as f32 * 46.0, 0.0, w - 92.0 + k as f32 * 46.0, 32.0);
        if st.hover == Some(which) {
            rt.FillRectangle(&r, &b(if which == Hit::Close { 0xC42B1C } else { 0x2D2D2D })?);
        }
        ico(cp, &icon10, rect(r.left - 2.0, r.top, r.right, r.bottom), &white);
    }

    // menu row, with the settings gear at its right end
    rt.FillRectangle(&rect(0.0, TABS, w, TABS + MENU), &b(0x1F1F1F)?);
    for (i, (label, x0, x1)) in MENUS.iter().enumerate() {
        if st.hover == Some(Hit::Menu(i)) {
            rt.FillRoundedRectangle(&rrect(rect(*x0, TABS + 2.0, *x1, TABS + MENU - 3.0), 4.0), &b(0x2D2D2D)?);
        }
        text(label, &body, rect(x0 + 11.0, TABS, *x1, TABS + MENU - 2.0), &white);
    }
    ico(0xE713, &font(icons, 16.0, mid)?, rect(w - 34.0, TABS, w, TABS + MENU - 1.0), &white);
    rt.FillRectangle(&rect(0.0, TABS + MENU - 1.0, w, TABS + MENU), &b(0x272727)?);
    rt.FillRectangle(&rect(0.0, TABS + MENU, w, h), &b(0x272727)?); // behind the edit control's edges

    // find bar: field, then next / previous / close; in replace mode a second row; in go-to mode a line number
    if st.finding {
        let bar = if st.mode == 1 { FIND_H + ROW2 } else { FIND_H };
        rt.FillRectangle(&rect(0.0, TABS + MENU, w, TABS + MENU + bar), &b(0x1F1F1F)?);
        let f = find_field(w);
        let field = |dy: f32, miss: bool| -> windows::core::Result<()> {
            rt.FillRoundedRectangle(&rrect(rect(f.left, f.top + dy, f.right, f.bottom + dy), 4.0), &b(0x272727)?);
            rt.FillRectangle(&rect(f.left + 2.0, f.bottom + dy - 1.0, f.right - 2.0, f.bottom + dy), &b(if miss { 0xFF99A4 } else { 0x9A9A9A })?);
            Ok(())
        };
        field(0.0, st.find_miss)?;
        let label = |s: &str, dy: f32, colour: u32| -> windows::core::Result<()> {
            let fmt = font(ui, 12.0, DWRITE_TEXT_ALIGNMENT_TRAILING)?;
            text(s, &fmt, rect(f.left - 160.0, f.top + dy, f.left - 10.0, f.bottom + dy), &b(colour)?);
            Ok(())
        };
        match (st.note.is_empty(), st.mode) {
            (false, _) => label(&st.note, 0.0, if st.find_miss { 0xFF99A4 } else { 0xC7C7C7 })?,
            (true, 2) => label("Go to line", 0.0, 0xC7C7C7)?,
            (true, 1) => label("Find", 0.0, 0xC7C7C7)?,
            _ => {}
        }
        for (k, (cp, which)) in [(0xE74Bu32, Hit::FindNext), (0xE74A, Hit::FindPrev), (0xE8BB, Hit::FindClose)].into_iter().enumerate() {
            let r = find_button(w, k);
            if st.hover == Some(which) {
                rt.FillRoundedRectangle(&rrect(r, 4.0), &b(0x2D2D2D)?);
            }
            ico(cp, &icon10, r, &white);
        }
        if st.mode == 1 {
            field(ROW2, false)?;
            label("Replace with", ROW2, 0xC7C7C7)?;
            let centred = font(ui, 12.0, mid)?;
            for (k, (name, which)) in [("Replace", Hit::ReplaceOne), ("All", Hit::ReplaceAll)].into_iter().enumerate() {
                let r = replace_button(w, k);
                rt.FillRoundedRectangle(&rrect(r, 4.0), &b(if st.hover == Some(which) { 0x3A3A3A } else { 0x2D2D2D })?);
                text(name, &centred, r, &white);
            }
        }
    }

    // status bar
    if st.status {
        let y = h - STATUS;
        rt.FillRectangle(&rect(0.0, y + 1.0, w, h), &b(0x1F1F1F)?);
        let cell = |s: &str, x: f32| text(s, &small, rect(x, y, x + 220.0, h - 1.0), &white);
        cell(&format!("Ln {}, Col {}", thousands(st.pos.0), thousands(st.pos.1)), 24.0);
        cell(&format!("{} character{}", thousands(st.pos.2), if st.pos.2 == 1 { "" } else { "s" }), 115.0);
        cell(&format!("{}%", st.zoom), w - 368.0);
        cell(st.eol.label(), w - 287.0);
        cell(st.enc.label(), w - 133.0);
        for x in [103.0, w - 380.0, w - 299.0, w - 145.0] {
            rt.FillRectangle(&rect(x, y + 9.0, x + 1.0, h - 8.0), &b(0x3A3A3A)?);
        }
    }
    Ok(())
}

// ======================= spell check =======================

thread_local! {
    /// Windows' own spell checker for the user's language (None when it has none).
    static CHECKER: RefCell<Option<Option<windows::Win32::Globalization::ISpellChecker>>> = const { RefCell::new(None) };
    /// The last text checked and its misspellings (start, length), so repaints do not check again.
    static CHECKED: RefCell<(Vec<u16>, Vec<(u32, u32)>)> = const { RefCell::new((Vec::new(), Vec::new())) };
}

unsafe fn checker() -> Option<windows::Win32::Globalization::ISpellChecker> {
    use windows::Win32::Globalization::*;
    CHECKER.with(|c| {
        if c.borrow().is_none() {
            let made = (|| -> Option<ISpellChecker> {
                let f: ISpellCheckerFactory = CoCreateInstance(&SpellCheckerFactory, None, CLSCTX_INPROC_SERVER).ok()?;
                let mut buf = [0u16; 85];
                let n = GetUserDefaultLocaleName(&mut buf) as usize;
                let mine = String::from_utf16_lossy(&buf[..n.saturating_sub(1)]);
                let tag = if f.IsSupported(&HSTRING::from(&mine)).map_or(false, |b| b.as_bool()) { mine } else { "en-US".into() };
                f.CreateSpellChecker(&HSTRING::from(tag)).ok()
            })();
            *c.borrow_mut() = Some(made);
        }
        c.borrow().clone().flatten()
    })
}

/// Misspellings in `text` as (start, length) in UTF-16 units.
pub unsafe fn misspelled(text: &[u16]) -> Vec<(u32, u32)> {
    let Some(sc) = checker() else { return Vec::new() };
    let mut z = text.to_vec();
    z.push(0);
    let Ok(errs) = sc.Check(PCWSTR(z.as_ptr())) else { return Vec::new() };
    let mut out = Vec::new();
    loop {
        let mut e = None;
        if errs.Next(&mut e) != S_OK { break; }
        let Some(e) = e else { break };
        if let (Ok(a), Ok(l)) = (e.StartIndex(), e.Length()) {
            out.push((a, l));
        }
    }
    out
}

/// Points of a wavy line from x0 to x1 along y (2 px high, 4 px period).
pub fn wave(x0: i32, x1: i32, y: i32) -> Vec<POINT> {
    (0..=((x1 - x0).max(0) / 2)).map(|k| POINT { x: x0 + k * 2, y: y - if k % 2 == 1 { 2 } else { 0 } }).collect()
}

/// Draw squiggles under the misspelled words that are on screen.
unsafe fn squiggles(edit: HWND) {
    let len = GetWindowTextLengthW(edit);
    if len <= 0 || len > 1_000_000 {
        return; // ponytail: very large files are not checked
    }
    let mut text = vec![0u16; len as usize + 1];
    let n = GetWindowTextW(edit, &mut text) as usize;
    text.truncate(n);
    let hdc = GetDC(Some(edit));
    let font = HFONT(SendMessageW(edit, WM_GETFONT, None, None).0 as *mut c_void);
    let old = SelectObject(hdc, font.into());
    let mut tm = TEXTMETRICW::default();
    let _ = GetTextMetricsW(hdc, &mut tm);
    let mut rc = RECT::default();
    let _ = GetClientRect(edit, &mut rc);
    // the visible lines only
    let first = SendMessageW(edit, EM_GETFIRSTVISIBLELINE, None, None).0.max(0) as usize;
    let rows = (rc.bottom / tm.tmHeight.max(1)) as usize + 1;
    let start = SendMessageW(edit, EM_LINEINDEX, Some(WPARAM(first)), None).0.max(0) as usize;
    let end = match SendMessageW(edit, EM_LINEINDEX, Some(WPARAM(first + rows)), None).0 { -1 => n, e => (e as usize).min(n) };
    let seg = text[start.min(n)..end.max(start).min(n)].to_vec();
    // the spell checker is a COM call that can pump messages (and paint again): never hold the cache
    // across it, and a paint that arrives meanwhile just skips the squiggles
    let cached = CHECKED.with(|c| c.try_borrow().ok().map(|c| (c.0 == seg).then(|| c.1.clone())));
    let errs = match cached {
        None => {
            SelectObject(hdc, old);
            ReleaseDC(Some(edit), hdc);
            return;
        }
        Some(Some(e)) => e,
        Some(None) => {
            let e = misspelled(&seg);
            CHECKED.with(|c| if let Ok(mut c) = c.try_borrow_mut() { *c = (seg.clone(), e.clone()); });
            e
        }
    };
    let caret = (SendMessageW(edit, EM_GETSEL, None, None).0 >> 16) as usize & 0xFFFF_FFFF;
    let pos = |i: usize| -> Option<(i32, i32)> {
        let r = SendMessageW(edit, EM_POSFROMCHAR, Some(WPARAM(i)), None).0;
        (r != -1).then(|| ((r & 0xFFFF) as i16 as i32, ((r >> 16) & 0xFFFF) as i16 as i32))
    };
    let line = |i: usize| SendMessageW(edit, EM_LINEFROMCHAR, Some(WPARAM(i)), None).0;
    let pen = CreatePen(PS_SOLID, 1, COLORREF(0x004C4CF0)); // red
    let oldpen = SelectObject(hdc, pen.into());
    for (a, l) in errs {
        let (a, l) = (start + a as usize, l as usize);
        if l == 0 || (caret >= a && caret <= a + l) {
            continue; // the word being typed is not marked yet
        }
        let Some((x0, y)) = pos(a) else { continue };
        let x1 = match pos(a + l) {
            Some((x, _)) if line(a + l) == line(a) && x > x0 => x,
            _ => pos(a + l - 1).map_or(x0 + tm.tmAveCharWidth * l as i32, |p| p.0 + tm.tmAveCharWidth),
        };
        let pts = wave(x0, x1, y + tm.tmHeight - 1);
        let _ = Polyline(hdc, &pts);
    }
    SelectObject(hdc, oldpen);
    let _ = DeleteObject(pen.into());
    SelectObject(hdc, old);
    ReleaseDC(Some(edit), hdc);
}

/// The text control. Word wrap is fixed when an edit control is made, so switching it means making a new one.
unsafe fn make_edit(parent: HWND, wrap: bool) -> Option<HWND> {
    let across = if wrap { WINDOW_STYLE(0) } else { WS_HSCROLL | WINDOW_STYLE(ES_AUTOHSCROLL as u32) };
    let style = WS_CHILD | WS_VISIBLE | WS_VSCROLL | across | WINDOW_STYLE((ES_MULTILINE | ES_AUTOVSCROLL | ES_NOHIDESEL | ES_WANTRETURN) as u32);
    let edit = CreateWindowExW(WINDOW_EX_STYLE(0), w!("EDIT"), w!(""), style, 0, 0, 10, 10, Some(parent), None, None, None).ok()?;
    SendMessageW(edit, EM_SETLIMITTEXT, Some(WPARAM(0)), None); // no 30,000-character cap
    let _ = SetWindowTheme(edit, w!("DarkMode_Explorer"), PCWSTR::null()); // dark scroll bars
    let _ = SetWindowSubclass(edit, Some(edit_proc), 1, 0);
    Some(edit)
}

/// Switch word wrap: a new text control takes over the text and the caret; unsaved state is unchanged.
/// (The undo history does not carry over.)
unsafe fn set_wrap(hwnd: HWND, wrap: bool) {
    let Some(old) = ST.with(|st| st.borrow().as_ref().map(|s| s.edit)) else { return };
    let Some(new) = make_edit(hwnd, wrap) else { return };
    let (mut a, mut b) = (0u32, 0u32);
    SendMessageW(old, EM_GETSEL, Some(WPARAM(&mut a as *mut _ as usize)), Some(LPARAM(&mut b as *mut _ as isize)));
    let mut text = edit_text(old);
    text.push(0);
    let _ = SetWindowTextW(new, PCWSTR(text.as_ptr()));
    ST.with(|st| {
        if let Some(st) = st.borrow_mut().as_mut() {
            (st.edit, st.wrap) = (new, wrap);
        }
    });
    let _ = DestroyWindow(old);
    set_font(hwnd);
    arrange(hwnd);
    SendMessageW(new, EM_SETSEL, Some(WPARAM(a as usize)), Some(LPARAM(b as isize)));
    SendMessageW(new, EM_SCROLLCARET, None, None);
    let _ = SetFocus(Some(new));
    let _ = InvalidateRect(Some(hwnd), None, false);
}

/// Ctrl shortcuts typed into the text go to the window as commands.
unsafe extern "system" fn edit_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM, id: usize, _data: usize) -> LRESULT {
    if msg == WM_PAINT && id == 1 {
        // the text first, then red squiggles under misspelled words, like Windows' Notepad
        let r = DefSubclassProc(hwnd, msg, wp, lp);
        if OPT_SPELL.load(Relaxed) {
            squiggles(hwnd);
        }
        return r;
    }
    if msg == WM_CONTEXTMENU && id == 1 && spell_menu(hwnd, lp) {
        return LRESULT(0);
    }
    if msg == WM_KEYDOWN && id == 1 && wp.0 == VK_F5.0 as usize {
        let _ = PostMessageW(GetParent(hwnd).ok(), WM_COMMAND, WPARAM(TIME_DATE), LPARAM(0));
        return LRESULT(0);
    }
    let post = |cmd: usize| _ = PostMessageW(GetParent(hwnd).ok(), WM_COMMAND, WPARAM(cmd), LPARAM(0));
    let shift = GetKeyState(VK_SHIFT.0 as i32) < 0;
    let in_find = id >= 2; // 2 = the find / line-number field, 3 = the replace field
    if msg == WM_KEYDOWN {
        match VIRTUAL_KEY(wp.0 as u16) {
            VK_F3 => return { post(if shift { FIND_PREV } else { FIND_NEXT }); LRESULT(0) },
            VK_RETURN if id == 3 => return { post(REPLACE_ONE); LRESULT(0) },
            VK_RETURN if in_find => return { post(if shift { FIND_PREV } else { FIND_NEXT }); LRESULT(0) },
            VK_ESCAPE if in_find => return { post(FIND_CLOSE); LRESULT(0) },
            _ => {}
        }
    }
    if msg == WM_CHAR && in_find && matches!(wp.0, 13 | 27) {
        return LRESULT(0); // Enter and Esc in the find field: handled above, no beep
    }
    if msg == WM_KEYDOWN && GetKeyState(VK_CONTROL.0 as i32) < 0 && GetKeyState(VK_MENU.0 as i32) >= 0 {
        let id = match (wp.0 as u8, shift) {
            (b'F', false) => FIND,
            (b'H', false) => REPLACE,
            (b'G', false) => GOTO,
            (b'N', false) | (b'T', false) => NEW,
            (b'W', false) => CLOSE_TAB,
            (0x09, false) => NEXT_TAB,
            (0x09, true) => PREV_TAB,
            (b'O', false) => OPEN,
            (b'S', false) => SAVE,
            (b'S', true) => SAVE_AS,
            (b'P', false) => PRINT,
            (0xBB | 0x6B, _) => ZOOM_IN,
            (0xBD | 0x6D, _) => ZOOM_OUT,
            (b'0', false) => ZOOM_RESET,
            _ => 0,
        };
        if id != 0 {
            let _ = PostMessageW(GetParent(hwnd).ok(), WM_COMMAND, WPARAM(id), LPARAM(0));
            return LRESULT(0);
        }
    }
    if msg == WM_CHAR && GetKeyState(VK_CONTROL.0 as i32) < 0 && matches!(wp.0, 14 | 15 | 19 | 20 | 23) {
        return LRESULT(0); // the control characters of Ctrl+N / O / S: no beep, nothing typed
    }
    if msg == WM_CHAR && GetKeyState(VK_CONTROL.0 as i32) < 0 && matches!(wp.0, 6 | 7 | 8) {
        return LRESULT(0); // Ctrl+F, Ctrl+G, Ctrl+H (whose character would otherwise act as Backspace)
    }
    DefSubclassProc(hwnd, msg, wp, lp)
}

unsafe extern "system" fn proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let s = GetDpiForWindow(hwnd) as f32 / 96.0;
    let at = |lp: LPARAM| {
        let mut rc = RECT::default();
        let _ = GetClientRect(hwnd, &mut rc);
        let (finding, n) = ST.with(|st| st.borrow().as_ref().map(|s| (s.finding, s.tabs.len()))).unwrap_or((false, 1));
        hit((lp.0 & 0xFFFF) as i16 as f32 / s, ((lp.0 >> 16) & 0xFFFF) as i16 as f32 / s, rc.right as f32 / s, finding, n)
    };
    match msg {
        WM_NCCALCSIZE if wp.0 == 1 => {
            if IsZoomed(hwnd).as_bool() {
                let p = &mut *(lp.0 as *mut NCCALCSIZE_PARAMS);
                let f = GetSystemMetrics(SM_CXSIZEFRAME) + GetSystemMetrics(SM_CXPADDEDBORDER);
                p.rgrc[0].left += f;
                p.rgrc[0].top += f;
                p.rgrc[0].right -= f;
                p.rgrc[0].bottom -= f;
            }
        }
        WM_NCHITTEST => {
            let mut pt = POINT { x: (lp.0 & 0xFFFF) as i16 as i32, y: ((lp.0 >> 16) & 0xFFFF) as i16 as i32 };
            let _ = ScreenToClient(hwnd, &mut pt);
            let mut rc = RECT::default();
            let _ = GetClientRect(hwnd, &mut rc);
            let e = (6.0 * s) as i32;
            let (l, t, r, bt) = (pt.x < e, pt.y < e, pt.x >= rc.right - e, pt.y >= rc.bottom - e);
            let n = ST.with(|st| st.try_borrow().ok().and_then(|s| s.as_ref().map(|s| s.tabs.len()))).unwrap_or(1);
            let on_button = hit(pt.x as f32 / s, pt.y as f32 / s, rc.right as f32 / s, false, n).is_some();
            let code = match (IsZoomed(hwnd).as_bool(), l, t, r, bt) {
                (false, true, true, _, _) => HTTOPLEFT,
                (false, _, true, true, _) => HTTOPRIGHT,
                (false, true, _, _, true) => HTBOTTOMLEFT,
                (false, _, _, true, true) => HTBOTTOMRIGHT,
                (false, true, ..) => HTLEFT,
                (false, _, true, ..) => HTTOP,
                (false, _, _, true, _) => HTRIGHT,
                (false, .., true) => HTBOTTOM,
                _ if pt.y < (TABS * s) as i32 && !on_button => HTCAPTION,
                _ => HTCLIENT,
            };
            return LRESULT(code as isize);
        }
        WM_GETMINMAXINFO => {
            let m = &mut *(lp.0 as *mut MINMAXINFO);
            m.ptMinTrackSize = POINT { x: (420.0 * s) as i32, y: (240.0 * s) as i32 };
        }
        WM_ERASEBKGND => return LRESULT(1),
        WM_SIZE => {
            arrange(hwnd);
            let _ = InvalidateRect(Some(hwnd), None, false);
        }
        WM_SETFOCUS => {
            let edit = ST.with(|st| st.borrow().as_ref().map(|s| s.edit)).unwrap_or_default();
            let _ = SetFocus(Some(edit));
        }
        WM_TIMER => {
            // the edit control does not announce caret moves: look a few times a second
            if refresh_position() {
                let _ = InvalidateRect(Some(hwnd), None, false);
            }
        }
        WM_COMMAND => {
            if lp.0 != 0 {
                // from the edit control
                // a control's notice can arrive while we are in the middle of something: then it is skipped
                let Some(main) = ST.with(|st| st.try_borrow().ok().and_then(|s| s.as_ref().map(|s| s.edit.0 as isize == lp.0))) else { return LRESULT(0) };
                let changed = (wp.0 >> 16) as u32 == EN_CHANGE;
                if !main {
                    // typing in the find field: forget the last "No results"
                    if changed && ST.with(|st| st.try_borrow_mut().is_ok_and(|mut s| s.as_mut().is_some_and(|s| std::mem::replace(&mut s.find_miss, false) | !std::mem::take(&mut s.note).is_empty()))) {
                        let _ = InvalidateRect(Some(hwnd), None, false);
                    }
                } else if changed {
                    let first = ST.with(|st| st.try_borrow_mut().is_ok_and(|mut s| s.as_mut().is_some_and(|s| !std::mem::replace(&mut s.dirty, true))));
                    refresh_position();
                    if first {
                        retitle(hwnd);
                    }
                    let _ = InvalidateRect(Some(hwnd), None, false);
                }
            } else {
                command(hwnd, wp.0 & 0xFFFF);
            }
        }
        WM_CTLCOLOREDIT => {
            let dc = HDC(wp.0 as *mut c_void);
            SetTextColor(dc, COLORREF(0xFFFFFF));
            SetBkColor(dc, COLORREF(0x272727));
            return LRESULT(ST.with(|st| st.try_borrow().ok().and_then(|s| s.as_ref().map(|s| s.bg.0 as isize))).unwrap_or(0));
        }
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let dc = BeginPaint(hwnd, &mut ps);
            let mut rc = RECT::default();
            let _ = GetClientRect(hwnd, &mut rc);
            ST.with(|st| {
                let Ok(mut st) = st.try_borrow_mut() else { return };
                let Some(st) = st.as_mut() else { return };
                if st.gfx.is_none() {
                    st.gfx = make_gfx().ok();
                }
                let ok = st.gfx.as_ref().is_some_and(|(rt, ..)| {
                    if rt.BindDC(dc, &rc).is_err() {
                        return true;
                    }
                    rt.SetDpi(96.0 * s, 96.0 * s);
                    rt.BeginDraw();
                    let _ = draw(st, rc.right as f32 / s, rc.bottom as f32 / s, IsZoomed(hwnd).as_bool());
                    rt.EndDraw(None, None).is_ok()
                });
                if !ok {
                    st.gfx = None; // device lost: rebuilt on the next paint
                }
            });
            let _ = EndPaint(hwnd, &ps);
        }
        WM_MOUSEMOVE => {
            let mut tme = TRACKMOUSEEVENT { cbSize: size_of::<TRACKMOUSEEVENT>() as u32, dwFlags: TME_LEAVE, hwndTrack: hwnd, dwHoverTime: 0 };
            let _ = TrackMouseEvent(&mut tme);
            let h = at(lp);
            if ST.with(|st| st.borrow_mut().as_mut().is_some_and(|s| std::mem::replace(&mut s.hover, h) != h)) {
                let _ = InvalidateRect(Some(hwnd), None, false);
            }
        }
        WM_MOUSELEAVE => {
            ST.with(|st| {
                if let Some(s) = st.borrow_mut().as_mut() {
                    s.hover = None;
                }
            });
            let _ = InvalidateRect(Some(hwnd), None, false);
        }
        WM_LBUTTONUP => match at(lp) {
            Some(Hit::Menu(i)) => open_menu(hwnd, i),
            Some(Hit::Min) => _ = ShowWindow(hwnd, SW_MINIMIZE),
            Some(Hit::Max) => _ = ShowWindow(hwnd, if IsZoomed(hwnd).as_bool() { SW_RESTORE } else { SW_MAXIMIZE }),
            Some(Hit::Close) => _ = PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0)),
            Some(Hit::Tab(i)) => {
                if ST.with(|st| st.borrow().as_ref().is_some_and(|s| s.cur != i)) {
                    switch_tab(hwnd, i);
                }
            }
            Some(Hit::TabClose(i)) => close_tab(hwnd, i),
            Some(Hit::NewTab) => new_tab(hwnd),
            Some(Hit::FindNext) => command(hwnd, FIND_NEXT),
            Some(Hit::FindPrev) => command(hwnd, FIND_PREV),
            Some(Hit::FindClose) => command(hwnd, FIND_CLOSE),
            Some(Hit::ReplaceOne) => command(hwnd, REPLACE_ONE),
            Some(Hit::ReplaceAll) => command(hwnd, REPLACE_ALL),
            None => {}
        },
        WM_DROPFILES => {
            // files dragged onto the window open in their own tabs
            let drop = windows::Win32::UI::Shell::HDROP(wp.0 as *mut c_void);
            let n = windows::Win32::UI::Shell::DragQueryFileW(drop, u32::MAX, None);
            let mut paths = Vec::new();
            for i in 0..n {
                let mut buf = [0u16; 1024];
                let len = windows::Win32::UI::Shell::DragQueryFileW(drop, i, Some(&mut buf)) as usize;
                paths.push(String::from_utf16_lossy(&buf[..len]));
            }
            windows::Win32::UI::Shell::DragFinish(drop);
            for p in paths {
                open_file(hwnd, &p);
            }
        }
        WM_CLOSE => {
            // like Windows 11 Notepad: no questions, every tab comes back next time
            if std::env::var_os("SHELLBITS_NOTEPAD_NOSESSION").is_none() {
                save_session(hwnd);
            }
            let _ = DestroyWindow(hwnd);
        }
        WM_DESTROY => {
            WIN.store(0, Relaxed);
            if let Some(st) = ST.with(|st| st.borrow_mut().take()) {
                let _ = DeleteObject(st.font.into());
                let _ = DeleteObject(st.bg.into());
            }
        }
        _ => return DefWindowProcW(hwnd, msg, wp, lp),
    }
    LRESULT(0)
}

unsafe fn make_gfx() -> windows::core::Result<(ID2D1DCRenderTarget, IDWriteFactory, Option<ID2D1Bitmap>)> {
    let f: ID2D1Factory = D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None)?;
    let props = D2D1_RENDER_TARGET_PROPERTIES { pixelFormat: D2D1_PIXEL_FORMAT { format: DXGI_FORMAT_B8G8R8A8_UNORM, alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED }, r#type: crate::flyout::rt_type(), ..Default::default() };
    let rt = f.CreateDCRenderTarget(&props)?;
    crate::flyout::crisp_text(&rt);
    rt.SetTextAntialiasMode(D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE);
    // Windows' own Notepad icon (none if the app is not installed)
    let icon = (|| -> windows::core::Result<ID2D1Bitmap> {
        let wic: IWICImagingFactory = CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)?;
        let px = crate::launcher::icon_pixels(&wic, r"shell:AppsFolder\Microsoft.WindowsNotepad_8wekyb3d8bbwe!App", 32)?;
        let props = D2D1_BITMAP_PROPERTIES { pixelFormat: D2D1_PIXEL_FORMAT { format: DXGI_FORMAT_B8G8R8A8_UNORM, alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED }, dpiX: 96.0, dpiY: 96.0 };
        rt.CreateBitmap(D2D_SIZE_U { width: 32, height: 32 }, Some(px.as_ptr() as *const c_void), 128, &props)
    })()
    .ok();
    Ok((rt, DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED)?, icon))
}

fn request_file() -> std::path::PathBuf {
    std::env::temp_dir().join("shellbits-notepad-open.txt")
}
/// `--snapshot-notepad out.bmp <file>`: the real window, placed off-screen (nothing appears) with no
/// session read or written, captured once it has painted.
pub unsafe fn snapshot(out: &str, file: &str) -> windows::core::Result<()> {
    std::env::set_var("SHELLBITS_NOTEPAD_NOSESSION", "1");
    let inst: HINSTANCE = windows::Win32::System::LibraryLoader::GetModuleHandleW(None)?.into();
    let (w, hh) = (1140, 583);
    show(inst, Some(file.to_string()));
    let h = HWND(WIN.load(Relaxed) as *mut c_void);
    let _ = SetWindowPos(h, None, -4000, -4000, w, hh, SWP_NOZORDER | SWP_NOACTIVATE | SWP_SHOWWINDOW);
    let t0 = std::time::Instant::now();
    let mut msg = MSG::default();
    while t0.elapsed().as_millis() < 900 {
        while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        std::thread::sleep(std::time::Duration::from_millis(15));
    }
    let wdc = GetDC(Some(h));
    let mdc = CreateCompatibleDC(Some(wdc));
    let bi = BITMAPINFO { bmiHeader: BITMAPINFOHEADER { biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32, biWidth: w, biHeight: -hh, biPlanes: 1, biBitCount: 32, ..Default::default() }, ..Default::default() };
    let mut bits = std::ptr::null_mut();
    let dib = CreateDIBSection(Some(mdc), &bi, DIB_RGB_COLORS, &mut bits, None, 0)?;
    let old = SelectObject(mdc, dib.into());
    let _ = windows::Win32::Storage::Xps::PrintWindow(h, mdc, windows::Win32::Storage::Xps::PRINT_WINDOW_FLAGS(2)); // PW_RENDERFULLCONTENT
    let _ = GdiFlush();
    crate::photos::write_bmp(out, w, hh, std::slice::from_raw_parts(bits as *const u8, (w * hh * 4) as usize));
    SelectObject(mdc, old);
    let _ = DeleteObject(dib.into());
    let _ = DeleteDC(mdc);
    ReleaseDC(Some(h), wdc);
    // done: leave at once (closing the window here ran into its own close handling and never returned)
    std::process::exit(0)
}

/// From a second `shellbits --notepad <file>` process: leave the file name for the running one.
pub fn request(path: &str) {
    let _ = std::fs::write(request_file(), path);
}
pub fn take_request() -> Option<String> {
    let s = std::fs::read_to_string(request_file()).ok()?;
    let _ = std::fs::remove_file(request_file());
    let s = s.trim().trim_matches('"').to_string();
    (!s.is_empty()).then_some(s)
}

/// Open Notepad (or bring the open one forward), loading `path` if given. Built on demand, freed on close.
pub unsafe fn show(inst: HINSTANCE, path: Option<String>) {
    let mut h = HWND(WIN.load(Relaxed) as *mut c_void);
    if h.is_invalid() {
        load_extra();
        let wc = WNDCLASSW { lpfnWndProc: Some(proc), hInstance: inst, lpszClassName: w!("shellbits_notepad"), hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(), ..Default::default() };
        RegisterClassW(&wc);
        let Ok(w_) = CreateWindowExW(WINDOW_EX_STYLE(0), w!("shellbits_notepad"), w!("Untitled - Notepad"), WS_OVERLAPPEDWINDOW | WS_CLIPCHILDREN, CW_USEDEFAULT, CW_USEDEFAULT, 1140, 583, None, None, Some(inst), None) else { return };
        h = w_;
        // zoom, word wrap and the status bar come back as they were left
        let (zoom, wrap, status) = parse_prefs(&std::fs::read_to_string(prefs_file()).unwrap_or_default());
        let Some(edit) = make_edit(h, wrap) else {
            let _ = DestroyWindow(h);
            return;
        };
        let find = CreateWindowExW(WINDOW_EX_STYLE(0), w!("EDIT"), w!(""), WS_CHILD | WINDOW_STYLE(ES_AUTOHSCROLL as u32), 0, 0, 10, 10, Some(h), None, Some(inst), None).unwrap_or_default();
        SendMessageW(find, WM_SETFONT, Some(WPARAM(GetStockObject(DEFAULT_GUI_FONT).0 as usize)), Some(LPARAM(1)));
        let _ = SetWindowSubclass(find, Some(edit_proc), 2, 0);
        let repl = CreateWindowExW(WINDOW_EX_STYLE(0), w!("EDIT"), w!(""), WS_CHILD | WINDOW_STYLE(ES_AUTOHSCROLL as u32), 0, 0, 10, 10, Some(h), None, Some(inst), None).unwrap_or_default();
        SendMessageW(repl, WM_SETFONT, Some(WPARAM(GetStockObject(DEFAULT_GUI_FONT).0 as usize)), Some(LPARAM(1)));
        let _ = SetWindowSubclass(repl, Some(edit_proc), 3, 0);
        ST.with(|st| *st.borrow_mut() = Some(State { tabs: vec![Doc::default()], cur: 0, edit, find, repl, mode: 0, note: String::new(), finding: false, find_miss: false, font: HFONT::default(), bg: CreateSolidBrush(COLORREF(0x272727)), path: None, eol: Eol::Crlf, enc: Enc::Utf8, dirty: false, zoom, status, wrap, hover: None, pos: (1, 1, 0), gfx: None }));
        WIN.store(h.0 as isize, Relaxed);
        let dark = 1u32;
        let _ = DwmSetWindowAttribute(h, DWMWA_USE_IMMERSIVE_DARK_MODE, &dark as *const _ as *const c_void, 4);
        let _ = DwmExtendFrameIntoClientArea(h, &MARGINS { cxLeftWidth: 0, cxRightWidth: 0, cyTopHeight: 1, cyBottomHeight: 0 });
        let _ = SetWindowPos(h, None, 0, 0, 0, 0, SWP_FRAMECHANGED | SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER);
        set_font(h);
        arrange(h);
        SetTimer(Some(h), 1, 200, None);
        windows::Win32::UI::Shell::DragAcceptFiles(h, true);
        if std::env::var_os("SHELLBITS_NOTEPAD_NOSESSION").is_none() {
            restore_session(h);
        }
    }
    crate::flyout::show_painted(h, if IsIconic(h).as_bool() { SW_RESTORE } else { SW_SHOW }); // never an empty frame
    crate::flyout::force_foreground(h);
    if let Some(p) = path {
        open_file(h, &p);
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn printed_lines_break_long_ones() {
        assert_eq!(super::print_lines("ab\r\n\r\nabcdef", 4), vec!["ab", "", "abcd", "ef"]);
    }

    #[test]
    fn find_options_and_words() {
        let u = |s: &str| s.encode_utf16().collect::<Vec<u16>>();
        let t = u("Cat cat category");
        assert_eq!(super::find_opts(&t, &u("cat"), 0, true, true, false), Some(4)); // match case skips "Cat"
        assert_eq!(super::find_opts(&t, &u("cat"), 5, true, false, true), Some(0)); // whole word skips "category", wraps
        assert_eq!(super::word_at(&u("the qick fox"), 6), Some((4, 8)));
        assert_eq!(super::word_at(&u("a  b"), 1), None);
        assert_eq!(super::parse_extra("spell=0\nfont=Cascadia Mono\nsize=18"), (false, false, false, "Cascadia Mono".to_string(), 18));
    }

    #[test]
    fn finds_misspellings() {
        unsafe {
            let _ = windows::Win32::System::Com::CoInitializeEx(None, windows::Win32::System::Com::COINIT_APARTMENTTHREADED);
            let t: Vec<u16> = "the qick brown fox".encode_utf16().collect();
            assert_eq!(super::misspelled(&t), vec![(4, 4)]);
        }
    }

    #[test]
    fn squiggle_shape() {
        let w = super::wave(10, 18, 20);
        assert_eq!(w.len(), 5);
        assert_eq!((w[0].x, w[0].y, w[1].y, w[4].x), (10, 20, 18, 18));
    }

    use super::*;
    #[test]
    fn encodings_round_trip() {
        for (bytes, enc, text) in [(&b"plain \xc3\xa9"[..], Enc::Utf8, "plain é"), (&b"\xef\xbb\xbfbom"[..], Enc::Utf8Bom, "bom"), (&b"\xff\xfeh\0i\0"[..], Enc::Utf16Le, "hi")] {
            assert_eq!(decode(bytes), (text.to_string(), enc));
            assert_eq!(encode(text, enc), bytes);
        }
    }
    #[test]
    fn line_endings_survive_an_edit() {
        assert_eq!(eol_of("a\nb\r\nc"), Eol::Lf);
        assert_eq!(eol_of("a\r\nb"), Eol::Crlf);
        assert_eq!(eol_of("a\rb"), Eol::Cr);
        assert_eq!(eol_of("no breaks"), Eol::Crlf);
        // a Unix file goes into the edit control as CRLF and comes back out as LF
        let shown = with_eol("one\ntwo\n", Eol::Crlf);
        assert_eq!(shown, "one\r\ntwo\r\n");
        assert_eq!(with_eol(&shown, Eol::Lf), "one\ntwo\n");
        assert_eq!(with_eol("mixed\r\nends\rhere\n", Eol::Lf), "mixed\nends\nhere\n");
    }
    #[test]
    fn caret_position() {
        let t: Vec<u16> = "ab\r\ncde\r\n".encode_utf16().collect();
        assert_eq!(position(&t, 0), (1, 1, 7)); // 5 letters + 2 line breaks
        assert_eq!(position(&t, 2), (1, 3, 7));
        assert_eq!(position(&t, 4), (2, 1, 7));
        assert_eq!(position(&t, 7), (2, 4, 7));
        assert_eq!(position(&t, 99), (3, 1, 7)); // past the end = the end
        assert_eq!(thousands(14852), "14,852");
    }
    #[test]
    fn hits() {
        assert_eq!(hit(20.0, 58.0, 1140.0, false, 1), Some(Hit::Menu(0)));
        assert_eq!(hit(120.0, 58.0, 1140.0, false, 1), Some(Hit::Menu(2)));
        assert_eq!(hit(1120.0, 10.0, 1140.0, false, 1), Some(Hit::Close));
        assert_eq!(hit(48.0 + TAB_W - 20.0, 26.0, 1140.0, false, 1), Some(Hit::TabClose(0)));
        assert_eq!(hit(48.0 + TAB_W + 20.0, 26.0, 1140.0, false, 1), Some(Hit::NewTab));
        assert_eq!(hit(48.0 + TAB_W + 20.0, 26.0, 1140.0, false, 2), Some(Hit::Tab(1)));
        let tabs = vec![(Some(r"C:\a b.txt".to_string()), false), (None, true)];
        assert_eq!(parse_session(&session_text(1, &tabs)), (1, tabs));
        assert_eq!(hit(500.0, 20.0, 1140.0, false, 1), None); // empty title bar: drags the window
        // the find bar's buttons only exist while it is open
        assert_eq!(hit(1140.0 - 100.0, TABS + MENU + 20.0, 1140.0, true, 1), Some(Hit::FindNext));
        assert_eq!(hit(1140.0 - 30.0, TABS + MENU + 20.0, 1140.0, true, 1), Some(Hit::FindClose));
        assert_eq!(hit(1140.0 - 100.0, TABS + MENU + 20.0, 1140.0, false, 1), None);
    }
    #[test]
    fn replacing_and_lines() {
        let u = |s: &str| s.encode_utf16().collect::<Vec<u16>>();
        assert_eq!(replace_all(&u("One two ONE two one"), &u("one"), &u("1")), (u("1 two 1 two 1"), 3));
        assert_eq!(replace_all(&u("aaaa"), &u("aa"), &u("b")), (u("bb"), 2)); // no overlaps
        assert_eq!(replace_all(&u("abc"), &u("x"), &u("y")), (u("abc"), 0));
        assert_eq!(replace_all(&u("abc"), &u(""), &u("y")), (u("abc"), 0));
        assert_eq!(replace_all(&u("a.b.c"), &u("."), &u("")), (u("abc"), 2)); // replace with nothing
        let t = u("ab\r\ncde\r\n\r\nlast");
        assert_eq!(line_start(&t, 1), Some(0));
        assert_eq!(line_start(&t, 2), Some(4));
        assert_eq!(line_start(&t, 3), Some(9));
        assert_eq!(line_start(&t, 4), Some(11));
        assert_eq!(line_start(&t, 5), None);
        assert_eq!(line_start(&t, 0), None);
    }
    #[test]
    fn preferences() {
        assert_eq!(parse_prefs(""), (100, true, true));
        assert_eq!(parse_prefs("zoom=120 wrap=0 status=1"), (120, false, true));
        assert_eq!(parse_prefs("zoom=9999 wrap=1 status=0"), (500, true, false));
        assert_eq!(parse_prefs("zoom=abc"), (100, true, true));
    }
    #[test]
    fn searching() {
        let u = |s: &str| s.encode_utf16().collect::<Vec<u16>>();
        let t = u("One two ONE two one");
        assert_eq!(find(&t, &u("one"), 0, true), Some(0));
        assert_eq!(find(&t, &u("one"), 3, true), Some(8)); // case is ignored
        assert_eq!(find(&t, &u("one"), 11, true), Some(16));
        assert_eq!(find(&t, &u("one"), 19, true), Some(0)); // wraps to the start
        assert_eq!(find(&t, &u("one"), 16, false), Some(8)); // backward: the match before
        assert_eq!(find(&t, &u("one"), 0, false), Some(16)); // wraps to the end
        assert_eq!(find(&t, &u("three"), 0, true), None);
        assert_eq!(find(&t, &u(""), 0, true), None);
        assert_eq!(find(&u("ab"), &u("abc"), 0, true), None);
        assert_eq!(find(&u("Éa é"), &u("é"), 1, true), Some(3));
    }
}
