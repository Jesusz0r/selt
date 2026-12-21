//! Lightweight LaTeX math to readable Unicode terminal text converter.
//!
//! Converts common display and inline LaTeX math expressions emitted by LLMs
//! (`\[ ... \]`, `$$ ... $$`, `\(...\)`, and strictly guarded `$...$`) into
//! clean terminal-friendly Unicode without external dependencies.

/// Returns `true` when `inner` (the substring inside single `$...$`) looks like
/// a mathematical expression rather than currency prose such as `$5 and $10`.
pub(crate) fn looks_like_inline_dollar_math(inner: &str) -> bool {
    if inner.is_empty() || inner.len() > 240 {
        return false;
    }
    let bytes = inner.as_bytes();
    if bytes[0].is_ascii_whitespace() || bytes[bytes.len() - 1].is_ascii_whitespace() {
        return false;
    }
    if matches!(bytes[bytes.len() - 1], b':' | b';' | b',' | b'(' | b'[') {
        return false;
    }
    // Reject unbalanced parentheses, brackets, or braces (ignoring escaped chars like `\{`),
    // as well as unescaped backticks.
    let mut paren_depth = 0i32;
    let mut bracket_depth = 0i32;
    let mut brace_depth = 0i32;
    let mut chars = inner.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            let _ = chars.next();
            continue;
        }
        match c {
            '`' => return false,
            '(' => paren_depth += 1,
            ')' => {
                paren_depth -= 1;
                if paren_depth < 0 {
                    return false;
                }
            }
            '[' => bracket_depth += 1,
            ']' => {
                bracket_depth -= 1;
                if bracket_depth < 0 {
                    return false;
                }
            }
            '{' => brace_depth += 1,
            '}' => {
                brace_depth -= 1;
                if brace_depth < 0 {
                    return false;
                }
            }
            _ => {}
        }
    }
    if paren_depth != 0 || bracket_depth != 0 || brace_depth != 0 {
        return false;
    }
    // Reject obvious currency ranges/phrases like "5 to 10" or "4.15 USD".
    let starts_digit = bytes[0].is_ascii_digit();
    if starts_digit
        && inner.contains(' ')
        && !inner.chars().any(|c| {
            matches!(
                c,
                '\\' | '=' | '^' | '+' | '<' | '>' | '×' | '÷' | '±' | '≈' | '≠' | '≤' | '≥'
            )
        })
    {
        return false;
    }
    // Reject trailing slash (e.g., `$MY_DIR/$OTHER`) before checking `_` or math operators.
    if inner.ends_with('/') {
        return false;
    }
    // Strong math signals: LaTeX command, superscript, subscript, relation, or operator.
    if inner.chars().any(|c| {
        matches!(
            c,
            '\\' | '^' | '_' | '=' | '<' | '>' | '+' | '×' | '÷' | '±' | '≈' | '≠' | '≤' | '≥'
        )
    }) {
        return true;
    }
    // Simple arithmetic with `/` or `*` (e.g., `$a/b$`, `$2*x$`), not paths with trailing/leading slash.
    if (inner.contains('*') || inner.contains('/'))
        && !inner.starts_with('/')
        && !inner.ends_with('/')
    {
        return !inner.contains(" and ") && !inner.contains(" or ") && !inner.contains(" to ");
    }
    // Single ASCII variable like `$x$` or `$n$`.
    inner.len() == 1 && bytes[0].is_ascii_alphabetic()
}

const MAX_MATH_DEPTH: usize = 32;

/// Convert a LaTeX math body (outer delimiters already stripped) into clean,
/// readable Unicode text. Multi-line output uses `\n`.
pub(crate) fn format_latex_math(raw: &str) -> String {
    let chars: Vec<char> = raw.chars().collect();
    let rendered = format_slice(&chars, 0);
    normalize_math_lines(&rendered)
}

