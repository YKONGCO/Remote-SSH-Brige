use anyhow::Result;
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use serde::{Deserialize, Serialize};

/// Opaque continuation token for seek-based file reading.
///
/// `size` and `mtime` are the file metadata observed when the cursor was
/// issued. `byte` is the start of the next complete line and `line` is its
/// 1-based line number. The token is base64url-encoded JSON so callers treat
/// it as opaque.
#[derive(Clone, Serialize, Deserialize)]
struct ReadCursor {
    p: String,
    s: u64,
    m: Option<u64>,
    b: u64,
    l: u64,
}

pub fn encode(path: &str, size: u64, mtime: Option<u64>, byte: u64, line: u64) -> String {
    let cursor = ReadCursor {
        p: path.to_owned(),
        s: size,
        m: mtime,
        b: byte,
        l: line,
    };
    let json = serde_json::to_vec(&cursor).unwrap_or_default();
    URL_SAFE_NO_PAD.encode(json)
}

/// Decode and validate a cursor against current file identity.
///
/// Returns `(byte_offset, line)`. A file is considered consistent when its
/// path matches and it has only grown (append). Replacing a file with a
/// different one of the same size is rejected via the mtime check; shrinking
/// below the recorded baseline or end offset invalidates the cursor.
pub fn decode(token: &str, path: &str, size: u64, mtime: Option<u64>) -> Result<(u64, u64)> {
    let bytes = URL_SAFE_NO_PAD
        .decode(token)
        .map_err(|_| crate::error::error("CURSOR_INVALID", "Malformed read cursor"))?;
    let cursor: ReadCursor = serde_json::from_slice(&bytes)
        .map_err(|_| crate::error::error("CURSOR_INVALID", "Malformed read cursor"))?;
    if cursor.p != path {
        return Err(crate::error::error(
            "CURSOR_INVALID",
            "Cursor belongs to a different file",
        ));
    }
    // File shrank either relative to the baseline or past the continuation
    // point: it was truncated or replaced.
    if size < cursor.s || size < cursor.b {
        return Err(crate::error::error(
            "CURSOR_INVALID",
            "File was truncated or replaced; restart reading from offset=1",
        ));
    }
    // Same size but different mtime indicates replacement rather than append.
    if size == cursor.s && mtime != cursor.m {
        return Err(crate::error::error(
            "CURSOR_INVALID",
            "File changed; restart reading from offset=1",
        ));
    }
    Ok((cursor.b, cursor.l))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cursor_round_trips_position() {
        let token = encode("/workspace/train.log", 1000, Some(7), 512, 13);
        let (byte, line) = decode(&token, "/workspace/train.log", 1500, Some(9)).unwrap();
        assert_eq!(byte, 512);
        assert_eq!(line, 13);
    }

    #[test]
    fn cursor_rejects_wrong_file_and_truncation() {
        let token = encode("/a", 1000, Some(7), 512, 13);
        assert!(decode(&token, "/b", 1000, Some(7)).is_err());
        assert!(decode(&token, "/a", 900, Some(7)).is_err());
        assert!(decode(&token, "/a", 1000, Some(8)).is_err());
    }

    #[test]
    fn cursor_rejects_malformed_token() {
        assert!(decode("not-a-cursor", "/a", 1000, Some(7)).is_err());
    }
}
