//! Maths in replies: `$...$` / `$$...$$` / `\(...\)` / `\[...\]` LaTeX turned into readable Unicode
//! text (fractions as a/b, powers as superscripts, Greek letters, operators).
//! ponytail: a text converter, not a typesetter - stacked fractions, matrices and big operators
//! with limits read as one line; a real math layout engine if that ever matters.

/// Replace every maths span in `s` with its Unicode reading. Code spans and fences are left alone.
/// A single `$` only counts as maths when the span has a backslash, ^ or _ (so "$5 and $10" stays).
pub fn math_text(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut in_fence = false;
    for (n, line) in s.split_inclusive('\n').enumerate() {
        let _ = n;
        if line.trim_start().starts_with("```") {
            in_fence = !in_fence;
        }
        if in_fence || line.trim_start().starts_with("```") {
            out.push_str(line);
            continue;
        }
        out.push_str(&line_math(line));
    }
    // display maths spanning lines ($$ on its own lines)
    if out.contains("$$") {
        out = spans(&out, "$$", "$$", true);
    }
    out
}

fn line_math(line: &str) -> String {
    let mut l = line.to_string();
    for (a, b) in [("$$", "$$"), ("\\[", "\\]"), ("\\(", "\\)")] {
        if l.contains(a) {
            l = spans(&l, a, b, true);
        }
    }
    if l.contains('$') {
        l = spans(&l, "$", "$", false);
    }
    l
}

/// Convert each `open ... close` span outside inline code.
fn spans(s: &str, open: &str, close: &str, always: bool) -> String {
    let mut out = String::new();
    let mut rest = s;
    loop {
        // skip `inline code`
        let next = rest.find(open);
        let tick = rest.find('`');
        match (next, tick) {
            (Some(i), Some(t)) if t < i => {
                let after = &rest[t + 1..];
                match after.find('`') {
                    Some(e) => {
                        out.push_str(&rest[..t + e + 2]);
                        rest = &rest[t + e + 2..];
                        continue;
                    }
                    None => {
                        out.push_str(rest);
                        return out;
                    }
                }
            }
            (Some(i), _) => {
                let body_start = i + open.len();
                match rest[body_start..].find(close) {
                    Some(e) if e > 0 => {
                        let body = &rest[body_start..body_start + e];
                        if always || body.contains(['\\', '^', '_']) && !body.starts_with(' ') {
                            out.push_str(&rest[..i]);
                            out.push_str(tex(body.trim()).trim());
                        } else {
                            out.push_str(&rest[..body_start + e + close.len()]);
                        }
                        rest = &rest[body_start + e + close.len()..];
                    }
                    _ => {
                        out.push_str(rest);
                        return out;
                    }
                }
            }
            _ => {
                out.push_str(rest);
                return out;
            }
        }
    }
}

const SUP: [(char, char); 17] = [('0', '⁰'), ('1', '¹'), ('2', '²'), ('3', '³'), ('4', '⁴'), ('5', '⁵'), ('6', '⁶'), ('7', '⁷'), ('8', '⁸'), ('9', '⁹'), ('+', '⁺'), ('-', '⁻'), ('=', '⁼'), ('(', '⁽'), (')', '⁾'), ('n', 'ⁿ'), ('i', 'ⁱ')];
const SUB: [(char, char); 15] = [('0', '₀'), ('1', '₁'), ('2', '₂'), ('3', '₃'), ('4', '₄'), ('5', '₅'), ('6', '₆'), ('7', '₇'), ('8', '₈'), ('9', '₉'), ('+', '₊'), ('-', '₋'), ('=', '₌'), ('(', '₍'), (')', '₎')];

fn script(s: &str, table: &[(char, char)], mark: char) -> String {
    let mapped: Option<String> = s.chars().map(|c| table.iter().find(|t| t.0 == c).map(|t| t.1)).collect();
    match mapped {
        Some(m) => m,
        None if s.chars().count() == 1 => format!("{mark}{s}"),
        None => format!("{mark}({s})"),
    }
}

