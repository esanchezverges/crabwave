//! Display names: validation and making them unique within a room.

use std::collections::HashSet;

use anyhow::{Result, ensure};
use crabwave_core::protocol::{PeerId, is_unsafe_display_char};

pub const MAX_NAME_CHARS: usize = 32;

/// Trims and checks a requested name. Returns the cleaned name.
pub fn validate_name(raw: &str) -> Result<String> {
    let name = raw.trim();
    ensure!(!name.is_empty(), "name is empty");
    ensure!(
        name.chars().count() <= MAX_NAME_CHARS,
        "name is longer than {MAX_NAME_CHARS} characters"
    );
    ensure!(
        !name.chars().any(is_unsafe_display_char),
        "name contains control or invisible characters"
    );
    Ok(name.to_owned())
}

/// `wanted` if free, otherwise `wanted-2`, `wanted-3`, ...
pub fn unique_name<'a>(taken: impl IntoIterator<Item = &'a PeerId>, wanted: &str) -> PeerId {
    let taken: HashSet<&str> = taken.into_iter().map(|p| p.0.as_str()).collect();
    if !taken.contains(wanted) {
        return PeerId(wanted.to_owned());
    }
    (2..)
        .map(|n| format!("{wanted}-{n}"))
        .find(|candidate| !taken.contains(candidate.as_str()))
        .map(PeerId)
        .expect("some suffix is free")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_names() {
        assert_eq!(validate_name("  ana ").unwrap(), "ana");
        assert_eq!(validate_name("Ñandú 🦀").unwrap(), "Ñandú 🦀");
        assert!(validate_name("   ").is_err());
        assert!(validate_name(&"x".repeat(33)).is_err());
        assert!(validate_name("evil\u{1b}[2J").is_err());
        assert!(
            validate_name("ana\u{200B}").is_err(),
            "zero-width look-alike"
        );
        assert!(validate_name("\u{202E}ana").is_err(), "bidi override");
    }

    #[test]
    fn dedupes_names() {
        let taken = [
            PeerId("ana".into()),
            PeerId("ana-2".into()),
            PeerId("ben".into()),
        ];
        assert_eq!(unique_name(&taken, "cat"), PeerId("cat".into()));
        assert_eq!(unique_name(&taken, "ana"), PeerId("ana-3".into()));
        assert_eq!(unique_name(&taken, "ben"), PeerId("ben-2".into()));
    }
}
