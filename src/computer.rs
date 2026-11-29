//! `shellbits --computer-mcp`: an MCP server (JSON-RPC over stdio) that lets an AI agent see the
//! screen and use the mouse and keyboard. Mistral Code adds it to Vibe's config when you switch
//! "Mouse and keyboard" on. Coordinates are the pixels of the last screenshot, which is the whole
//! desktop scaled to fit 1366 px across.

use std::io::{BufRead, Write};
use std::sync::Mutex;

use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::WindowsAndMessaging::*;

/// The last screenshot's mapping: scale (shot px per screen px), and the desktop's origin and size.
static MAP: Mutex<(f64, i32, i32, i32, i32)> = Mutex::new((1.0, 0, 0, 0, 0));
const SHOT_MAX_W: i32 = 1366;

pub fn serve() -> windows::core::Result<()> {
    unsafe {
        let _ = windows::Win32::UI::HiDpi::SetProcessDpiAwarenessContext(windows::Win32::UI::HiDpi::DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let _ = windows::Win32::System::Com::CoInitializeEx(None, windows::Win32::System::Com::COINIT_MULTITHREADED);
    }
    let stdin = std::io::stdin();
    let mut out = std::io::stdout();
    for line in stdin.lock().lines().map_while(Result::ok) {
        let Ok(m) = serde_json::from_str::<serde_json::Value>(&line) else { continue };
        let Some(id) = m.get("id").filter(|i| !i.is_null()).cloned() else { continue }; // a notification
        let reply = match answer(m["method"].as_str().unwrap_or(""), &m["params"]) {
            Ok(r) => serde_json::json!({ "jsonrpc": "2.0", "id": id, "result": r }),
            Err(e) => serde_json::json!({ "jsonrpc": "2.0", "id": id, "error": { "code": -32601, "message": e } }),
        };
        let _ = writeln!(out, "{reply}").and_then(|_| out.flush());
    }
    Ok(())
}

fn answer(method: &str, p: &serde_json::Value) -> Result<serde_json::Value, String> {
    match method {
        "initialize" => Ok(serde_json::json!({
            "protocolVersion": p["protocolVersion"].as_str().unwrap_or("2025-06-18"),
            "capabilities": { "tools": {} },
            "serverInfo": { "name": "computer", "version": env!("CARGO_PKG_VERSION") },
            "instructions": "Control this Windows PC. Always take a screenshot first and after each action to see the result; coordinates are pixels of the latest screenshot.",
        })),
        "ping" => Ok(serde_json::json!({})),
        "tools/list" => Ok(serde_json::json!({ "tools": tools() })),
        "tools/call" => {
            let args = &p["arguments"];
            Ok(match unsafe { call(p["name"].as_str().unwrap_or(""), args) } {
                Ok(content) => serde_json::json!({ "content": content }),
                Err(e) => serde_json::json!({ "content": [{ "type": "text", "text": e }], "isError": true }),
            })
        }
        _ => Err(format!("Unknown method {method}")),
    }
}

pub fn tools() -> serde_json::Value {
    let xy = serde_json::json!({ "x": { "type": "integer" }, "y": { "type": "integer" } });
    let with = |extra: serde_json::Value, req: &[&str]| {
        let mut props = xy.as_object().unwrap().clone();
        if let Some(e) = extra.as_object() { props.extend(e.clone()); }
        serde_json::json!({ "type": "object", "properties": props, "required": req })
    };
    serde_json::json!([
        { "name": "screenshot", "description": "See the whole screen. Returns an image; its pixels are the coordinates the other tools take.", "inputSchema": { "type": "object", "properties": {} } },
        { "name": "click", "description": "Click at x, y (left by default; right or middle, or a double click).", "inputSchema": with(serde_json::json!({ "button": { "type": "string", "enum": ["left", "right", "middle"] }, "double": { "type": "boolean" } }), &["x", "y"]) },
        { "name": "move", "description": "Move the pointer to x, y (hover).", "inputSchema": with(serde_json::json!({}), &["x", "y"]) },
        { "name": "drag", "description": "Press at x, y, move to to_x, to_y, release.", "inputSchema": with(serde_json::json!({ "to_x": { "type": "integer" }, "to_y": { "type": "integer" } }), &["x", "y", "to_x", "to_y"]) },
        { "name": "scroll", "description": "Scroll the wheel at x, y: amount notches, positive up, negative down.", "inputSchema": with(serde_json::json!({ "amount": { "type": "integer" } }), &["x", "y", "amount"]) },
        { "name": "type", "description": "Type text into whatever has the keyboard focus.", "inputSchema": { "type": "object", "properties": { "text": { "type": "string" } }, "required": ["text"] } },
        { "name": "key", "description": "Press a key or combination, e.g. enter, esc, tab, ctrl+s, alt+tab, win+r, ctrl+shift+t, f5.", "inputSchema": { "type": "object", "properties": { "keys": { "type": "string" } }, "required": ["keys"] } },
        { "name": "wait", "description": "Wait some seconds (at most 10) for something to load.", "inputSchema": { "type": "object", "properties": { "seconds": { "type": "number" } }, "required": ["seconds"] } },
    ])
}

/// A shot pixel -> a screen pixel, from the last screenshot's mapping.
pub fn to_screen(x: f64, y: f64, map: (f64, i32, i32, i32, i32)) -> (i32, i32) {
    let (s, ox, oy, w, h) = map;
    (((ox as f64 + x / s).round() as i32).clamp(ox, ox + w.max(1) - 1), ((oy as f64 + y / s).round() as i32).clamp(oy, oy + h.max(1) - 1))
}

unsafe fn call(name: &str, a: &serde_json::Value) -> Result<serde_json::Value, String> {
    let num = |k: &str| a[k].as_f64().ok_or(format!("{k} is missing"));
    let text = |t: String| Ok(serde_json::json!([{ "type": "text", "text": t }]));
    match name {
        "screenshot" => screenshot(),
        "click" | "move" => {
            let (x, y) = (num("x")?, num("y")?);
            let p = to_screen(x, y, *MAP.lock().unwrap());
            move_to(p);
            if name == "move" {
                return text(format!("Pointer at ({x}, {y})."));
            }
            let (down, up) = match a["button"].as_str().unwrap_or("left") {
                "right" => (MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP),
                "middle" => (MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP),
                _ => (MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP),
            };
            for _ in 0..if a["double"] == true { 2 } else { 1 } {
                mouse(down, 0);
                mouse(up, 0);
            }
            text(format!("Clicked at ({x}, {y}). Take a screenshot to see the result."))
        }
        "drag" => {
            let map = *MAP.lock().unwrap();
            move_to(to_screen(num("x")?, num("y")?, map));
            mouse(MOUSEEVENTF_LEFTDOWN, 0);
            std::thread::sleep(std::time::Duration::from_millis(80));
            move_to(to_screen(num("to_x")?, num("to_y")?, map));
            std::thread::sleep(std::time::Duration::from_millis(80));
            mouse(MOUSEEVENTF_LEFTUP, 0);
            text("Dragged.".into())
        }
        "scroll" => {
            move_to(to_screen(num("x")?, num("y")?, *MAP.lock().unwrap()));
            mouse(MOUSEEVENTF_WHEEL, (num("amount")? as i32 * 120) as u32);
            text("Scrolled.".into())
        }
        "type" => {
            let t = a["text"].as_str().ok_or("text is missing")?;
            let mut ins = Vec::new();
            for u in t.replace("\r\n", "\n").encode_utf16() {
                if u == b'\n' as u16 {
                    ins.extend(key_events(VK_RETURN, true));
                    ins.extend(key_events(VK_RETURN, false));
                    continue;
                }
                for up in [false, true] {
                    ins.push(INPUT { r#type: INPUT_KEYBOARD, Anonymous: INPUT_0 { ki: KEYBDINPUT { wScan: u, dwFlags: KEYEVENTF_UNICODE | if up { KEYEVENTF_KEYUP } else { KEYBD_EVENT_FLAGS(0) }, ..Default::default() } } });
                }
            }
            SendInput(&ins, size_of::<INPUT>() as i32);
            text(format!("Typed {} characters.", t.chars().count()))
        }
        "key" => {
            let keys = a["keys"].as_str().ok_or("keys is missing")?;
            let vks = parse_keys(keys).ok_or(format!("Unknown key in \"{keys}\""))?;
            let mut ins: Vec<INPUT> = vks.iter().flat_map(|v| key_events(*v, true)).collect();
            ins.extend(vks.iter().rev().flat_map(|v| key_events(*v, false)));
            SendInput(&ins, size_of::<INPUT>() as i32);
            text(format!("Pressed {keys}."))
        }
        "wait" => {
            std::thread::sleep(std::time::Duration::from_secs_f64(num("seconds")?.clamp(0.0, 10.0)));
            text("Waited.".into())
        }
        _ => Err(format!("No tool called {name}")),
    }
}

/// "ctrl+shift+s" -> the virtual keys to hold, in order.
pub fn parse_keys(keys: &str) -> Option<Vec<VIRTUAL_KEY>> {
    keys.split('+').map(|k| {
        let k = k.trim().to_lowercase();
        Some(match k.as_str() {
            "ctrl" | "control" => VK_CONTROL,
            "shift" => VK_SHIFT,
            "alt" => VK_MENU,
            "win" | "windows" | "super" | "meta" | "cmd" => VK_LWIN,
            "enter" | "return" => VK_RETURN,
            "tab" => VK_TAB,
            "esc" | "escape" => VK_ESCAPE,
            "backspace" => VK_BACK,
            "delete" | "del" => VK_DELETE,
            "space" => VK_SPACE,
            "up" => VK_UP,
            "down" => VK_DOWN,
            "left" => VK_LEFT,
            "right" => VK_RIGHT,
            "home" => VK_HOME,
            "end" => VK_END,
            "pageup" | "pgup" => VK_PRIOR,
            "pagedown" | "pgdn" => VK_NEXT,
            "insert" => VK_INSERT,
            f if f.len() > 1 && f.starts_with('f') && f[1..].parse::<u16>().is_ok_and(|n| (1..=24).contains(&n)) => VIRTUAL_KEY(VK_F1.0 + f[1..].parse::<u16>().unwrap() - 1),
            c if c.chars().count() == 1 => {
                let ch = c.chars().next()?;
                if ch.is_ascii_alphanumeric() { VIRTUAL_KEY(ch.to_ascii_uppercase() as u16) } else {
                    let v = unsafe { VkKeyScanW(ch as u16) };
                    if v == -1 { return None; }
                    VIRTUAL_KEY((v & 0xFF) as u16)
                }
            }
            _ => return None,
        })
    }).collect()
}

fn key_events(vk: VIRTUAL_KEY, down: bool) -> Vec<INPUT> {
    let ext = matches!(vk, VK_UP | VK_DOWN | VK_LEFT | VK_RIGHT | VK_HOME | VK_END | VK_PRIOR | VK_NEXT | VK_INSERT | VK_DELETE | VK_LWIN);
    let flags = (if down { KEYBD_EVENT_FLAGS(0) } else { KEYEVENTF_KEYUP }) | if ext { KEYEVENTF_EXTENDEDKEY } else { KEYBD_EVENT_FLAGS(0) };
    vec![INPUT { r#type: INPUT_KEYBOARD, Anonymous: INPUT_0 { ki: KEYBDINPUT { wVk: vk, dwFlags: flags, ..Default::default() } } }]
}

unsafe fn mouse(flags: MOUSE_EVENT_FLAGS, data: u32) {
    let i = INPUT { r#type: INPUT_MOUSE, Anonymous: INPUT_0 { mi: MOUSEINPUT { dwFlags: flags, mouseData: data, ..Default::default() } } };
    SendInput(&[i], size_of::<INPUT>() as i32);
}

unsafe fn move_to((x, y): (i32, i32)) {
    let _ = SetCursorPos(x, y);
}

/// The whole desktop, scaled to fit SHOT_MAX_W across, as a PNG image block; remembers the mapping.
unsafe fn screenshot() -> Result<serde_json::Value, String> {
    let (vx, vy, vw, vh) = (GetSystemMetrics(SM_XVIRTUALSCREEN), GetSystemMetrics(SM_YVIRTUALSCREEN), GetSystemMetrics(SM_CXVIRTUALSCREEN), GetSystemMetrics(SM_CYVIRTUALSCREEN));
    let s = (SHOT_MAX_W as f64 / vw.max(1) as f64).min(1.0);
    let (tw, th) = (((vw as f64) * s).round() as i32, ((vh as f64) * s).round() as i32);
    let screen = GetDC(None);
    let mem = CreateCompatibleDC(Some(screen));
    let bmp = CreateCompatibleBitmap(screen, tw, th);
    let old = SelectObject(mem, bmp.into());
    SetStretchBltMode(mem, HALFTONE);
    let ok = StretchBlt(mem, 0, 0, tw, th, Some(screen), vx, vy, vw, vh, SRCCOPY | CAPTUREBLT).as_bool();
    SelectObject(mem, old);
    let _ = DeleteDC(mem);
    ReleaseDC(None, screen);
    if !ok {
        let _ = DeleteObject(bmp.into());
        return Err("Couldn't capture the screen.".into());
    }
    let path = std::env::temp_dir().join(format!("computer-mcp-{}.png", std::process::id()));
    let saved = crate::snip::save_png_at(bmp, &path);
    let _ = DeleteObject(bmp.into());
    saved.map_err(|e| e.to_string())?;
    let bytes = std::fs::read(&path).map_err(|e| e.to_string())?;
    let _ = std::fs::remove_file(&path);
    *MAP.lock().unwrap() = (s, vx, vy, vw, vh);
    Ok(serde_json::json!([
        { "type": "image", "data": crate::mistral::base64(&bytes), "mimeType": "image/png" },
        { "type": "text", "text": format!("Screenshot {tw}x{th}. Click, move, drag and scroll take x, y in these pixels.") },
    ]))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_and_coordinates() {
        assert_eq!(parse_keys("ctrl+shift+s"), Some(vec![VK_CONTROL, VK_SHIFT, VIRTUAL_KEY(b'S' as u16)]));
        assert_eq!(parse_keys("f5"), Some(vec![VIRTUAL_KEY(VK_F1.0 + 4)]));
        assert_eq!(parse_keys("win+r"), Some(vec![VK_LWIN, VIRTUAL_KEY(b'R' as u16)]));
        assert!(parse_keys("ctrl+banana").is_none());
        // a 1366-wide shot of a 2732-wide desktop starting at -1366
        assert_eq!(to_screen(100.0, 50.0, (0.5, -1366, 0, 2732, 1536)), (-1166, 100));
        assert_eq!(to_screen(99999.0, 0.0, (0.5, 0, 0, 1920, 1080)), (1919, 0));
        assert_eq!(answer("tools/list", &serde_json::Value::Null).unwrap()["tools"].as_array().unwrap().len(), 8);
        assert!(answer("initialize", &serde_json::json!({ "protocolVersion": "2025-03-26" })).unwrap()["capabilities"]["tools"].is_object());
    }
}
