//! Calculator's other modes: Programmer (HEX / DEC / OCT / BIN, bit operations), Date calculation
//! (difference between two dates) and the Length and Temperature converters. Engines are pure and
//! unit-tested; drawing and hit-testing follow calc.rs's look (keys 4 px rounded, #3B3B3B / #323232).

use windows::core::w;
use windows::Win32::Graphics::Direct2D::Common::*;
use windows::Win32::Graphics::Direct2D::*;
use windows::Win32::Graphics::DirectWrite::*;

use crate::flyout::{rect, rrect, utf16};
use crate::quick::rgb;

pub const NAMES: [&str; 16] = ["Programmer", "Date calculation", "Length", "Temperature", "Volume", "Weight and mass", "Energy", "Area", "Speed", "Time", "Power", "Data", "Pressure", "Angle", "Currency", "Graphing"];

// ======================= Programmer =======================

#[derive(Clone, Debug, PartialEq)]
pub struct Prog {
    pub base: u32,              // 16, 10, 8 or 2
    pub value: i64,             // what is shown
    pending: Option<(i64, char)>,
    fresh: bool,                // the next digit starts a new number
}

impl Default for Prog {
    fn default() -> Self { Prog { base: 10, value: 0, pending: None, fresh: false } }
}

fn apply(a: i64, op: char, b: i64) -> i64 {
    match op {
        '+' => a.wrapping_add(b),
        '-' => a.wrapping_sub(b),
        '*' => a.wrapping_mul(b),
        '/' => if b == 0 { 0 } else { a.wrapping_div(b) },
        '%' => if b == 0 { 0 } else { a.wrapping_rem(b) },
        '&' => a & b,
        '|' => a | b,
        '^' => a ^ b,
        '<' => a.wrapping_shl(b as u32 & 63),
        '>' => a.wrapping_shr(b as u32 & 63),
        _ => b,
    }
}

impl Prog {
    /// Digits 0-9 a-f (if the base allows), + - * / % & | ^ < > operators, = equals, ~ NOT,
    /// n negate, X clear, \u{8} backspace.
    pub fn key(&mut self, k: char) {
        if let Some(d) = k.to_digit(16).filter(|d| *d < self.base) {
            if self.fresh { self.value = 0; self.fresh = false; }
            self.value = self.value.wrapping_mul(self.base as i64).wrapping_add(d as i64);
            return;
        }
        match k {
            '+' | '-' | '*' | '/' | '%' | '&' | '|' | '^' | '<' | '>' => {
                let v = match self.pending { Some((a, op)) if !self.fresh => apply(a, op, self.value), _ => self.value };
                self.value = v;
                self.pending = Some((v, k));
                self.fresh = true;
            }
            '=' => {
                if let Some((a, op)) = self.pending.take() {
                    self.value = apply(a, op, self.value);
                }
                self.fresh = true;
            }
            '~' => self.value = !self.value,
            'n' => self.value = self.value.wrapping_neg(),
            'X' => *self = Prog { base: self.base, ..Default::default() },
            '\u{8}' => self.value /= self.base as i64,
            _ => {}
        }
    }
}

/// A value in a base as Calculator shows it: HEX upper case, BIN in groups of four; negative numbers
/// in HEX / OCT / BIN as their 64-bit two's complement (QWORD), like Windows.
pub fn in_base(v: i64, base: u32) -> String {
    match base {
        10 => v.to_string(),
        16 => format!("{:X}", v),
        8 => format!("{:o}", v),
        _ => {
            let b = format!("{:b}", v);
            let pad = (4 - b.len() % 4) % 4;
            let b = "0".repeat(pad) + &b;
            b.as_bytes().chunks(4).map(|c| std::str::from_utf8(c).unwrap()).collect::<Vec<_>>().join(" ")
        }
    }
}

const PROG_KEYS: [(&str, char); 30] = [
    ("A", 'a'), ("<<", '<'), (">>", '>'), ("CE", 'X'), ("\u{232B}", '\u{8}'),
    ("B", 'b'), ("AND", '&'), ("OR", '|'), ("XOR", '^'), ("\u{00F7}", '/'),
    ("C", 'c'), ("7", '7'), ("8", '8'), ("9", '9'), ("\u{00D7}", '*'),
    ("D", 'd'), ("4", '4'), ("5", '5'), ("6", '6'), ("\u{2212}", '-'),
    ("E", 'e'), ("1", '1'), ("2", '2'), ("3", '3'), ("+", '+'),
    ("F", 'f'), ("NOT", '~'), ("0", '0'), ("+/\u{2212}", 'n'), ("=", '='),
];
const BASES: [(&str, u32); 4] = [("HEX", 16), ("DEC", 10), ("OCT", 8), ("BIN", 2)];

// ======================= Date calculation =======================

