/// Pane names: `^[A-Za-z0-9._-]{1,64}$` and must not start with `-`.
pub fn validate(name: &str) -> bool {
    let bytes = name.as_bytes();
    if bytes.is_empty() || bytes.len() > 64 {
        return false;
    }
    if bytes[0] == b'-' {
        return false;
    }
    bytes.iter().all(|c| {
        c.is_ascii_alphanumeric() || *c == b'.' || *c == b'_' || *c == b'-'
    })
}

#[cfg(test)]
mod tests {
    use super::validate;

    #[test]
    fn accepts_ordinary_names() {
        assert!(validate("a"));
        assert!(validate("Z"));
        assert!(validate("a.b_c-d"));
        assert!(validate("n1"));
        assert!(validate(&"a".repeat(64)));
        assert!(validate("."));
        assert!(validate(".."));
    }

    #[test]
    fn rejects_illegal_names() {
        assert!(!validate(""));
        assert!(!validate("-x"));
        assert!(!validate(&"a".repeat(65)));
        assert!(!validate("has space"));
        assert!(!validate("a/b"));
        assert!(!validate("a\\b"));
        assert!(!validate("ü"));
        assert!(!validate("a\nb"));
        assert!(!validate("a:b"));
    }
}
