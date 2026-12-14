//! Pure text-editing operations used by the editor's keyboard commands.
//! All positions are *char* indices (what egui's cursor uses).

pub fn char_to_byte(s: &str, ci: usize) -> usize {
    s.char_indices().nth(ci).map(|(b, _)| b).unwrap_or(s.len())
}
pub fn byte_to_char(s: &str, bi: usize) -> usize {
    s[..bi.min(s.len())].chars().count()
}

/// Byte range of the full lines covered by the byte range [a, b].
fn line_span(s: &str, a: usize, b: usize) -> (usize, usize) {
    let start = s[..a].rfind('\n').map(|i| i + 1).unwrap_or(0);
    // A selection ending at column 0 of a line doesn't include that line.
    let b = if b > a && s[..b].ends_with('\n') { b - 1 } else { b };
    let end = s[b..].find('\n').map(|i| b + i).unwrap_or(s.len());
    (start, end)
}

/// (line 1-based, column 1-based) of a char index.
#[cfg(test)]
pub fn line_col(s: &str, ci: usize) -> (usize, usize) {
    let mut line = 1;
    let mut col = 1;
    for c in s.chars().take(ci) {
        if c == '\n' {
            line += 1;
            col = 1;
        } else {
            col += 1;
        }
    }
    (line, col)
}

/// Char index of the start of a 1-based line (clamped).
pub fn line_start_char(s: &str, line: usize) -> usize {
    if line <= 1 {
        return 0;
    }
    let mut n = 1;
    for (i, c) in s.chars().enumerate() {
        if c == '\n' {
            n += 1;
            if n == line {
                return i + 1;
            }
        }
    }
    s.chars().count()
}

pub struct Edit {
    pub text: String,
    pub sel: (usize, usize),
}

fn replace_lines(s: &str, a: usize, b: usize, f: impl Fn(&str) -> String) -> (String, usize, usize) {
    let (ls, le) = line_span(s, a, b);
    let block: Vec<String> = s[ls..le].split('\n').map(|l| f(l)).collect();
    let new_block = block.join("\n");
    let out = format!("{}{}{}", &s[..ls], new_block, &s[le..]);
    (out, ls, ls + new_block.len())
}

/// Indent the selected lines (or insert spaces at the cursor when nothing spans lines).
pub fn indent(s: &str, sel: (usize, usize), unit: &str) -> Edit {
    let (a, b) = (char_to_byte(s, sel.0.min(sel.1)), char_to_byte(s, sel.0.max(sel.1)));
    if !s[a..b].contains('\n') {
        let line_start = s[..a].rfind('\n').map(|i| i + 1).unwrap_or(0);
        let col = s[line_start..a].chars().count();
        let ins = if unit == "\t" { "\t".to_string() } else { " ".repeat(unit.len() - col % unit.len()) };
        let text = format!("{}{}{}", &s[..a], ins, &s[b..]);
        let c = sel.0.min(sel.1) + ins.chars().count();
        return Edit { text, sel: (c, c) };
    }
    let (text, ls, le) = replace_lines(s, a, b, |l| if l.is_empty() { String::new() } else { format!("{unit}{l}") });
    Edit { sel: (byte_to_char(&text, ls), byte_to_char(&text, le)), text }
}

pub fn outdent(s: &str, sel: (usize, usize), unit: &str) -> Edit {
    let (a, b) = (char_to_byte(s, sel.0.min(sel.1)), char_to_byte(s, sel.0.max(sel.1)));
    let w = unit.len();
    let (text, ls, le) = replace_lines(s, a, b, |l| {
        if l.starts_with('\t') {
            l[1..].to_string()
        } else {
            let n = l.chars().take(w).take_while(|c| *c == ' ').count();
            l[n..].to_string()
        }
    });
    let single = !s[a..b].contains('\n');
    if single {
        let removed = s.len() - text.len();
        let c = sel.0.min(sel.1).saturating_sub(removed).max(byte_to_char(&text, ls));
        return Edit { text, sel: (c, c) };
    }
    Edit { sel: (byte_to_char(&text, ls), byte_to_char(&text, le)), text }
}