/// Days since 1970-01-01 for a civil date (Howard Hinnant's algorithm).
pub fn days(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe - 719468
}

/// "2026-11-13" -> (y, m, d) when it is a real date.
pub fn parse_date(t: &str) -> Option<(i64, i64, i64)> {
    let p: Vec<i64> = t.trim().split('-').filter_map(|x| x.parse().ok()).collect();
    let [y, m, d] = p[..] else { return None };
    let dim = [31, if (y % 4 == 0 && y % 100 != 0) || y % 400 == 0 { 29 } else { 28 }, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31];
    ((1..=12).contains(&m) && d >= 1 && d <= dim[(m - 1) as usize] && (1..=9999).contains(&y)).then_some((y, m, d))
}

/// The difference as Calculator words it: ("1 year, 2 months, 3 days", total days).
pub fn date_diff(a: (i64, i64, i64), b: (i64, i64, i64)) -> (String, i64) {
    let (a, b) = if days(a.0, a.1, a.2) <= days(b.0, b.1, b.2) { (a, b) } else { (b, a) };
    let total = days(b.0, b.1, b.2) - days(a.0, a.1, a.2);
    let mut months = (b.0 - a.0) * 12 + (b.1 - a.1);
    if b.2 < a.2 { months -= 1; }
    // the date `months` after a, then the days left
    let (my, mm) = (a.0 + (a.1 - 1 + months) / 12, (a.1 - 1 + months) % 12 + 1);
    let last = parse_date(&format!("{my}-{mm}-{}", a.2)).map_or_else(|| (1..=31).rev().find(|d| parse_date(&format!("{my}-{mm}-{d}")).is_some()).unwrap_or(28), |_| a.2);
    let rest = days(b.0, b.1, b.2) - days(my, mm, last);
    let (y, m) = (months / 12, months % 12);
    let plural = |n: i64, w: &str| format!("{n} {w}{}", if n == 1 { "" } else { "s" });
    let mut parts = Vec::new();
    if y > 0 { parts.push(plural(y, "year")); }
    if m > 0 { parts.push(plural(m, "month")); }
    if rest > 0 || parts.is_empty() { parts.push(plural(rest, "day")); }
    (if total == 0 { "Same dates".into() } else { parts.join(", ") }, total)
}

// ======================= Converters =======================

/// Length units with their size in metres.
pub const LENGTH: [(&str, f64); 9] = [("Millimetres", 0.001), ("Centimetres", 0.01), ("Metres", 1.0), ("Kilometres", 1000.0), ("Inches", 0.0254), ("Feet", 0.3048), ("Yards", 0.9144), ("Miles", 1609.344), ("Nautical miles", 1852.0)];
pub const TEMPERATURE: [&str; 3] = ["Celsius", "Fahrenheit", "Kelvin"];
// every other converter: each unit's size in one base unit, in Calculator's order
pub const VOLUME: [(&str, f64); 10] = [("Millilitres", 0.001), ("Litres", 1.0), ("Cubic metres", 1000.0), ("Teaspoons (US)", 0.00492892), ("Tablespoons (US)", 0.0147868), ("Fluid ounces (US)", 0.0295735), ("Cups (US)", 0.24), ("Pints (US)", 0.473176), ("Quarts (US)", 0.946353), ("Gallons (US)", 3.78541)];
pub const WEIGHT: [(&str, f64); 8] = [("Milligrams", 0.000001), ("Grams", 0.001), ("Kilograms", 1.0), ("Metric tonnes", 1000.0), ("Ounces", 0.0283495), ("Pounds", 0.453592), ("Stone", 6.35029), ("Short tons (US)", 907.185)];
pub const ENERGY: [(&str, f64); 7] = [("Joules", 1.0), ("Kilojoules", 1000.0), ("Thermal calories", 4.184), ("Food calories", 4184.0), ("Watt-hours", 3600.0), ("Kilowatt-hours", 3_600_000.0), ("British thermal units", 1055.06)];
pub const AREA: [(&str, f64); 9] = [("Square millimetres", 0.000001), ("Square centimetres", 0.0001), ("Square metres", 1.0), ("Hectares", 10000.0), ("Square kilometres", 1_000_000.0), ("Square inches", 0.00064516), ("Square feet", 0.092903), ("Acres", 4046.86), ("Square miles", 2_589_988.0)];
pub const SPEED: [(&str, f64); 6] = [("Metres per second", 1.0), ("Kilometres per hour", 0.277778), ("Miles per hour", 0.44704), ("Feet per second", 0.3048), ("Knots", 0.514444), ("Mach", 340.3)];
pub const TIME: [(&str, f64); 8] = [("Milliseconds", 0.001), ("Seconds", 1.0), ("Minutes", 60.0), ("Hours", 3600.0), ("Days", 86400.0), ("Weeks", 604800.0), ("Years", 31_557_600.0), ("Microseconds", 0.000001)];
pub const POWER: [(&str, f64); 5] = [("Watts", 1.0), ("Kilowatts", 1000.0), ("Horsepower (US)", 745.7), ("Foot-pounds/minute", 0.0225970), ("BTUs/minute", 17.5843)];
pub const DATA: [(&str, f64); 9] = [("Bits", 0.125), ("Bytes", 1.0), ("Kilobytes", 1000.0), ("Kibibytes", 1024.0), ("Megabytes", 1e6), ("Mebibytes", 1_048_576.0), ("Gigabytes", 1e9), ("Gibibytes", 1_073_741_824.0), ("Terabytes", 1e12)];
pub const PRESSURE: [(&str, f64); 6] = [("Pascals", 1.0), ("Kilopascals", 1000.0), ("Bars", 100000.0), ("Atmospheres", 101325.0), ("Millimetres of mercury", 133.322), ("Pounds per square inch", 6894.76)];
pub const ANGLE: [(&str, f64); 3] = [("Degrees", 1.0), ("Radians", 57.29577951308232), ("Gradians", 0.9)];