const SYMBOLS: &[(&str, &str)] = &[
    ("times", "×"), ("cdot", "·"), ("div", "÷"), ("pm", "±"), ("mp", "∓"), ("le", "≤"), ("leq", "≤"), ("ge", "≥"), ("geq", "≥"),
    ("ne", "≠"), ("neq", "≠"), ("approx", "≈"), ("equiv", "≡"), ("sim", "∼"), ("propto", "∝"), ("infty", "∞"), ("to", "→"),
    ("rightarrow", "→"), ("leftarrow", "←"), ("Rightarrow", "⇒"), ("implies", "⇒"), ("Leftrightarrow", "⇔"), ("iff", "⇔"),
    ("in", "∈"), ("notin", "∉"), ("subset", "⊂"), ("subseteq", "⊆"), ("cup", "∪"), ("cap", "∩"), ("forall", "∀"), ("exists", "∃"),
    ("partial", "∂"), ("nabla", "∇"), ("sum", "∑"), ("prod", "∏"), ("int", "∫"), ("oint", "∮"), ("degree", "°"), ("circ", "°"),
    ("ldots", "…"), ("cdots", "⋯"), ("dots", "…"), ("angle", "∠"), ("perp", "⊥"), ("parallel", "∥"), ("therefore", "∴"),
    ("alpha", "α"), ("beta", "β"), ("gamma", "γ"), ("delta", "δ"), ("epsilon", "ε"), ("varepsilon", "ε"), ("zeta", "ζ"), ("eta", "η"),
    ("theta", "θ"), ("iota", "ι"), ("kappa", "κ"), ("lambda", "λ"), ("mu", "μ"), ("nu", "ν"), ("xi", "ξ"), ("pi", "π"), ("rho", "ρ"),
    ("sigma", "σ"), ("tau", "τ"), ("phi", "φ"), ("varphi", "φ"), ("chi", "χ"), ("psi", "ψ"), ("omega", "ω"),
    ("Gamma", "Γ"), ("Delta", "Δ"), ("Theta", "Θ"), ("Lambda", "Λ"), ("Pi", "Π"), ("Sigma", "Σ"), ("Phi", "Φ"), ("Psi", "Ψ"), ("Omega", "Ω"),
    ("quad", "  "), ("qquad", "    "), ("left", ""), ("right", ""), ("displaystyle", ""), ("limits", ""), ("big", ""), ("Big", ""),
    ("sin", "sin"), ("cos", "cos"), ("tan", "tan"), ("log", "log"), ("ln", "ln"), ("exp", "exp"), ("lim", "lim"), ("max", "max"), ("min", "min"),
];

/// Read one braced group (or a single token) from the front of `s`: (group, rest).
fn group(s: &str) -> (String, &str) {
    let s = s.trim_start();
    if let Some(body) = s.strip_prefix('{') {
        let mut depth = 1;
        for (i, c) in body.char_indices() {
            match c {
                '{' => depth += 1,
                '}' => {
                    depth -= 1;
                    if depth == 0 {
                        return (body[..i].to_string(), &body[i + 1..]);
                    }
                }
                _ => {}
            }
        }
        return (body.to_string(), "");
    }
    if let Some(cmd) = s.strip_prefix('\\') {
        let n = cmd.chars().take_while(|c| c.is_ascii_alphabetic()).map(char::len_utf8).sum::<usize>().max(1);
        return (s[..n + 1].to_string(), &s[n + 1..]);
    }
    match s.chars().next() {
        Some(c) => (c.to_string(), &s[c.len_utf8()..]),
        None => (String::new(), ""),
    }
}

/// A fraction part: bare when it is one simple term, else in brackets.
fn part(s: &str) -> String {
    let t = tex(s);
    if t.chars().all(|c| c.is_alphanumeric() || "²³⁴·.,′'".contains(c)) || (t.starts_with('(') && t.ends_with(')')) { t } else { format!("({t})") }
}

