/// Bytes for a named key. Unknown names return `None`.
pub fn key_bytes(name: &str) -> Option<&'static [u8]> {
    Some(match name {
        "Enter" => b"\r",
        "Tab" => b"\t",
        "Esc" => b"\x1b",
        "C-c" => b"\x03",
        "C-d" => b"\x04",
        "C-z" => b"\x1a",
        "Up" => b"\x1b[A",
        "Down" => b"\x1b[B",
        "Left" => b"\x1b[D",
        "Right" => b"\x1b[C",
        "BSpace" => b"\x7f",
        _ => return None,
    })
}

pub const PASTE_START: &[u8] = b"\x1b[200~";
pub const PASTE_END: &[u8] = b"\x1b[201~";

/// Remove bracketed-paste markers so a payload cannot end paste early or
/// open a nested paste of its own.
pub fn sanitize_prompt(text: &str) -> String {
    let mut out = text.to_string();
    loop {
        let next = out.replace("\u{1b}[201~", "").replace("\u{1b}[200~", "");
        if next == out {
            return out;
        }
        out = next;
    }
}

/// Bytes for a prompt body. With bracketed paste on, the sanitized text is
/// wrapped in paste markers so an embedded CR is pasted, not submitted.
pub fn prompt_body(text: &str, bracketed_paste: bool) -> Vec<u8> {
    let clean = sanitize_prompt(text);
    if !bracketed_paste {
        return clean.into_bytes();
    }
    let mut out = Vec::with_capacity(clean.len() + PASTE_START.len() + PASTE_END.len());
    out.extend_from_slice(PASTE_START);
    out.extend_from_slice(clean.as_bytes());
    out.extend_from_slice(PASTE_END);
    out
}

#[cfg(test)]
mod tests {
    use super::{key_bytes, prompt_body, sanitize_prompt};

    #[test]
    fn named_keys_match_the_milestone_set() {
        assert_eq!(key_bytes("Enter"), Some(&b"\r"[..]));
        assert_eq!(key_bytes("Tab"), Some(&b"\t"[..]));
        assert_eq!(key_bytes("Esc"), Some(&b"\x1b"[..]));
        assert_eq!(key_bytes("C-c"), Some(&b"\x03"[..]));
        assert_eq!(key_bytes("C-d"), Some(&b"\x04"[..]));
        assert_eq!(key_bytes("C-z"), Some(&b"\x1a"[..]));
        assert_eq!(key_bytes("Up"), Some(&b"\x1b[A"[..]));
        assert_eq!(key_bytes("Down"), Some(&b"\x1b[B"[..]));
        assert_eq!(key_bytes("Left"), Some(&b"\x1b[D"[..]));
        assert_eq!(key_bytes("Right"), Some(&b"\x1b[C"[..]));
        assert_eq!(key_bytes("BSpace"), Some(&b"\x7f"[..]));
        assert_eq!(key_bytes("enter"), None);
        assert_eq!(key_bytes("F1"), None);
    }

    #[test]
    fn prompt_sanitizer_strips_paste_end() {
        let raw = "hello\u{1b}[201~there";
        assert_eq!(sanitize_prompt(raw), "hellothere");
        assert_eq!(sanitize_prompt("plain"), "plain");
        assert_eq!(sanitize_prompt("a\u{1b}[20\u{1b}[201~1~b"), "ab");
        assert_eq!(sanitize_prompt("a\u{1b}[200~b"), "ab");
    }

    #[test]
    fn prompt_body_wraps_only_with_bracketed_paste() {
        assert_eq!(prompt_body("a\rb", false), b"a\rb".to_vec());
        assert_eq!(
            prompt_body("a\u{1b}[201~\rb", true),
            b"\x1b[200~a\rb\x1b[201~".to_vec()
        );
    }
}