/// The unit table of a converter page (tool numbers as in NAMES, plus one).
pub fn table(tool: u8) -> &'static [(&'static str, f64)] {
    match tool { 15 => currency(), 3 => &LENGTH, 5 => &VOLUME, 6 => &WEIGHT, 7 => &ENERGY, 8 => &AREA, 9 => &SPEED, 10 => &TIME, 11 => &POWER, 12 => &DATA, 13 => &PRESSURE, _ => &ANGLE }
}

// ======================= Currency =======================
// The European Central Bank's daily reference rates (a public feed), kept a day in
// %LOCALAPPDATA%\shellbits\rates.xml and refreshed in the background with Windows' own curl.

static RATES: std::sync::RwLock<&'static [(&'static str, f64)]> = std::sync::RwLock::new(&[("EUR", 1.0)]);
static RATES_ASKED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
const RATES_URL: &str = "https://www.ecb.europa.eu/stats/eurofxref/eurofxref-daily.xml";

/// Units for the converter from the feed's XML: EUR first, each currency as its worth in euros.
pub fn parse_rates(xml: &str) -> Vec<(String, f64)> {
    let mut v = vec![("EUR".to_string(), 1.0)];
    for part in xml.split("currency='").skip(1) {
        let code = &part[..part.find('\'').unwrap_or(0)];
        let rate = part.split("rate='").nth(1).and_then(|r| r.split('\'').next()).and_then(|r| r.parse::<f64>().ok());
        if let Some(r) = rate.filter(|r| *r > 0.0 && code.len() == 3) {
            v.push((code.to_string(), 1.0 / r));
        }
    }
    v
}

fn rates_file() -> std::path::PathBuf {
    std::path::PathBuf::from(std::env::var("LOCALAPPDATA").unwrap_or_default()).join("shellbits").join("rates.xml")
}

fn set_rates(xml: &str) {
    let v = parse_rates(xml);
    if v.len() > 1 {
        let leaked: Vec<(&'static str, f64)> = v.into_iter().map(|(c, r)| (&*Box::leak(c.into_boxed_str()), r)).collect();
        *RATES.write().unwrap() = Box::leak(leaked.into_boxed_slice()); // ponytail: leaks a few KB once a day the panel is used
    }
}

fn currency() -> &'static [(&'static str, f64)] {
    if !RATES_ASKED.swap(true, std::sync::atomic::Ordering::Relaxed) {
        let f = rates_file();
        let cached = std::fs::read_to_string(&f).unwrap_or_default();
        set_rates(&cached);
        let old = std::fs::metadata(&f).and_then(|m| m.modified()).ok().and_then(|m| m.elapsed().ok()).is_none_or(|e| e.as_secs() > 86_400);
        if old {
            std::thread::spawn(move || {
                use std::os::windows::process::CommandExt;
                let out = std::process::Command::new("curl.exe").args(["-s", "-m", "15", RATES_URL]).creation_flags(0x0800_0000).output();
                if let Some(o) = out.ok().filter(|o| o.status.success()) {
                    let xml = String::from_utf8_lossy(&o.stdout).into_owned();
                    if parse_rates(&xml).len() > 1 {
                        if let Some(d) = f.parent() { let _ = std::fs::create_dir_all(d); }
                        let _ = std::fs::write(&f, &xml);
                        set_rates(&xml);
                    }
                }
            });
        }
    }
    *RATES.read().unwrap()
}

pub fn convert_length(v: f64, from: usize, to: usize) -> f64 {
    v * LENGTH[from].1 / LENGTH[to].1
}

