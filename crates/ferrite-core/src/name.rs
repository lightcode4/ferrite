//! Name policy (SPEC §3.5, F-202/F-203).
//!
//! Rules, in the order they matter:
//! 1. A name is a sequence of UTF-16 code units, at most 255 of them. No normalization, ever.
//! 2. `/` and NUL are illegal on the POSIX surface.
//! 3. `:` is legal on macOS but means "alternate data stream" on NTFS, so it is escaped to
//!    U+F022 in storage and un-escaped on the way out (Apple's private-use convention).

use crate::error::{Error, Result};

/// Maximum name length in UTF-16 code units.
pub const MAX_NAME_UNITS: usize = 255;

const COLON_ESCAPE: u16 = 0xF022;

/// Convert a POSIX name to the UTF-16 units we store in `$FILE_NAME`.
pub fn to_storage(name: &str) -> Result<Vec<u16>> {
    if name.is_empty() {
        return Err(Error::InvalidArg("empty name".into()));
    }
    let mut out = Vec::with_capacity(name.len());
    for ch in name.encode_utf16() {
        match ch {
            0 => return Err(Error::InvalidArg("NUL in name".into())),
            0x2F => return Err(Error::InvalidArg("'/' in name".into())),
            0x3A => out.push(COLON_ESCAPE),
            _ => out.push(ch),
        }
    }
    if out.len() > MAX_NAME_UNITS {
        return Err(Error::InvalidArg(format!(
            "name is {} UTF-16 units, limit is {MAX_NAME_UNITS}",
            out.len()
        )));
    }
    Ok(out)
}

/// Convert stored units back to the POSIX name.
pub fn from_storage(units: &[u16]) -> String {
    let unescaped: Vec<u16> = units
        .iter()
        .map(|u| if *u == COLON_ESCAPE { 0x3A } else { *u })
        .collect();
    String::from_utf16_lossy(&unescaped)
}

/// Split a slash-separated path into storage names, rejecting empty components.
pub fn split_path(path: &str) -> Result<Vec<Vec<u16>>> {
    let mut out = Vec::new();
    for part in path.split('/') {
        if part.is_empty() || part == "." {
            continue;
        }
        if part == ".." {
            return Err(Error::InvalidArg(
                "'..' must be resolved by the caller".into(),
            ));
        }
        out.push(to_storage(part)?);
    }
    Ok(out)
}

/// Validate an extended-attribute / stream name (F-209).
///
/// Stream names live in a namespace Windows users can see, so we are strict about what may enter
/// it: printable, no path separators, no NTFS-illegal characters, and nothing beginning with `$`,
/// which is reserved for the metadata streams the volume manages itself.
pub fn validate_stream(name: &str) -> Result<()> {
    if name.is_empty() {
        return Err(Error::InvalidArg("empty stream name".into()));
    }
    let units: Vec<u16> = name.encode_utf16().collect();
    if units.len() > MAX_NAME_UNITS {
        return Err(Error::InvalidArg(format!(
            "stream name longer than {MAX_NAME_UNITS} units"
        )));
    }
    if name.starts_with('$') {
        return Err(Error::InvalidArg(
            "stream names beginning with '$' are reserved".into(),
        ));
    }
    for ch in name.chars() {
        match ch {
            '\0' | '/' | '\\' | ':' => {
                return Err(Error::InvalidArg(format!(
                    "illegal character {ch:?} in stream name"
                )));
            }
            c if (c as u32) < 0x20 => {
                return Err(Error::InvalidArg("control character in stream name".into()));
            }
            _ => {}
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn t_203_name_length_limit_is_utf16_units() {
        assert!(to_storage(&"a".repeat(255)).is_ok());
        assert!(matches!(
            to_storage(&"a".repeat(256)),
            Err(Error::InvalidArg(_))
        ));
        // 128 emoji = 256 UTF-16 units, i.e. too long even though it is 128 chars.
        let emoji = "\u{1F600}".repeat(128);
        assert_eq!(emoji.chars().count(), 128);
        assert!(matches!(to_storage(&emoji), Err(Error::InvalidArg(_))));
    }

    #[test]
    fn t_203_rejects_slash_and_nul() {
        assert!(matches!(to_storage("a/b"), Err(Error::InvalidArg(_))));
        assert!(matches!(to_storage("a\0b"), Err(Error::InvalidArg(_))));
        assert!(to_storage("").is_err());
    }

    #[test]
    fn colon_round_trips_through_private_use_escape() {
        let stored = to_storage("12:30 notes").expect("storage");
        assert_eq!(stored[2], COLON_ESCAPE);
        assert_eq!(from_storage(&stored), "12:30 notes");
    }

    #[test]
    fn t_202_names_are_not_normalized() {
        let nfc = to_storage("caf\u{00E9}").expect("nfc");
        let nfd = to_storage("cafe\u{0301}").expect("nfd");
        assert_ne!(nfc, nfd, "we must not normalize on the way in");
        assert_eq!(nfc.len(), 4);
        assert_eq!(nfd.len(), 5);
    }
}
