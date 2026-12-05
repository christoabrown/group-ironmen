use blake2::{Blake2s256, Digest};
use std::fs;
use std::sync::LazyLock;

static SECRET: LazyLock<String> = LazyLock::new(|| {
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/secret");
    fs::read_to_string(path).unwrap_or_else(|_| panic!("Could not find secret file at {}", path))
});

pub fn hash(value: &str, salt: &str, iterations: u32) -> std::vec::Vec<u8> {
    let mut hasher = Blake2s256::new();
    let v = value.as_bytes();
    for _ in 0..iterations {
        hasher.update(v);
    }
    hasher.update(salt);
    hasher.update(SECRET.as_str());
    hasher.finalize().to_vec()
}

pub fn token_hash(token: &str, salt: &str) -> String {
    hex_lower(&hash(token, salt, 2))
}

/// A random (version 4) UUID in lowercase hyphenated form, e.g.
/// `6f1c2a9e-3b4d-4e5f-8a7b-0c1d2e3f4a5b`. Used for group tokens, so the bytes
/// come from the OS CSPRNG.
pub fn random_uuid_v4() -> String {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes).expect("OS random number generator failed");
    bytes[6] = (bytes[6] & 0x0f) | 0x40; // version 4
    bytes[8] = (bytes[8] & 0x3f) | 0x80; // RFC 4122 variant
    let hex = hex_lower(&bytes);
    format!(
        "{}-{}-{}-{}-{}",
        &hex[0..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..32]
    )
}

fn hex_lower(bytes: &[u8]) -> String {
    use std::fmt::Write;
    bytes
        .iter()
        .fold(String::with_capacity(bytes.len() * 2), |mut out, b| {
            let _ = write!(out, "{b:02x}");
            out
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hex_lower_encodes_bytes() {
        assert_eq!(hex_lower(&[]), "");
        assert_eq!(hex_lower(&[0x00, 0x0f, 0x10, 0xab, 0xff]), "000f10abff");
    }

    #[test]
    fn random_uuid_v4_is_well_formed_and_random() {
        let uuids: std::collections::HashSet<String> = (0..100).map(|_| random_uuid_v4()).collect();
        assert_eq!(uuids.len(), 100);
        for uuid in uuids {
            assert_eq!(uuid.len(), 36, "{uuid}");
            let groups: Vec<&str> = uuid.split('-').collect();
            assert_eq!(
                groups.iter().map(|g| g.len()).collect::<Vec<_>>(),
                [8, 4, 4, 4, 12],
                "{uuid}"
            );
            assert!(
                uuid.chars()
                    .all(|c| c == '-' || matches!(c, '0'..='9' | 'a'..='f')),
                "{uuid}"
            );
            assert_eq!(&uuid[14..15], "4", "version nibble: {uuid}");
            assert!(
                matches!(&uuid[19..20], "8" | "9" | "a" | "b"),
                "variant nibble: {uuid}"
            );
        }
    }

    #[test]
    fn token_hash_is_hex_of_hash() {
        let hashed = token_hash("some-token", "group");
        assert_eq!(hashed, hex_lower(&hash("some-token", "group", 2)));
        assert_eq!(hashed.len(), 64);
    }
}