pub fn convert_temperature(v: f64, from: usize, to: usize) -> f64 {
    let c = match from { 1 => (v - 32.0) * 5.0 / 9.0, 2 => v - 273.15, _ => v };
    match to { 1 => c * 9.0 / 5.0 + 32.0, 2 => c + 273.15, _ => c }
}

/// A result with up to 10 significant digits and no trailing zeros.
pub fn tidy(v: f64) -> String {
    if !v.is_finite() { return "\u{2013}".into(); }
    let s = format!("{:.*}", (9 - v.abs().max(1.0).log10().floor() as i32).clamp(0, 12) as usize, v);
    let s = if s.contains('.') { s.trim_end_matches('0').trim_end_matches('.').to_string() } else { s };
    if s == "-0" { "0".into() } else { s }
}

const NUM_KEYS: [(&str, char); 16] = [
    ("CE", 'X'), ("\u{232B}", '\u{8}'), ("+/\u{2212}", 'n'), ("", ' '),
    ("7", '7'), ("8", '8'), ("9", '9'), ("", ' '),
    ("4", '4'), ("5", '5'), ("6", '6'), ("", ' '),
    ("1", '1'), ("2", '2'), ("3", '3'), (".", '.'),
];

// ======================= state, input =======================

#[derive(Clone, Debug)]
pub struct Tools {
    pub prog: Prog,
    pub date: [String; 2],
    pub field: usize,
    pub input: String,
    pub units: [usize; 2],
    pub graph: String, // Graphing: y = this, in x
    pub graph_range: f32, // Graphing: x and y run from -this to +this across the shorter side (wheel zooms)
}

// ======================= Graphing =======================

/// Evaluate a formula in x: + - * / ^, brackets, implicit times (2x, 3(x+1)), pi, e and
/// sin cos tan asin acos atan sqrt abs ln log exp floor ceil. None when it does not parse.
pub fn eval(src: &str, x: f64) -> Option<f64> {
    struct P<'a> { s: &'a [u8], i: usize, x: f64 }
    impl P<'_> {
        fn ws(&mut self) { while self.s.get(self.i) == Some(&b' ') { self.i += 1; } }
        fn peek(&mut self) -> Option<u8> { self.ws(); self.s.get(self.i).copied() }
        fn sum(&mut self) -> Option<f64> {
            let mut v = self.prod()?;
            while let Some(c @ (b'+' | b'-')) = self.peek() { self.i += 1; let r = self.prod()?; v = if c == b'+' { v + r } else { v - r }; }
            Some(v)
        }
        fn prod(&mut self) -> Option<f64> {
            let mut v = self.unary()?;
            loop {
                match self.peek() {
                    Some(c @ (b'*' | b'/')) => { self.i += 1; let r = self.unary()?; v = if c == b'*' { v * r } else { v / r }; }
                    Some(c) if c == b'(' || c.is_ascii_alphanumeric() || c == b'.' => v *= self.power()?, // implicit times
                    _ => return Some(v),
                }
            }
        }
        fn unary(&mut self) -> Option<f64> {
            if self.peek() == Some(b'-') { self.i += 1; return Some(-self.unary()?); }
            if self.peek() == Some(b'+') { self.i += 1; }
            self.power()
        }
        fn power(&mut self) -> Option<f64> {
            let b = self.atom()?;
            if self.peek() == Some(b'^') { self.i += 1; return Some(b.powf(self.unary()?)); }
            Some(b)
        }
        fn atom(&mut self) -> Option<f64> {
            let c = self.peek()?;
            if c == b'(' {
                self.i += 1;
                let v = self.sum()?;
                if self.peek() != Some(b')') { return None; }
                self.i += 1;
                return Some(v);
            }
            let start = self.i;
            if c.is_ascii_digit() || c == b'.' {
                while self.s.get(self.i).is_some_and(|c| c.is_ascii_digit() || *c == b'.') { self.i += 1; }
                return std::str::from_utf8(&self.s[start..self.i]).ok()?.parse().ok();
            }
            while self.s.get(self.i).is_some_and(|c| c.is_ascii_alphabetic()) { self.i += 1; }
            let name = std::str::from_utf8(&self.s[start..self.i]).ok()?.to_ascii_lowercase();
            match name.as_str() {
                "x" => Some(self.x),
                "pi" => Some(std::f64::consts::PI),
                "e" => Some(std::f64::consts::E),
                "" => None,
                f => {
                    let a = self.power()?;
                    Some(match f { "sin" => a.sin(), "cos" => a.cos(), "tan" => a.tan(), "asin" => a.asin(), "acos" => a.acos(), "atan" => a.atan(), "sqrt" => a.sqrt(), "abs" => a.abs(), "ln" => a.ln(), "log" => a.log10(), "exp" => a.exp(), "floor" => a.floor(), "ceil" => a.ceil(), _ => return None })
                }
            }
        }
    }
    let mut p = P { s: src.as_bytes(), i: 0, x };
    let v = p.sum()?;
    (p.peek().is_none()).then_some(v)
}

