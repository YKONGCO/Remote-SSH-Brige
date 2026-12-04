use anyhow::{bail, Result};

const ALPHABET: &[u8; 36] = b"0123456789abcdefghijklmnopqrstuvwxyz";
const UNBIASED_LIMIT: u8 = 252;
pub const MAX_ATTEMPTS: usize = 128;

pub const SHORT_ID_LEN: usize = 8;

pub fn generate() -> String {
    let mut id = String::with_capacity(SHORT_ID_LEN);
    while id.len() < SHORT_ID_LEN {
        for byte in uuid::Uuid::new_v4().as_bytes() {
            if *byte < UNBIASED_LIMIT {
                id.push(ALPHABET[(*byte % ALPHABET.len() as u8) as usize] as char);
                if id.len() == SHORT_ID_LEN {
                    break;
                }
            }
        }
    }
    id
}

pub fn generate_unique(mut exists: impl FnMut(&str) -> Result<bool>) -> Result<String> {
    for _ in 0..MAX_ATTEMPTS {
        let id = generate();
        if !exists(&id)? {
            return Ok(id);
        }
    }
    bail!("Cannot allocate a unique short ID")
}

pub fn is_short_id(id: &str) -> bool {
    id.len() == SHORT_ID_LEN && id.bytes().all(|byte| ALPHABET.contains(&byte))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn generated_ids_match_the_short_id_format() {
        for _ in 0..256 {
            let id = generate();
            assert_eq!(id.len(), SHORT_ID_LEN);
            assert!(id
                .bytes()
                .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit()));
            assert!(is_short_id(&id));
        }
        assert!(!is_short_id(""));
        assert!(!is_short_id("short"));
        assert!(!is_short_id("1234567"));
        assert!(!is_short_id("123456789"));
        assert!(!is_short_id("ABCDEF12"));
        assert!(!is_short_id("1234567-"));
    }

    #[test]
    fn generate_unique_skips_existing_ids() {
        let taken: HashSet<String> = (0..32).map(|_| generate()).collect();
        let mut calls = 0;
        let id = generate_unique(|candidate| {
            calls += 1;
            Ok(taken.contains(candidate))
        })
        .unwrap();
        assert!(!taken.contains(&id));
        assert!(calls < MAX_ATTEMPTS);
    }

    #[test]
    fn generate_unique_reports_exhaustion() {
        assert!(generate_unique(|_| Ok(true)).is_err());
    }
}
