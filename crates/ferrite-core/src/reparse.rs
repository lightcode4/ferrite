//! Reparse points: the one piece of NTFS that is a Windows metadata object rather than a stream
//! (read side F-205, write side F-612).
//!
//! A symlink on NTFS is a file with no data whose `$REPARSE_POINT` attribute holds a small buffer:
//! a tag saying what kind of point it is, then, for the symlink tag, two UTF-16 names — the
//! *substitute* name (what the kernel follows, written in the `\??\` form) and the *print* name
//! (what Explorer and `readlink` show) — and a flags word saying whether the target is relative.
//!
//! Both names are stored without a terminator, and both offsets are counted from the first byte
//! after the eight-byte tag header. Getting any of those three details wrong produces a volume
//! Windows calls corrupt, so the builder lives in one place, is used by the formatter's fixtures and
//! by the writer, and is tested round-trip against the parser that reads it back.

/// `IO_REPARSE_TAG_SYMLINK`: the tag Windows gives a symbolic link.
pub const TAG_SYMLINK: u32 = 0xA000_000C;
/// `IO_REPARSE_TAG_MOUNT_POINT`: a junction, which Windows shows as a directory link.
pub const TAG_JUNCTION: u32 = 0xA000_0003;

/// `SYMLINK_FLAG_RELATIVE`: the substitute name is relative to the link's own directory.
const FLAG_RELATIVE: u32 = 1;

/// The eight-byte tag header: tag, data length, two reserved bytes.
const HEADER: usize = 8;
/// The symlink body's fixed part: four offsets/lengths and the flags word.
const SYMLINK_FIXED: usize = 12;
/// A junction's body has the same four pairs and no flags word.
const JUNCTION_FIXED: usize = 8;

/// A symlink whose target is taken as written: absolute when it starts with `/` or a UNC prefix,
/// relative otherwise — which is what `ln -s` means and what POSIX `readlink` reports.
pub fn symlink(target: &str) -> Vec<u8> {
    let relative = !(target.starts_with('/') || target.starts_with("\\\\"));
    build(TAG_SYMLINK, target, relative)
}

/// A junction: always absolute, and its substitute name is the `\??\` form Windows uses.
pub fn junction(target: &str) -> Vec<u8> {
    build(TAG_JUNCTION, target, false)
}

fn build(tag: u32, target: &str, relative: bool) -> Vec<u8> {
    let subst_text = if relative || target.starts_with("\\\\??\\") {
        target.to_string()
    } else {
        format!("\\\\??\\{}", target.replace('/', "\\"))
    };
    let subst: Vec<u16> = subst_text.encode_utf16().collect();
    let print: Vec<u16> = target.encode_utf16().collect();

    let fixed = if tag == TAG_JUNCTION {
        JUNCTION_FIXED
    } else {
        SYMLINK_FIXED
    };
    let subst_off = fixed;
    let print_off = fixed + subst.len() * 2;
    let data_len = fixed + (subst.len() + print.len()) * 2;

    let mut value = Vec::with_capacity(HEADER + data_len);
    value.extend_from_slice(&tag.to_le_bytes());
    value.extend_from_slice(&(data_len as u16).to_le_bytes());
    value.extend_from_slice(&0u16.to_le_bytes()); // reserved

    value.extend_from_slice(&(subst_off as u16).to_le_bytes());
    value.extend_from_slice(&((subst.len() * 2) as u16).to_le_bytes());
    value.extend_from_slice(&(print_off as u16).to_le_bytes());
    value.extend_from_slice(&((print.len() * 2) as u16).to_le_bytes());
    if tag != TAG_JUNCTION {
        value.extend_from_slice(&(if relative { FLAG_RELATIVE } else { 0 }).to_le_bytes());
    }
    for u in subst.iter().chain(print.iter()) {
        value.extend_from_slice(&u.to_le_bytes());
    }
    value
}

#[cfg(test)]
mod tests {
    use super::*;

    /// T-612: a target written by us reads back as itself, relative and absolute alike.
    #[test]
    fn t_612_a_symlink_reads_back_as_the_target_it_was_given() {
        for target in [
            "../elsewhere",
            "a file with spaces.txt",
            "/Volumes/Work/Models",
            "/Users/someone/Desktop/x",
        ] {
            let bytes = symlink(target);
            assert_eq!(&bytes[0..4], &TAG_SYMLINK.to_le_bytes(), "tag for {target}");
            assert_eq!(
                crate::fs::parse_reparse_target(&bytes).as_deref(),
                Some(target),
                "round trip for {target}"
            );
        }
    }

    /// T-612: the header's own numbers are the ones Windows checks — data length, offsets, flags.
    #[test]
    fn t_612_the_symlink_buffer_is_shaped_the_way_windows_writes_it() {
        let b = symlink("/Volumes/Work");
        let data_len = u16::from_le_bytes([b[4], b[5]]) as usize;
        assert_eq!(
            data_len,
            b.len() - HEADER,
            "data length excludes the tag header"
        );
        assert_eq!(u16::from_le_bytes([b[6], b[7]]), 0, "reserved is zero");

        let word = |i: usize| u16::from_le_bytes([b[HEADER + i], b[HEADER + i + 1]]) as usize;
        let substitute: Vec<u16> = "\\\\??\\/Volumes/Work"
            .replace('/', "\\")
            .encode_utf16()
            .collect();
        assert_eq!(
            word(0),
            SYMLINK_FIXED,
            "the substitute name starts after the fixed body"
        );
        assert_eq!(word(2), substitute.len() * 2);
        assert_eq!(
            word(4),
            SYMLINK_FIXED + word(2),
            "the print name follows the substitute name"
        );
        assert_eq!(word(6), "/Volumes/Work".encode_utf16().count() * 2);
        let flags =
            u32::from_le_bytes([b[HEADER + 8], b[HEADER + 9], b[HEADER + 10], b[HEADER + 11]]);
        assert_eq!(flags, 0, "an absolute target is not relative");

        let rel = symlink("../up");
        let flags = u32::from_le_bytes([
            rel[HEADER + 8],
            rel[HEADER + 9],
            rel[HEADER + 10],
            rel[HEADER + 11],
        ]);
        assert_eq!(flags, FLAG_RELATIVE, "a relative target is marked relative");
    }

    /// T-612: a junction's body has no flags word, and its print name is what reads back.
    #[test]
    fn t_612_a_junction_is_a_mount_point_without_a_flags_word() {
        let b = junction("C:\\Program Files");
        assert_eq!(&b[0..4], &TAG_JUNCTION.to_le_bytes());
        let data_len = u16::from_le_bytes([b[4], b[5]]) as usize;
        assert_eq!(
            data_len,
            b.len() - HEADER,
            "the data length covers the body and nothing else"
        );
        let word = |i: usize| u16::from_le_bytes([b[HEADER + i], b[HEADER + i + 1]]) as usize;
        assert_eq!(word(0), JUNCTION_FIXED, "which is eight bytes of offsets");
        assert_eq!(
            word(2) + word(6) + JUNCTION_FIXED,
            data_len,
            "two names fill the rest of the body: there is no room for a flags word"
        );
        assert_eq!(
            crate::fs::parse_reparse_target(&b).as_deref(),
            Some("C:/Program Files"),
            "a junction reads back as its print name in POSIX spelling"
        );
    }
}