/// Toggle a line comment (or wrap in a block comment when the language has no line comment).
pub fn toggle_comment(s: &str, sel: (usize, usize), line: Option<&str>, block: Option<(&str, &str)>) -> Edit {
    let (a, b) = (char_to_byte(s, sel.0.min(sel.1)), char_to_byte(s, sel.0.max(sel.1)));
    let (ls, le) = line_span(s, a, b);
    let lines: Vec<&str> = s[ls..le].split('\n').collect();
    let new_block = if let Some(tok) = line {
        let all_commented = lines.iter().filter(|l| !l.trim().is_empty()).all(|l| l.trim_start().starts_with(tok));
        let min_indent = lines.iter().filter(|l| !l.trim().is_empty()).map(|l| l.len() - l.trim_start().len()).min().unwrap_or(0);
        lines
            .iter()
            .map(|l| {
                if l.trim().is_empty() {
                    l.to_string()
                } else if all_commented {
                    let i = l.find(tok).unwrap();
                    let rest = &l[i + tok.len()..];
                    format!("{}{}", &l[..i], rest.strip_prefix(' ').unwrap_or(rest))
                } else {
                    format!("{}{} {}", &l[..min_indent], tok, &l[min_indent..])
                }
            })
            .collect::<Vec<_>>()
            .join("\n")
    } else if let Some((open, close)) = block {
        let body = &s[ls..le];
        let t = body.trim();
        if t.starts_with(open) && t.ends_with(close) && t.len() >= open.len() + close.len() {
            let inner = &t[open.len()..t.len() - close.len()];
            body.replacen(t, inner.trim(), 1)
        } else {
            let ind = body.len() - body.trim_start().len();
            format!("{}{} {} {}", &body[..ind], open, body.trim_start(), close)
        }
    } else {
        s[ls..le].to_string()
    };
    let text = format!("{}{}{}", &s[..ls], new_block, &s[le..]);
    let (sa, sb) = (byte_to_char(&text, ls), byte_to_char(&text, ls + new_block.len()));
    if sel.0 == sel.1 {
        let delta = new_block.chars().count() as isize - s[ls..le].chars().count() as isize;
        let c = (sel.0 as isize + if lines.len() == 1 { delta } else { 0 }).max(sa as isize) as usize;
        return Edit { text, sel: (c, c) };
    }
    Edit { text, sel: (sa, sb) }
}

/// Move the selected lines up (-1) or down (+1).
pub fn move_lines(s: &str, sel: (usize, usize), dir: i32) -> Option<Edit> {
    let (a, b) = (char_to_byte(s, sel.0.min(sel.1)), char_to_byte(s, sel.0.max(sel.1)));
    let (ls, le) = line_span(s, a, b);
    let block = &s[ls..le];
    if dir < 0 {
        if ls == 0 {
            return None;
        }
        let ps = s[..ls - 1].rfind('\n').map(|i| i + 1).unwrap_or(0);
        let prev = &s[ps..ls - 1];
        let text = format!("{}{}\n{}{}", &s[..ps], block, prev, &s[le..]);
        let shift = prev.chars().count() + 1;
        Some(Edit { text, sel: (sel.0 - shift, sel.1 - shift) })
    } else {
        if le >= s.len() {
            return None;
        }
        let ne = s[le + 1..].find('\n').map(|i| le + 1 + i).unwrap_or(s.len());
        let next = &s[le + 1..ne];
        let text = format!("{}{}\n{}{}", &s[..ls], next, block, &s[ne..]);
        let shift = next.chars().count() + 1;
        Some(Edit { text, sel: (sel.0 + shift, sel.1 + shift) })
    }
}

pub fn duplicate_lines(s: &str, sel: (usize, usize)) -> Edit {
    let (a, b) = (char_to_byte(s, sel.0.min(sel.1)), char_to_byte(s, sel.0.max(sel.1)));
    let (ls, le) = line_span(s, a, b);
    let block = &s[ls..le];
    let text = format!("{}{}\n{}{}", &s[..le], "", block, &s[le..]);
    let shift = block.chars().count() + 1;
    Edit { text, sel: (sel.0 + shift, sel.1 + shift) }
}

pub fn delete_lines(s: &str, sel: (usize, usize)) -> Edit {
    let (a, b) = (char_to_byte(s, sel.0.min(sel.1)), char_to_byte(s, sel.0.max(sel.1)));
    let (ls, le) = line_span(s, a, b);
    let (cut_a, cut_b) = if le < s.len() { (ls, le + 1) } else if ls > 0 { (ls - 1, le) } else { (ls, le) };
    let text = format!("{}{}", &s[..cut_a], &s[cut_b..]);
    let c = byte_to_char(&text, cut_a.min(text.len()));
    let c = if le >= s.len() && ls > 0 { byte_to_char(&text, text[..cut_a].rfind('\n').map(|i| i + 1).unwrap_or(0)) } else { c };
    Edit { text, sel: (c, c) }
}