/// LaTeX maths body -> Unicode text.
pub fn tex(s: &str) -> String {
    let mut out = String::new();
    let mut rest = s;
    while let Some(c) = rest.chars().next() {
        match c {
            '\\' => {
                let cmd: String = rest[1..].chars().take_while(|c| c.is_ascii_alphabetic()).collect();
                if cmd.is_empty() {
                    // \, \; \! \  \{ \} \\
                    let next = rest[1..].chars().next().unwrap_or(' ');
                    match next {
                        '{' | '}' | '%' | '$' | '#' | '&' | '_' => out.push(next),
                        '\\' => out.push_str("; "),
                        '!' => {}
                        _ => out.push(' '),
                    }
                    rest = &rest[1 + next.len_utf8().min(rest.len() - 1)..];
                    continue;
                }
                rest = &rest[1 + cmd.len()..];
                match cmd.as_str() {
                    "frac" | "dfrac" | "tfrac" => {
                        let (a, r) = group(rest);
                        let (b, r) = group(r);
                        out.push_str(&format!("{}/{}", part(&a), part(&b)));
                        rest = r;
                    }
                    "sqrt" => {
                        let (a, r) = group(rest);
                        let t = tex(&a);
                        out.push_str(&if t.chars().count() == 1 { format!("√{t}") } else { format!("√({t})") });
                        rest = r;
                    }
                    "text" | "mathrm" | "mathbf" | "mathit" | "operatorname" | "textbf" | "boldsymbol" | "mathbb" | "mathcal" | "vec" | "hat" | "bar" | "overline" => {
                        let (a, r) = group(rest);
                        out.push_str(&if cmd.starts_with("text") { a } else { tex(&a) });
                        rest = r;
                    }
                    other => match SYMBOLS.iter().find(|x| x.0 == other) {
                        Some((_, u)) => {
                            out.push_str(u);
                            // keep a space after spelled-out function names: \sin x
                            if u.chars().all(|c| c.is_ascii_alphabetic()) && !u.is_empty() && rest.starts_with(' ') {
                                out.push(' ');
                            }
                        }
                        None => out.push_str(other),
                    },
                }
            }
            '^' | '_' => {
                let (a, r) = group(&rest[1..]);
                let t = tex(&a);
                out.push_str(&if c == '^' { script(&t, &SUP, '^') } else { script(&t, &SUB, '_') });
                rest = r;
            }
            '{' | '}' => rest = &rest[1..],
            '&' => rest = &rest[1..],
            _ => {
                out.push(c);
                rest = &rest[c.len_utf8()..];
            }
        }
    }
    // tidy doubled spaces
    let mut tidy = String::with_capacity(out.len());
    for ch in out.chars() {
        if !(ch == ' ' && tidy.ends_with("  ")) {
            tidy.push(ch);
        }
    }
    tidy
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn reads_maths() {
        assert_eq!(tex(r"\frac{GMm}{R^2}"), "GMm/R²");
        assert_eq!(tex(r"W = \frac{GMm}{R^2} = 63\ \text{N}"), "W = GMm/R² = 63 N");
        assert_eq!(tex(r"R + h = R + \frac{R}{2} = \frac{3R}{2}"), "R + h = R + R/2 = 3R/2");
        assert_eq!(tex(r"\frac{4}{9}\times 63 = 28"), "4/9× 63 = 28");
        assert_eq!(tex(r"\sqrt{x+1} \le \pi r^{n+1}"), "√(x+1) ≤ π rⁿ⁺¹");
        assert_eq!(tex(r"\left(\frac{3R}{2}\right)^2"), "(3R/2)²");
        assert_eq!(tex(r"x_{12} + a^b"), "x₁₂ + a^b");
        assert_eq!(tex(r"\frac{a+b}{c}"), "(a+b)/c");
    }
    #[test]
    fn finds_spans() {
        assert_eq!(math_text("so $$F = \\frac{a}{b}$$ ok"), "so F = a/b ok");
        assert_eq!(math_text("costs $5 and $10 today"), "costs $5 and $10 today");
        assert_eq!(math_text("where $x^2$ grows"), "where x² grows");
        assert_eq!(math_text("keep `$x^2$` code"), "keep `$x^2$` code");
        assert_eq!(math_text("```\n$$a^2$$\n```\n"), "```\n$$a^2$$\n```\n");
        assert_eq!(math_text("a \\(\\alpha\\) b"), "a α b");
        assert_eq!(math_text("$$\n\\frac{1}{2}\n$$\n"), "1/2\n");
    }
}
