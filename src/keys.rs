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

/// Remove a bracketed-paste terminator so a payload cannot end paste early.
pub fn sanitize_prompt(text: &str) -> String {
    text.replace("\u{1b}[201~", "")
}

#[cfg(test)]
mod tests {
    use super::{key_bytes, sanitize_prompt};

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
    }
}