impl Default for Tools {
    fn default() -> Self {
        let today = unsafe { windows::Win32::System::SystemInformation::GetLocalTime() };
        let t = format!("{:04}-{:02}-{:02}", today.wYear, today.wMonth, today.wDay);
        Tools { prog: Prog::default(), date: [t.clone(), t], field: 1, input: "0".into(), units: [5, 2], graph: "sin(x)".into(), graph_range: 10.0 }
    }
}

impl Tools {
    /// A typed or clicked key for `tool` (1 Programmer, 2 Date, 3 Length, 4 Temperature).
    pub fn key(&mut self, tool: u8, k: char) {
        match tool {
            1 => self.prog.key(k),
            16 => match k {
                '\u{8}' => { self.graph.pop(); }
                'X' => self.graph.clear(),
                '=' => {}
                c if c == ' ' || c.is_ascii_graphic() => self.graph.push(c),
                _ => {}
            },
            2 => {
                let f = &mut self.date[self.field];
                match k {
                    '0'..='9' if f.len() < 10 => {
                        if f.len() == 10 { f.clear(); }
                        f.push(k);
                        if f.len() == 4 || f.len() == 7 { f.push('-'); }
                    }
                    '0'..='9' => { f.clear(); f.push(k); }
                    '\u{8}' => { f.pop(); if f.ends_with('-') { f.pop(); } }
                    'X' => f.clear(),
                    '\t' => self.field = 1 - self.field,
                    _ => {}
                }
            }
            _ => {
                let s = &mut self.input;
                match k {
                    '0'..='9' => { if s == "0" { s.clear(); } s.push(k); }
                    '.' if !s.contains('.') => { if s.is_empty() { s.push('0'); } s.push('.'); }
                    '\u{8}' => { s.pop(); }
                    'X' => s.clear(),
                    'n' => { if s.starts_with('-') { s.remove(0); } else if !s.is_empty() { s.insert(0, '-'); } }
                    _ => {}
                }
                if s.is_empty() || s == "-" { *s = "0".into(); }
            }
        }
    }

    pub fn result(&self, tool: u8) -> String {
        let v: f64 = self.input.parse().unwrap_or(0.0);
        match tool {
            0..=2 | 16 => String::new(),
            4 => tidy(convert_temperature(v, self.units[0].min(2), self.units[1].min(2))),
            t => {
                let tb = table(t);
                let (a, b) = (self.units[0].min(tb.len() - 1), self.units[1].min(tb.len() - 1));
                tidy(v * tb[a].1 / tb[b].1)
            }
        }
    }

    pub fn unit_names(tool: u8) -> Vec<&'static str> {
        if tool == 4 { TEMPERATURE.to_vec() } else { table(tool).iter().map(|u| u.0).collect() }
    }
}

// ======================= layout =======================

/// Click codes: 0.. keypad keys, 100 + n base rows / date fields / unit buttons.
fn keypad(tool: u8) -> (&'static [(&'static str, char)], usize) {
    if tool == 1 { (&PROG_KEYS, 5) } else { (&NUM_KEYS, 4) }
}

fn keypad_top(tool: u8, h: f32) -> f32 {
    if tool == 1 { (h * 0.42).max(300.0) } else { (h * 0.48).max(320.0) }
}

fn key_rect(tool: u8, i: usize, w: f32, h: f32) -> D2D_RECT_F {
    let (keys, cols) = keypad(tool);
    let rows = keys.len() / cols;
    let top = keypad_top(tool, h);
    let (kw, kh) = ((w - 10.0) / cols as f32, (h - top - 5.0) / rows as f32);
    let (c, r) = ((i % cols) as f32, (i / cols) as f32);
    rect(5.0 + c * kw + 1.0, top + r * kh + 1.0, 5.0 + (c + 1.0) * kw - 1.0, top + (r + 1.0) * kh - 1.0)
}

fn extra_rects(tool: u8, w: f32, h: f32) -> Vec<D2D_RECT_F> {
    match tool {
        1 => (0..4).map(|k| { let y = 170.0 + k as f32 * 30.0; rect(12.0, y, w - 12.0, y + 28.0) }).collect(),
        2 => (0..2).map(|k| { let y = 110.0 + k as f32 * 84.0; rect(16.0, y + 22.0, w.min(420.0), y + 58.0) }).collect(),
        16 => Vec::new(),
        _ => { let _ = h; (0..2).map(|k| { let y = 170.0 + k as f32 * 110.0; rect(16.0, y, 260.0, y + 32.0) }).collect() }
    }
}

