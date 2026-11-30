//! Text helpers.

/// Removes the ManiaPlanet style codes from a name, e.g. `$f00Red $oBold` -> `Red Bold`.
pub fn strip_styles(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    let mut chars = name.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '$' {
            out.push(c);
            continue;
        }
        match chars.next() {
            None => break,
            Some('$') => out.push('$'),
            // A color: up to 3 hex digits.
            Some(c) if c.is_ascii_hexdigit() => {
                for _ in 0..2 {
                    if chars.peek().is_some_and(char::is_ascii_hexdigit) {
                        chars.next();
                    }
                }
            }
            // A link, maybe with its URL in brackets.
            Some('l' | 'L' | 'h' | 'H' | 'p' | 'P') => {
                if chars.peek() == Some(&'[') {
                    for c in chars.by_ref() {
                        if c == ']' {
                            break;
                        }
                    }
                }
            }
            // Any other code is a single letter.
            Some(_) => {}
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::strip_styles;

    #[test]
    fn styles_are_removed() {
        assert_eq!(strip_styles("$f00Red $oBold$z"), "Red Bold");
        assert_eq!(strip_styles("$l[https://x.y]Link$l"), "Link");
        assert_eq!(strip_styles("100$$"), "100$");
        assert_eq!(strip_styles("$ab"), "");
        assert_eq!(strip_styles("plain"), "plain");
    }
}
