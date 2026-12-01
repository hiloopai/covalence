//! Blanking out comments and string literals in Lean source, keeping line
//! structure, so later passes can search code text without false matches.

/// Blanks out comments (nested block comments included) and string literals,
/// keeping newlines so line structure survives.
pub fn strip_comments(source: &str) -> String {
    let chars: Vec<char> = source.chars().collect();
    let mut out = String::with_capacity(source.len());
    let mut i = 0;
    let mut depth = 0usize;
    let mut in_string = false;
    let mut in_line = false;
    while i < chars.len() {
        let c = chars[i];
        let next = chars.get(i + 1).copied();
        if in_line {
            if c == '\n' {
                in_line = false;
                out.push('\n');
            }
        } else if depth > 0 {
            if c == '/' && next == Some('-') {
                depth += 1;
                i += 1;
            } else if c == '-' && next == Some('/') {
                depth -= 1;
                i += 1;
            } else if c == '\n' {
                out.push('\n');
            }
        } else if in_string {
            if c == '\\' {
                i += 1;
            } else if c == '"' {
                in_string = false;
            } else if c == '\n' {
                out.push('\n');
            }
        } else if c == '-' && next == Some('-') {
            in_line = true;
        } else if c == '/' && next == Some('-') {
            depth = 1;
            i += 1;
        } else if c == '"' {
            in_string = true;
            out.push(' ');
        } else {
            out.push(c);
        }
        i += 1;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn comments_and_strings() {
        let code = strip_comments(
            "theorem a /- sorry /- nested -/ sorry -/ : True := \"sorry\" -- sorry\n",
        );
        assert!(!code.contains("sorry"));
        assert!(code.contains("theorem a"));
    }
}
