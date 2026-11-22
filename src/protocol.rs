/// Socket protocol version reported by `hello`.
pub const VERSION: u32 = 1;

/// Maximum accepted request line, including the newline.
pub const MAX_REQUEST_BYTES: usize = 64 * 1024;

/// Responses may be larger than requests (scrollback). Cap them so a client
/// cannot be asked to buffer without bound.
pub const MAX_RESPONSE_BYTES: usize = 1024 * 1024;

pub fn authorize_peer(cred_ok: bool, peer_uid: u32, self_uid: u32) -> bool {
    cred_ok && peer_uid == self_uid
}

#[cfg(test)]
mod tests {
    use super::authorize_peer;

    #[test]
    fn peer_uid_must_match_and_credentials_must_exist() {
        assert!(authorize_peer(true, 10, 10));
        assert!(!authorize_peer(true, 10, 11));
        assert!(!authorize_peer(false, 10, 10));
        assert!(!authorize_peer(false, 0, 1));
    }
}