fn format_slice(chars: &[char], depth: usize) -> String {
    if depth >= MAX_MATH_DEPTH {
        return chars.iter().collect();
    }
    let mut parser = MathParser { chars, i: 0, depth };
    parser.parse_until(None)
}

struct MathParser<'a> {
    chars: &'a [char],
    i: usize,
    depth: usize,
}

impl<'a> MathParser<'a> {
    fn peek(&self) -> Option<char> {
        self.chars.get(self.i).copied()
    }

    fn next(&mut self) -> Option<char> {
        let ch = self.peek()?;
        self.i += 1;
        Some(ch)
    }

    fn skip_spaces(&mut self) {
        while matches!(self.peek(), Some(c) if c == ' ' || c == '\t') {
            self.i += 1;
        }
    }

    fn parse_until(&mut self, stop: Option<char>) -> String {
        let mut out = String::new();
        while let Some(ch) = self.peek() {
            if Some(ch) == stop {
                self.i += 1;
                break;
            }
            match ch {
                '\\' => {
                    self.i += 1;
                    self.parse_command(&mut out);
                }
                '{' => {
                    self.i += 1;
                    if self.depth >= MAX_MATH_DEPTH {
                        out.push('{');
                    } else {
                        self.depth += 1;
                        let inner = self.parse_until(Some('}'));
                        self.depth -= 1;
                        out.push_str(&inner);
                    }
                }
                '}' => {
                    self.i += 1;
                }
                '^' => {
                    self.i += 1;
                    let arg = self.read_arg_slice();
                    let formatted = format_slice(arg, self.depth + 1).replace('\n', " ");
                    out.push_str(&format_superscript(&formatted));
                }
                '_' => {
                    self.i += 1;
                    let arg = self.read_arg_slice();
                    let formatted = format_slice(arg, self.depth + 1).replace('\n', " ");
                    out.push_str(&format_subscript(&formatted));
                }
                '&' => {
                    self.i += 1;
                    push_single_space(&mut out);
                }
                '~' => {
                    self.i += 1;
                    push_single_space(&mut out);
                }
                '\n' => {
                    self.i += 1;
                    out.push('\n');
                }
                '\r' => {
                    self.i += 1;
                }
                c => {
                    self.i += 1;
                    out.push(c);
                }
            }
        }
        out
    }

