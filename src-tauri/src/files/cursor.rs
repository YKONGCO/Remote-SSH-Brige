use anyhow::Result;
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::io::{Read, Seek, SeekFrom};

const FINGERPRINT_WINDOW: u64 = 64;
const MAX_CURSOR_BYTES: usize = 32 * 1024;

pub struct Scope<'a> {
    pub server_id: &'a str,
    pub connection: &'a str,
}

#[derive(Clone, Serialize, Deserialize)]
struct ReadCursor {
    sid: String,
    cid: String,
    p: String,
    s: u64,
    m: Option<u64>,
    b: u64,
    l: u64,
    n: u64,
    f: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Position {
    pub byte: u64,
    pub line: u64,
    pub suffix: u64,
    pub fingerprint: String,
}

fn invalid(message: &'static str) -> anyhow::Error {
    crate::error::error("CURSOR_INVALID", message)
}

fn connection_key(connection: &str) -> String {
    let digest = format!("{:x}", Sha256::digest(connection.as_bytes()));
    digest[..32].to_owned()
}

fn suffix_len(byte: u64, size: u64) -> u64 {
    size.saturating_sub(byte).min(FINGERPRINT_WINDOW)
}

pub fn fingerprint(reader: &mut (impl Read + Seek), byte: u64, size: u64) -> Result<String> {
    let prefix_len = byte.min(FINGERPRINT_WINDOW);
    let suffix = suffix_len(byte, size);
    let mut bytes = vec![0u8; (prefix_len + suffix) as usize];
    if !bytes.is_empty() {
        reader.seek(SeekFrom::Start(byte - prefix_len))?;
        reader.read_exact(&mut bytes)?;
    }
    Ok(format!("{:x}", Sha256::digest(&bytes)))
}

pub fn encode(
    scope: &Scope,
    path: &str,
    size: u64,
    mtime: Option<u64>,
    byte: u64,
    line: u64,
    boundary: String,
) -> String {
    let cursor = ReadCursor {
        sid: scope.server_id.to_owned(),
        cid: connection_key(scope.connection),
        p: path.to_owned(),
        s: size,
        m: mtime,
        b: byte,
        l: line,
        n: suffix_len(byte, size),
        f: boundary,
    };
    let json = serde_json::to_vec(&cursor).unwrap_or_default();
    URL_SAFE_NO_PAD.encode(json)
}

pub fn decode(
    token: &str,
    scope: &Scope,
    path: &str,
    size: u64,
    mtime: Option<u64>,
) -> Result<Position> {
    let bytes = URL_SAFE_NO_PAD
        .decode(token)
        .map_err(|_| invalid("Malformed read cursor"))?;
    if bytes.len() > MAX_CURSOR_BYTES {
        return Err(invalid("Read cursor is too large"));
    }
    let cursor: ReadCursor =
        serde_json::from_slice(&bytes).map_err(|_| invalid("Malformed read cursor"))?;
    if cursor.p != path {
        return Err(invalid("Cursor belongs to a different file"));
    }
    if cursor.sid != scope.server_id || cursor.cid != connection_key(scope.connection) {
        return Err(invalid(
            "Cursor belongs to a different server or connection",
        ));
    }
    if cursor.l == 0
        || cursor.l > cursor.b.saturating_add(1)
        || cursor.l > cursor.s.saturating_add(1)
        || cursor.b > cursor.s
        || cursor.n > FINGERPRINT_WINDOW
        || cursor.b.checked_add(cursor.n).is_none()
    {
        return Err(invalid("Cursor position is out of range"));
    }
    if size < cursor.s || size < cursor.b {
        return Err(invalid(
            "File was truncated or replaced; restart reading from offset=1",
        ));
    }
    if cursor.b.checked_add(cursor.n).is_none_or(|end| end > size) {
        return Err(invalid(
            "File boundary is no longer available; restart reading from offset=1",
        ));
    }
    if size == cursor.s && mtime != cursor.m {
        return Err(invalid("File changed; restart reading from offset=1"));
    }
    Ok(Position {
        byte: cursor.b,
        line: cursor.l,
        suffix: cursor.n,
        fingerprint: cursor.f,
    })
}

pub fn verify(
    reader: &mut (impl Read + Seek),
    byte: u64,
    size: u64,
    suffix: u64,
    expected: &str,
) -> Result<()> {
    if suffix > FINGERPRINT_WINDOW || byte.checked_add(suffix).is_none_or(|end| end > size) {
        return Err(invalid("Cursor boundary is out of range"));
    }
    let prefix_len = byte.min(FINGERPRINT_WINDOW);
    let mut bytes = vec![0u8; (prefix_len + suffix) as usize];
    if !bytes.is_empty() {
        reader
            .seek(SeekFrom::Start(byte - prefix_len))
            .map_err(|_| invalid("Cannot verify cursor boundary"))?;
        reader
            .read_exact(&mut bytes)
            .map_err(|_| invalid("Cannot verify cursor boundary"))?;
    }
    if format!("{:x}", Sha256::digest(&bytes)) != expected {
        return Err(invalid(
            "File content changed at the cursor boundary; restart reading from offset=1",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn scope() -> Scope<'static> {
        Scope {
            server_id: "s1",
            connection: "conn-1",
        }
    }

    fn token(byte: u64, line: u64) -> String {
        let text = "l1\nl2\nl3\nl4\nl5\n";
        let size = text.len() as u64;
        let mut reader = Cursor::new(text.as_bytes());
        let boundary = fingerprint(&mut reader, byte, size).unwrap();
        encode(&scope(), "/f", size, Some(11), byte, line, boundary)
    }

    #[test]
    fn cursor_round_trips_position() {
        let text = "l1\nl2\nl3\nl4\nl5\n";
        let size = text.len() as u64;
        let token = token(3, 2);
        let position = decode(&token, &scope(), "/f", size + 500, Some(9)).unwrap();
        assert_eq!(position.byte, 3);
        assert_eq!(position.line, 2);
        let mut reader = Cursor::new(text.as_bytes());
        verify(
            &mut reader,
            position.byte,
            size + 500,
            position.suffix,
            &position.fingerprint,
        )
        .unwrap();
    }

    #[test]
    fn cursor_rejects_other_file_server_connection_and_truncation() {
        let text = "l1\nl2\nl3\nl4\nl5\n";
        let size = text.len() as u64;
        let token = token(3, 2);
        assert!(decode(&token, &scope(), "/other", size, Some(11)).is_err());
        assert!(decode(
            &token,
            &Scope {
                server_id: "s2",
                connection: "conn-1"
            },
            "/f",
            size,
            Some(11)
        )
        .is_err());
        assert!(decode(
            &token,
            &Scope {
                server_id: "s1",
                connection: "conn-2"
            },
            "/f",
            size,
            Some(11)
        )
        .is_err());
        assert!(decode(&token, &scope(), "/f", size - 1, Some(11)).is_err());
        assert!(decode(&token, &scope(), "/f", size, Some(12)).is_err());
    }

    #[test]
    fn cursor_rejects_malformed_and_out_of_range_positions() {
        assert!(decode("not-a-cursor", &scope(), "/f", 100, Some(1)).is_err());
        let text = "l1\nl2\nl3\nl4\nl5\n";
        let size = text.len() as u64;
        let mut reader = Cursor::new(text.as_bytes());
        let boundary = fingerprint(&mut reader, 3, size).unwrap();
        let zero_line = encode(&scope(), "/f", size, Some(11), 3, 0, boundary.clone());
        assert!(decode(&zero_line, &scope(), "/f", size, Some(11)).is_err());
        let huge_line = encode(&scope(), "/f", size, Some(11), 3, u64::MAX, boundary);
        assert!(decode(&huge_line, &scope(), "/f", size, Some(11)).is_err());
    }

    #[test]
    fn boundary_fingerprint_detects_grown_replacement_but_allows_append() {
        let original = "line one\nline two\n";
        let edited = "line xxx\nline two\nline three\n";
        let appended = "line one\nline two\nline three\n";
        let size = original.len() as u64;
        let byte = "line one\n".len() as u64;
        let mut source = Cursor::new(original.as_bytes());
        let boundary = fingerprint(&mut source, byte, size).unwrap();
        let suffix = suffix_len(byte, size);
        let mut appended_reader = Cursor::new(appended.as_bytes());
        verify(
            &mut appended_reader,
            byte,
            appended.len() as u64,
            suffix,
            &boundary,
        )
        .unwrap();
        let mut edited_reader = Cursor::new(edited.as_bytes());
        assert!(verify(
            &mut edited_reader,
            byte,
            edited.len() as u64,
            suffix,
            &boundary
        )
        .is_err());
    }
}