/// After Enter: copy the previous line's indentation, plus one level after an opening bracket or colon.
/// `cursor` is the char index just after the inserted newline.
pub fn auto_indent(s: &str, cursor: usize, unit: &str) -> Option<Edit> {
    let bi = char_to_byte(s, cursor);
    if bi == 0 || &s[bi - 1..bi] != "\n" {
        return None;
    }
    let prev_start = s[..bi - 1].rfind('\n').map(|i| i + 1).unwrap_or(0);
    let prev = &s[prev_start..bi - 1];
    let mut ind: String = prev.chars().take_while(|c| *c == ' ' || *c == '\t').collect();
    let trimmed = prev.trim_end();
    let opens = trimmed.ends_with(['{', '(', '[', ':']) || trimmed.ends_with("=>") || trimmed.ends_with(" do") || trimmed.ends_with(" then");
    let rest = &s[bi..];
    let closes = rest.trim_start_matches([' ', '\t']).starts_with(['}', ')', ']']);
    if opens {
        let inner = format!("{ind}{unit}");
        if closes && trimmed.ends_with(['{', '(', '[']) {
            // Put the closing bracket on its own line: "{|}" -> "{\n    |\n}"
            let rest_trim = rest.trim_start_matches([' ', '\t']);
            let text = format!("{}{}\n{}{}", &s[..bi], inner, ind, rest_trim);
            let c = cursor + inner.chars().count();
            return Some(Edit { text, sel: (c, c) });
        }
        ind = inner;
    }
    if ind.is_empty() {
        return None;
    }
    let text = format!("{}{}{}", &s[..bi], ind, &s[bi..]);
    let c = cursor + ind.chars().count();
    Some(Edit { text, sel: (c, c) })
}

/// Line and block comment tokens by grammar name.
pub fn comment_tokens(syntax: &str) -> (Option<&'static str>, Option<(&'static str, &'static str)>) {
    let s = syntax.to_lowercase();
    let has = |names: &[&str]| names.iter().any(|n| s == *n || s.starts_with(&format!("{n} ")) || s.starts_with(&format!("{n} (")));
    if has(&["html", "xml", "markdown", "vue component", "svelte", "svg", "plist", "multimarkdown"]) {
        return (None, Some(("<!--", "-->")));
    }
    if has(&["css"]) {
        return (None, Some(("/*", "*/")));
    }
    if has(&["python", "ruby", "bourne again shell", "shell", "fish", "yaml", "toml", "perl", "r", "elixir", "nim", "crystal", "coffeescript", "makefile", "dockerfile", "powershell", "julia", "tcl", "cmake", "graphql", "nix", "nginx", "apache conf", "ssh config", "hcl", "terraform", "gdscript", "just", "raku", "starlark", "puppet", "awk", "sed", "jq", "requirements.txt", "git ignore", "git config", "git attributes", "ini", "properties", "dotenv", "nushell", "zig"]) {
        return if s == "zig" { (Some("//"), None) } else { (Some("#"), None) };
    }
    if has(&["sql", "lua", "haskell", "elm", "ada", "vhdl", "purescript", "applescript", "agda", "idris", "lean"]) {
        return (Some("--"), None);
    }
    if has(&["clojure", "lisp", "scheme", "racket", "assembly", "emacs lisp", "x86_64 assembly", "arm assembly", "nasm", "fennel"]) {
        return (Some(";"), None);
    }
    if has(&["erlang", "latex", "tex", "matlab", "prolog", "bibtex"]) {
        return (Some("%"), None);
    }
    if has(&["visual basic", "vb", "vba"]) {
        return (Some("'"), None);
    }
    if has(&["ocaml", "pascal"]) {
        return (None, Some(("(*", "*)")));
    }
    if s.contains("plain text") {
        return (None, None);
    }
    (Some("//"), Some(("/*", "*/")))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn indent_outdent_roundtrip() {
        let s = "a\nb\nc";
        let e = indent(s, (0, 3), "    ");
        assert_eq!(e.text, "    a\n    b\nc");
        let o = outdent(&e.text, e.sel, "    ");
        assert_eq!(o.text, s);
    }
    #[test]
    fn comment_toggle() {
        let s = "  let a = 1;\n  let b = 2;";
        let e = toggle_comment(s, (0, 20), Some("//"), None);
        assert_eq!(e.text, "  // let a = 1;\n  // let b = 2;");
        let u = toggle_comment(&e.text, e.sel, Some("//"), None);
        assert_eq!(u.text, s);
    }
    #[test]
    fn auto_indent_brace() {
        let s = "fn x() {\n}";
        let e = auto_indent(s, 9, "    ").unwrap();
        assert_eq!(e.text, "fn x() {\n    \n}");
        assert_eq!(e.sel, (13, 13));
    }
    #[test]
    fn move_and_dup() {
        let s = "one\ntwo\nthree";
        assert_eq!(move_lines(s, (5, 5), -1).unwrap().text, "two\none\nthree");
        assert_eq!(move_lines(s, (5, 5), 1).unwrap().text, "one\nthree\ntwo");
        assert_eq!(duplicate_lines(s, (5, 5)).text, "one\ntwo\ntwo\nthree");
        assert_eq!(delete_lines(s, (5, 5)).text, "one\nthree");
        assert_eq!(delete_lines(s, (10, 10)).text, "one\ntwo");
    }
    #[test]
    fn line_col_works() {
        assert_eq!(line_col("ab\ncd", 4), (2, 2));
        assert_eq!(line_start_char("ab\ncd\nef", 3), 6);
    }
}