    fn parse_command(&mut self, out: &mut String) {
        let Some(first) = self.peek() else {
            return;
        };
        if !first.is_ascii_alphabetic() {
            self.i += 1;
            match first {
                '\\' => {
                    // Optional vertical spacing `\\[4pt]`
                    self.skip_spaces();
                    if self.peek() == Some('[') {
                        let _ = self.read_bracket_slice();
                    }
                    out.push('\n');
                }
                ' ' | ',' | ';' | ':' => push_single_space(out),
                '!' => {}
                '|' => out.push('‖'),
                '$' | '%' | '_' | '&' | '#' | '{' | '}' => out.push(first),
                other => out.push(other),
            }
            return;
        }

        let start = self.i;
        while matches!(self.peek(), Some(c) if c.is_ascii_alphabetic()) {
            self.i += 1;
        }
        let cmd: String = self.chars[start..self.i].iter().collect();

        match cmd.as_str() {
            "quad" | "qquad" => push_single_space(out),
            "displaystyle" | "textstyle" | "scriptstyle" | "scriptscriptstyle" | "limits"
            | "nolimits" | "notag" | "nonumber" => {}
            "begin" | "end" => {
                let _env = self.read_arg_slice();
                push_newline_if_needed(out);
            }
            "left" | "right" | "middle" | "big" | "Big" | "bigg" | "Bigg" | "bigl" | "bigr"
            | "Bigl" | "Bigr" | "biggl" | "biggr" | "Biggl" | "Biggr" => {
                self.skip_spaces();
                if self.peek() == Some('.') {
                    self.i += 1;
                }
            }
            "frac" | "dfrac" | "tfrac" | "cfrac" => {
                let num_raw = self.read_arg_slice();
                let den_raw = self.read_arg_slice();
                let num = format_slice(num_raw, self.depth + 1).replace('\n', " ");
                let den = format_slice(den_raw, self.depth + 1).replace('\n', " ");
                let num = num.trim();
                let den = den.trim();
                if is_tiny_atom(num) && is_tiny_atom(den) {
                    out.push_str(&format!("{num}/{den}"));
                } else {
                    let n = wrap_if_compound(num);
                    let d = wrap_if_compound(den);
                    out.push_str(&format!("{n} / {d}"));
                }
            }
            "sqrt" => {
                self.skip_spaces();
                let index = if self.peek() == Some('[') {
                    Some(
                        format_slice(self.read_bracket_slice(), self.depth + 1)
                            .replace('\n', " ")
                            .trim()
                            .to_string(),
                    )
                } else {
                    None
                };
                let body = format_slice(self.read_arg_slice(), self.depth + 1).replace('\n', " ");
                let body = body.trim();
                if let Some(idx) = index {
                    if let Some(sup) = try_to_superscript(&idx) {
                        out.push_str(&sup);
                    } else {
                        out.push_str(&idx);
                    }
                    out.push_str(&format!("√({body})"));
                } else if is_tiny_atom(body) {
                    out.push_str(&format!("√{body}"));
                } else {
                    out.push_str(&format!("√({body})"));
                }
            }
            "text" | "textrm" | "textbf" | "textit" | "textsf" | "texttt" | "mbox" | "hbox" => {
                let inner = self.read_arg_slice();
                out.push_str(&unescape_text_arg_slice(inner));
            }
            "mathrm" | "mathbf" | "mathit" | "mathsf" | "mathtt" | "mathcal" | "mathbb"
            | "mathfrak" | "operatorname" => {
                let inner = self.read_arg_slice();
                out.push_str(
                    format_slice(inner, self.depth + 1)
                        .replace('\n', " ")
                        .trim(),
                );
            }
            "boxed" => {
                let inner = format_slice(self.read_arg_slice(), self.depth + 1).replace('\n', " ");
                out.push_str(&format!("[{}]", inner.trim()));
            }
            _ => {
                if let Some(sym) = latex_symbol(&cmd) {
                    out.push_str(sym);
                } else if is_named_function(&cmd) {
                    out.push_str(&cmd);
                } else {
                    // Fallback: emit readable name without leading backslash.
                    out.push_str(&cmd);
                }
            }
        }
    }

    fn read_arg_slice(&mut self) -> &'a [char] {
        self.skip_spaces();
        let Some(ch) = self.peek() else {
            return &[];
        };
        if ch == '{' {
            self.i += 1;
            let start = self.i;
            let mut end = self.chars.len();
            let mut depth = 1usize;
            while let Some(c) = self.next() {
                if c == '\\' {
                    let _ = self.next();
                    continue;
                }
                if c == '{' {
                    depth += 1;
                } else if c == '}' {
                    depth -= 1;
                    if depth == 0 {
                        end = self.i - 1;
                        break;
                    }
                }
            }
            return &self.chars[start..end];
        }
        if ch == '\\' {
            let start = self.i;
            self.i += 1;
            if let Some(next_c) = self.peek() {
                if next_c.is_ascii_alphabetic() {
                    while matches!(self.peek(), Some(c) if c.is_ascii_alphabetic()) {
                        self.i += 1;
                    }
                } else {
                    self.i += 1;
                }
            }
            return &self.chars[start..self.i];
        }
        let start = self.i;
        self.i += 1;
        &self.chars[start..self.i]
    }

    fn read_bracket_slice(&mut self) -> &'a [char] {
        if self.peek() != Some('[') {
            return &[];
        }
        self.i += 1;
        let start = self.i;
        let mut end = self.chars.len();
        let mut depth = 1usize;
        while let Some(c) = self.next() {
            if c == '[' {
                depth += 1;
            } else if c == ']' {
                depth -= 1;
                if depth == 0 {
                    end = self.i - 1;
                    break;
                }
            }
        }
        &self.chars[start..end]
    }
}