/// What is under (x, y) below the header, as a click code.
pub fn hit(tool: u8, x: f32, y: f32, w: f32, h: f32) -> Option<usize> {
    let inside = |r: &D2D_RECT_F| x >= r.left && x < r.right && y >= r.top && y < r.bottom;
    if let Some(k) = extra_rects(tool, w, h).iter().position(inside) {
        return Some(100 + k);
    }
    if tool == 2 && y > keypad_top(tool, h) { /* date uses the same number pad */ }
    if tool == 16 { return None; } // Graphing is typed
    let (keys, _) = keypad(tool);
    (0..keys.len()).find(|i| keys[*i].1 != ' ' && inside(&key_rect(tool, *i, w, h)))
}

/// The key a click code stands for (keypad codes only).
pub fn key_of(tool: u8, code: usize) -> Option<char> {
    keypad(tool).0.get(code).map(|k| k.1).filter(|c| *c != ' ')
}

/// Whether a key is greyed out (Programmer digits the base does not have).
fn disabled(tool: u8, base: u32, k: char) -> bool {
    tool == 1 && k.to_digit(16).is_some_and(|d| d >= base) && k != 'X'
}

pub unsafe fn draw(t: &Tools, tool: u8, hover: Option<usize>, accent: D2D1_COLOR_F, rt: &ID2D1DCRenderTarget, dw: &IDWriteFactory, w: f32, h: f32) -> windows::core::Result<()> {
    let b = |v: u32| rt.CreateSolidColorBrush(&rgb(v), None);
    let font = |size: f32, weight: DWRITE_FONT_WEIGHT, align: DWRITE_TEXT_ALIGNMENT| -> windows::core::Result<IDWriteTextFormat> {
        let f = dw.CreateTextFormat(w!("Segoe UI Variable Display"), None, weight, DWRITE_FONT_STYLE_NORMAL, DWRITE_FONT_STRETCH_NORMAL, size, w!("en-us"))?;
        f.SetTextAlignment(align)?;
        f.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER)?;
        f.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP)?;
        Ok(f)
    };
    let text = |s: &str, f: &IDWriteTextFormat, r: D2D_RECT_F, br: &ID2D1SolidColorBrush| rt.DrawText(&utf16(s), f, &r, br, D2D1_DRAW_TEXT_OPTIONS_CLIP, DWRITE_MEASURING_MODE_NATURAL);
    let (white, soft) = (b(0xFFFFFF)?, b(0xC5C5C5)?);
    let (lead, mid, trail) = (DWRITE_TEXT_ALIGNMENT_LEADING, DWRITE_TEXT_ALIGNMENT_CENTER, DWRITE_TEXT_ALIGNMENT_TRAILING);
    let (n, sb) = (DWRITE_FONT_WEIGHT_NORMAL, DWRITE_FONT_WEIGHT_SEMI_BOLD);
    let extra = extra_rects(tool, w, h);
    match tool {
        1 => {
            text(&in_base(t.prog.value, t.prog.base), &font(if t.prog.base == 2 { 26.0 } else { 46.0 }, sb, trail)?, rect(12.0, 82.0, w - 16.0, 160.0), &white);
            for (k, (name, base)) in BASES.iter().enumerate() {
                let r = extra[k];
                if t.prog.base == *base {
                    rt.FillRoundedRectangle(&rrect(rect(r.left, r.top + 6.0, r.left + 3.0, r.bottom - 6.0), 1.5), &rt.CreateSolidColorBrush(&accent, None)?);
                } else if hover == Some(100 + k) {
                    rt.FillRoundedRectangle(&rrect(r, 4.0), &b(0x2D2D2D)?);
                }
                text(name, &font(14.0, sb, lead)?, rect(r.left + 12.0, r.top, r.left + 60.0, r.bottom), &white);
                text(&in_base(t.prog.value, *base), &font(14.0, n, lead)?, rect(r.left + 66.0, r.top, r.right, r.bottom), &soft);
            }
        }
        2 => {
            text("From", &font(14.0, n, lead)?, rect(16.0, 110.0, 300.0, 132.0), &soft);
            text("To", &font(14.0, n, lead)?, rect(16.0, 194.0, 300.0, 216.0), &soft);
            for (k, r) in extra.iter().enumerate() {
                rt.FillRoundedRectangle(&rrect(*r, 4.0), &b(if hover == Some(100 + k) { 0x3A3A3A } else { 0x2D2D2D })?);
                if t.field == k {
                    rt.FillRectangle(&rect(r.left + 2.0, r.bottom - 2.0, r.right - 2.0, r.bottom), &rt.CreateSolidColorBrush(&accent, None)?);
                }
                text(&t.date[k], &font(16.0, n, lead)?, rect(r.left + 12.0, r.top, r.right, r.bottom), &white);
            }
            let res = match (parse_date(&t.date[0]), parse_date(&t.date[1])) {
                (Some(a), Some(c)) => { let (words, total) = date_diff(a, c); (words, format!("{total} day{}", if total == 1 { "" } else { "s" })) }
                _ => ("Type dates as YYYY-MM-DD".into(), String::new()),
            };
            text("Difference", &font(14.0, n, lead)?, rect(16.0, 270.0, w, 290.0), &soft);
            text(&res.0, &font(24.0, sb, lead)?, rect(16.0, 292.0, w - 16.0, 326.0), &white);
            text(&res.1, &font(14.0, n, lead)?, rect(16.0, 326.0, w - 16.0, 348.0), &soft);
        }
        16 => {
            text(&format!("y = {}", t.graph), &font(22.0, sb, lead)?, rect(16.0, 84.0, w - 16.0, 120.0), &white);
            let ok = eval(&t.graph, 1.0).is_some() || t.graph.is_empty();
            text(if ok { "Type a formula in x, e.g. x^2 - 3, 2sin(x), sqrt(abs(x)). Esc clears." } else { "That formula doesn't work out yet." }, &font(12.0, n, lead)?, rect(16.0, 120.0, w - 16.0, 140.0), &soft);
            // the plot: x and y from -10 to 10 across the shorter side, same scale both ways
            let area = rect(12.0, 148.0, w - 12.0, h - 12.0);
            rt.FillRoundedRectangle(&rrect(area, 6.0), &b(0x202020)?);
            let (cx, cy) = ((area.left + area.right) / 2.0, (area.top + area.bottom) / 2.0);
            let unit = ((area.right - area.left).min(area.bottom - area.top) / (2.0 * t.graph_range)).max(0.001);
            let step = 10f32.powf((t.graph_range / 2.0).log10().floor()); // grid every 0.1, 1, 10 ... as you zoom
            let unit_g = unit * step;
            rt.PushAxisAlignedClip(&area, D2D1_ANTIALIAS_MODE_ALIASED);
            let grid = b(0x2E2E2E)?;
            let n_x = ((area.right - area.left) / unit_g / 2.0) as i32 + 1;
            let n_y = ((area.bottom - area.top) / unit_g / 2.0) as i32 + 1;
            for k in -n_x..=n_x { let x = cx + k as f32 * unit_g; rt.DrawLine(windows_numerics::Vector2 { X: x, Y: area.top }, windows_numerics::Vector2 { X: x, Y: area.bottom }, &grid, 1.0, None); }
            for k in -n_y..=n_y { let y = cy + k as f32 * unit_g; rt.DrawLine(windows_numerics::Vector2 { X: area.left, Y: y }, windows_numerics::Vector2 { X: area.right, Y: y }, &grid, 1.0, None); }
            let axis = b(0x8A8A8A)?;
            rt.DrawLine(windows_numerics::Vector2 { X: area.left, Y: cy }, windows_numerics::Vector2 { X: area.right, Y: cy }, &axis, 1.0, None);
            rt.DrawLine(windows_numerics::Vector2 { X: cx, Y: area.top }, windows_numerics::Vector2 { X: cx, Y: area.bottom }, &axis, 1.0, None);
            let curve = rt.CreateSolidColorBrush(&accent, None)?;
            let mut last: Option<windows_numerics::Vector2> = None;
            let mut px = area.left;
            while px <= area.right {
                let x = ((px - cx) / unit) as f64;
                last = match eval(&t.graph, x).filter(|v| v.is_finite()) {
                    Some(v) => {
                        let pt = windows_numerics::Vector2 { X: px, Y: cy - v as f32 * unit };
                        if let Some(l) = last.filter(|l| (l.Y - pt.Y).abs() < (area.bottom - area.top)) { rt.DrawLine(l, pt, &curve, 2.0, None); }
                        Some(pt)
                    }
                    None => None,
                };
                px += 1.0;
            }
            rt.PopAxisAlignedClip();
            return Ok(());
        }
        _ => {
            let names = Tools::unit_names(tool);
            let vals = [t.input.clone(), t.result(tool)];
            for k in 0..2 {
                let y = 106.0 + k as f32 * 110.0;
                text(&vals[k], &font(40.0, sb, lead)?, rect(16.0, y, w - 16.0, y + 60.0), &white);
                let r = extra[k];
                if hover == Some(100 + k) {
                    rt.FillRoundedRectangle(&rrect(r, 4.0), &b(0x2D2D2D)?);
                }
                text(&format!("{}  \u{02C5}", names[t.units[k].min(names.len() - 1)]), &font(14.0, n, lead)?, rect(r.left + 8.0, r.top, r.right, r.bottom), &soft);
            }
        }
    }
    // keypad (the date page has none: type the dates, or Tab between them)
    if tool != 2 {
        let (keys, _) = keypad(tool);
        for (i, (label, k)) in keys.iter().enumerate() {
            if *k == ' ' { continue; }
            let r = key_rect(tool, i, w, h);
            let digit = k.is_ascii_hexdigit() && !k.is_ascii_uppercase() || *k == '.';
            let off = disabled(tool, t.prog.base, *k);
            let fill = if *k == '=' { 0 } else if hover == Some(i) && !off { 0x3C3C3C } else if digit { 0x3B3B3B } else { 0x323232 };
            if *k == '=' {
                rt.FillRoundedRectangle(&rrect(r, 4.0), &rt.CreateSolidColorBrush(&accent, None)?);
            } else {
                rt.FillRoundedRectangle(&rrect(r, 4.0), &b(fill)?);
            }
            text(label, &font(if label.len() > 2 { 14.0 } else { 18.0 }, n, mid)?, r, &b(if *k == '=' { 0x000000 } else if off { 0x5A5A5A } else { 0xFFFFFF })?);
        }
    } else {
        text("Type the dates with the keyboard; Tab moves between From and To.", &font(13.0, n, lead)?, rect(16.0, 360.0, w - 16.0, 384.0), &soft);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn programmer() {
        let mut p = Prog::default();
        for k in "12+30=".chars() { p.key(k); }
        assert_eq!(p.value, 42);
        assert_eq!(in_base(42, 16), "2A");
        assert_eq!(in_base(5, 2), "0101");
        assert_eq!(in_base(-1, 16), "FFFFFFFFFFFFFFFF");
        p.base = 16;
        p.key('X');
        for k in "ff&f=".chars() { p.key(k); }
        assert_eq!(p.value, 15);
        p.key('~');
        assert_eq!(p.value, -16);
        p.key('X'); p.base = 2;
        p.key('2'); // not a binary digit
        assert_eq!(p.value, 0);
        for k in "1<11=".chars() { p.key(k); } // 1 << 3
        assert_eq!(p.value, 8);
    }
    #[test]
    fn dates() {
        assert_eq!(days(1970, 1, 1), 0);
        assert_eq!(days(2000, 3, 1) - days(2000, 2, 28), 2); // leap year
        assert_eq!(date_diff((2025, 1, 31), (2026, 3, 1)), ("1 year, 1 month, 1 day".into(), 394));
        assert_eq!(date_diff((2026, 11, 13), (2026, 11, 13)).0, "Same dates");
        assert_eq!(parse_date("2026-02-29"), None);
        assert_eq!(parse_date("2028-02-29"), Some((2028, 2, 29)));
    }
    #[test]
    fn graphing_formulas() {
        assert_eq!(eval("x^2 - 3", 2.0), Some(1.0));
        assert_eq!(eval("2x+1", 3.0), Some(7.0));
        assert_eq!(eval("3(x+1)", 1.0), Some(6.0));
        assert_eq!(eval("-x^2", 3.0), Some(-9.0));
        assert!((eval("sin(pi/2)", 0.0).unwrap() - 1.0).abs() < 1e-12);
        assert_eq!(eval("sqrt 16", 0.0), Some(4.0));
        assert_eq!(eval("2+", 0.0), None);
        assert_eq!(eval("(1", 0.0), None);
    }

    #[test]
    fn currency_feed() {
        let xml = "<Cube time='2026-11-18'><Cube currency='USD' rate='1.25'/><Cube currency='JPY' rate='160.0'/></Cube>";
        let v = parse_rates(xml);
        assert_eq!(v.len(), 3);
        assert_eq!(v[1], ("USD".to_string(), 0.8));
    }

    #[test]
    fn converters() {
        assert_eq!(tidy(convert_length(1.0, 7, 3)), "1.609344"); // a mile in km
        assert_eq!(tidy(convert_length(12.0, 4, 5)), "1"); // 12 in = 1 ft
        assert_eq!(tidy(convert_temperature(100.0, 0, 1)), "212");
        assert_eq!(tidy(convert_temperature(0.0, 0, 2)), "273.15");
        let mut t2 = Tools { input: "1".into(), units: [5, 2], ..Default::default() };
        assert_eq!(t2.result(6), "0.453592"); // a pound in kilograms
        t2.units = [6, 4];
        assert_eq!(t2.result(12), "1000"); // a gigabyte in megabytes
        t2.units = [1, 0];
        assert_eq!(t2.result(14), "57.29577951"); // a radian in degrees
        let mut t = Tools::default();
        t.key(3, 'X');
        for k in "2.5".chars() { t.key(3, k); }
        assert_eq!(t.input, "2.5");
        t.key(3, 'n');
        assert_eq!(t.input, "-2.5");
    }
}