fn push_single_space(out: &mut String) {
    if !out.ends_with(' ') && !out.ends_with('\n') && !out.is_empty() {
        out.push(' ');
    }
}

fn push_newline_if_needed(out: &mut String) {
    if !out.is_empty() && !out.ends_with('\n') {
        out.push('\n');
    }
}

fn unescape_text_arg_slice(raw: &[char]) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut i = 0usize;
    while i < raw.len() {
        let c = raw[i];
        if c == '\\'
            && let Some(&next) = raw.get(i + 1)
            && matches!(next, '$' | '%' | '_' | '&' | '#' | '{' | '}' | ' ')
        {
            out.push(next);
            i += 2;
            continue;
        }
        out.push(c);
        i += 1;
    }
    out
}

fn is_tiny_atom(s: &str) -> bool {
    let len = s.chars().count();
    (1..=2).contains(&len) && s.chars().all(|c| c.is_alphanumeric() || c == '.')
}

fn wrap_if_compound(s: &str) -> String {
    let trimmed = s.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let mut depth = 0usize;
    let mut compound = false;
    for (idx, c) in trimmed.chars().enumerate() {
        match c {
            '(' | '[' => depth += 1,
            ')' | ']' => depth = depth.saturating_sub(1),
            ' ' | '+' | '=' | '/' | '±' | '∓' | '×' | '·' | '÷' if depth == 0 => {
                compound = true;
                break;
            }
            '-' | '−' if depth == 0 && idx > 0 => {
                compound = true;
                break;
            }
            _ => {}
        }
    }
    if compound {
        format!("({trimmed})")
    } else {
        trimmed.to_string()
    }
}

fn try_to_superscript(s: &str) -> Option<String> {
    if s.is_empty() {
        return None;
    }
    let mut out = String::with_capacity(s.len() * 3);
    for c in s.chars() {
        let mapped = match c {
            '0' => '⁰',
            '1' => '¹',
            '2' => '²',
            '3' => '³',
            '4' => '⁴',
            '5' => '⁵',
            '6' => '⁶',
            '7' => '⁷',
            '8' => '⁸',
            '9' => '⁹',
            '+' => '⁺',
            '-' | '−' => '⁻',
            '=' => '⁼',
            '(' => '⁽',
            ')' => '⁾',
            'n' => 'ⁿ',
            'i' => 'ⁱ',
            _ => return None,
        };
        out.push(mapped);
    }
    Some(out)
}

fn format_superscript(s: &str) -> String {
    let trimmed = s.trim();
    if trimmed.is_empty() {
        return "^".to_string();
    }
    if let Some(sup) = try_to_superscript(trimmed) {
        sup
    } else if trimmed.chars().count() == 1 {
        format!("^{trimmed}")
    } else {
        format!("^({trimmed})")
    }
}

fn try_to_subscript(s: &str) -> Option<String> {
    if s.is_empty() {
        return None;
    }
    let mut out = String::with_capacity(s.len() * 3);
    for c in s.chars() {
        let mapped = match c {
            '0' => '₀',
            '1' => '₁',
            '2' => '₂',
            '3' => '₃',
            '4' => '₄',
            '5' => '₅',
            '6' => '₆',
            '7' => '₇',
            '8' => '₈',
            '9' => '₉',
            '+' => '₊',
            '-' | '−' => '₋',
            '=' => '₌',
            '(' => '₍',
            ')' => '₎',
            'a' => 'ₐ',
            'e' => 'ₑ',
            'h' => 'ₕ',
            'i' => 'ᵢ',
            'k' => 'ₖ',
            'l' => 'ₗ',
            'm' => 'ₘ',
            'n' => 'ₙ',
            'o' => 'ₒ',
            'p' => 'ₚ',
            'r' => 'ᵣ',
            's' => 'ₛ',
            't' => 'ₜ',
            'u' => 'ᵤ',
            'v' => 'ᵥ',
            'x' => 'ₓ',
            _ => return None,
        };
        out.push(mapped);
    }
    Some(out)
}

fn format_subscript(s: &str) -> String {
    let trimmed = s.trim();
    if trimmed.is_empty() {
        return "_".to_string();
    }
    if let Some(sub) = try_to_subscript(trimmed) {
        sub
    } else if trimmed.chars().count() == 1 {
        format!("_{trimmed}")
    } else {
        format!("_({trimmed})")
    }
}

fn is_named_function(cmd: &str) -> bool {
    matches!(
        cmd,
        "sin"
            | "cos"
            | "tan"
            | "cot"
            | "sec"
            | "csc"
            | "arcsin"
            | "arccos"
            | "arctan"
            | "sinh"
            | "cosh"
            | "tanh"
            | "log"
            | "ln"
            | "exp"
            | "lim"
            | "min"
            | "max"
            | "sup"
            | "inf"
            | "arg"
            | "det"
            | "dim"
            | "gcd"
            | "mod"
            | "bmod"
            | "pmod"
            | "Pr"
    )
}

fn latex_symbol(cmd: &str) -> Option<&'static str> {
    Some(match cmd {
        // Operators & relations
        "times" => "×",
        "cdot" => "·",
        "cdots" => "⋯",
        "ldots" | "dots" => "…",
        "div" => "÷",
        "pm" => "±",
        "mp" => "∓",
        "approx" => "≈",
        "neq" | "ne" => "≠",
        "leq" | "le" => "≤",
        "geq" | "ge" => "≥",
        "equiv" => "≡",
        "sim" => "∼",
        "simeq" => "≃",
        "cong" => "≅",
        "propto" => "∝",
        "ll" => "≪",
        "gg" => "≫",
        "star" => "⋆",
        "ast" => "∗",
        "circ" => "∘",
        "bullet" => "•",
        "oplus" => "⊕",
        "otimes" => "⊗",
        // Arrows
        "to" | "rightarrow" => "→",
        "leftarrow" => "←",
        "leftrightarrow" => "↔",
        "Rightarrow" | "implies" => "⇒",
        "Leftarrow" => "⇐",
        "Leftrightarrow" | "iff" => "⇔",
        "mapsto" => "↦",
        "uparrow" => "↑",
        "downarrow" => "↓",
        // Calculus, sets, logic
        "infty" => "∞",
        "sum" => "∑",
        "prod" => "∏",
        "int" => "∫",
        "iint" => "∬",
        "oint" => "∮",
        "partial" => "∂",
        "nabla" => "∇",
        "in" => "∈",
        "notin" => "∉",
        "ni" => "∋",
        "subset" => "⊂",
        "subseteq" => "⊆",
        "supset" => "⊃",
        "supseteq" => "⊇",
        "cup" => "∪",
        "cap" => "∩",
        "setminus" => "∖",
        "emptyset" | "varnothing" => "∅",
        "forall" => "∀",
        "exists" => "∃",
        "neg" | "lnot" => "¬",
        "land" | "wedge" => "∧",
        "lor" | "vee" => "∨",
        "therefore" => "∴",
        "because" => "∵",
        "angle" => "∠",
        "perp" => "⊥",
        "parallel" => "∥",
        "degree" => "°",
        "prime" => "′",
        "lfloor" => "⌊",
        "rfloor" => "⌋",
        "lceil" => "⌈",
        "rceil" => "⌉",
        "langle" => "⟨",
        "rangle" => "⟩",
        "lvert" | "rvert" | "vert" => "|",
        "lVert" | "rVert" | "Vert" => "‖",
        "mid" => " | ",
        "backslash" => "\\",
        // Greek lowercase
        "alpha" => "α",
        "beta" => "β",
        "gamma" => "γ",
        "delta" => "δ",
        "epsilon" | "varepsilon" => "ε",
        "zeta" => "ζ",
        "eta" => "η",
        "theta" | "vartheta" => "θ",
        "iota" => "ι",
        "kappa" => "κ",
        "lambda" => "λ",
        "mu" => "μ",
        "nu" => "ν",
        "xi" => "ξ",
        "pi" | "varpi" => "π",
        "rho" | "varrho" => "ρ",
        "sigma" | "varsigma" => "σ",
        "tau" => "τ",
        "upsilon" => "υ",
        "phi" | "varphi" => "φ",
        "chi" => "χ",
        "psi" => "ψ",
        "omega" => "ω",
        // Greek uppercase
        "Gamma" => "Γ",
        "Delta" => "Δ",
        "Theta" => "Θ",
        "Lambda" => "Λ",
        "Xi" => "Ξ",
        "Pi" => "Π",
        "Sigma" => "Σ",
        "Phi" => "Φ",
        "Psi" => "Ψ",
        "Omega" => "Ω",
        _ => return None,
    })
}

fn normalize_math_lines(raw: &str) -> String {
    let mut lines: Vec<String> = raw
        .split('\n')
        .map(|line| {
            let mut out = String::with_capacity(line.len());
            let mut prev_space = false;
            for c in line.trim().chars() {
                if c == ' ' || c == '\t' {
                    if !prev_space {
                        out.push(' ');
                        prev_space = true;
                    }
                } else {
                    out.push(c);
                    prev_space = false;
                }
            }
            out
        })
        .collect();
    while lines.first().is_some_and(String::is_empty) {
        lines.remove(0);
    }
    while lines.last().is_some_and(String::is_empty) {
        lines.pop();
    }
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_common_latex_math_into_clean_unicode() {
        assert_eq!(
            format_latex_math("  4.15 \\times 0.0185 = 0.0768\\ USD  "),
            "4.15 × 0.0185 = 0.0768 USD"
        );
        assert_eq!(
            format_latex_math(r"x^2 + y^2 = r^2,\quad 10^{-6}"),
            "x² + y² = r², 10⁻⁶"
        );
        assert_eq!(
            format_latex_math(r"\frac{a + b}{2} = \sqrt{x}"),
            "(a + b) / 2 = √x"
        );
        assert_eq!(
            format_latex_math(r"\frac{1}{2} + \sqrt[3]{27}"),
            "1/2 + ³√(27)"
        );
        assert_eq!(
            format_latex_math(r"a_1 \approx 3.14\ \text{m/s} \implies \Delta t \leq 5\%"),
            "a₁ ≈ 3.14 m/s ⇒ Δ t ≤ 5%"
        );
        assert_eq!(
            format_latex_math(r"\begin{aligned} x &= 1 + 2 \\ &= 3 \end{aligned}"),
            "x = 1 + 2\n= 3"
        );
    }

    #[test]
    fn guards_inline_dollar_math_against_currency_prose() {
        assert!(looks_like_inline_dollar_math(r"4.15 \times 0.0185"));
        assert!(looks_like_inline_dollar_math("x^2 + 1"));
        assert!(looks_like_inline_dollar_math("a + b"));
        assert!(looks_like_inline_dollar_math("x"));

        assert!(!looks_like_inline_dollar_math("5 and "));
        assert!(!looks_like_inline_dollar_math("100"));
        assert!(!looks_like_inline_dollar_math("4.15 USD"));
        assert!(!looks_like_inline_dollar_math(""));
        // Reject unbalanced parens/brackets and trailing punctuation.
        assert!(!looks_like_inline_dollar_math("x + (y"));
        assert!(!looks_like_inline_dollar_math("x + y)"));
        assert!(!looks_like_inline_dollar_math("a[0 + 1"));
        assert!(!looks_like_inline_dollar_math("x = 1:"));
        assert!(!looks_like_inline_dollar_math("x = 1;"));
        assert!(!looks_like_inline_dollar_math("x = 1,"));
        assert!(!looks_like_inline_dollar_math("x = ("));
        assert!(looks_like_inline_dollar_math(
            r"\$4.15 \times 0.0185 = \$0.0768"
        ));
        assert!(looks_like_inline_dollar_math("(a + b) = c"));

        // Reject unbalanced braces, unescaped backticks, and trailing-slash env-var prefixes.
        assert!(!looks_like_inline_dollar_math("x_{1"));
        assert!(!looks_like_inline_dollar_math("x_1}"));
        assert!(looks_like_inline_dollar_math("x_{1}"));
        assert!(looks_like_inline_dollar_math(r"\{x"));
        assert!(!looks_like_inline_dollar_math("x + `y"));
        assert!(!looks_like_inline_dollar_math("MY_DIR/"));

        // Digit-space expressions with arithmetic/comparison operators are math, not currency.
        for expr in [
            "2 + 3",
            "5 < 10",
            "10 > 5",
            "2 × 3",
            "6 ÷ 2",
            "5 ± 0.1",
            "3.14 ≈ 3",
            "1 ≠ 2",
            "1 ≤ 2",
            "2 ≥ 1",
        ] {
            assert!(looks_like_inline_dollar_math(expr), "expected math: {expr}");
        }
    }

    #[test]
    fn formats_compound_fractions_norms_and_incomplete_scripts() {
        // Test `wrap_if_compound` operators without spaces (since spaces alone trigger wrapping).
        assert_eq!(format_latex_math(r"\frac{a\pm{}b}{2}"), "(a±b) / 2");
        assert_eq!(
            format_latex_math(r"\frac{a\mp{}b}{c\times{}d}"),
            "(a∓b) / (c×d)"
        );
        assert_eq!(
            format_latex_math(r"\frac{a\cdot{}b}{c\div{}d}"),
            "(a·b) / (c÷d)"
        );
        assert_eq!(format_latex_math(r"\frac{a−b}{2}"), "(a−b) / 2");
        assert_eq!(format_latex_math(r"\frac{−x}{2}"), "−x / 2");

        assert_eq!(format_latex_math(r"\|x\|"), "‖x‖");
        assert_eq!(
            format_latex_math(r"\lvert x \rvert + \vert y \vert"),
            "| x | + | y |"
        );
        assert_eq!(
            format_latex_math(r"\lVert v \rVert + \Vert w \Vert"),
            "‖ v ‖ + ‖ w ‖"
        );
        assert_eq!(format_latex_math(r"\{x \mid x > 0\}"), "{x | x > 0}");

        assert_eq!(format_latex_math("x^"), "x^");
        assert_eq!(format_latex_math("x^{}"), "x^");
        assert_eq!(format_latex_math("x_"), "x_");
        assert_eq!(format_latex_math("x_{}"), "x_");
    }

    #[test]
    fn deeply_nested_math_terminates_without_overflow() {
        let braces = format!("{}x{}", "{".repeat(500), "}".repeat(500));
        let rendered = format_latex_math(&braces);
        assert!(rendered.contains('x'));

        let mut frac = "x".to_string();
        for _ in 0..200 {
            frac = format!(r"\frac{{1}}{{{frac}}}");
        }
        let frac_rendered = format_latex_math(&frac);
        assert!(frac_rendered.contains("1 /") || frac_rendered.contains("1/"));
        assert_eq!(format_latex_math(r"\frac{a+b}{c}"), "(a+b) / c");
        assert_eq!(format_latex_math(r"\sqrt[3]{8}"), "³√(8)");
    }
}
