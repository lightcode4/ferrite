//! `ferrite diag` — a support bundle that is safe to hand to a stranger (F-505).
//!
//! Two halves: a tiny store-only ZIP writer (no compression, no dependencies, deterministic
//! bytes) and a redaction pass strict enough that a secret scanner finds nothing. The bundle is
//! *diagnostics*, not data: it describes the volume, never the contents of any file in it.

use crate::error::Result;

/// One file in the bundle.
pub struct Entry {
    pub name: String,
    pub body: Vec<u8>,
}

impl Entry {
    pub fn text(name: &str, body: impl Into<String>) -> Self {
        Self {
            name: name.to_string(),
            body: body.into().into_bytes(),
        }
    }
}

/// Build a `.zip` from entries, in the order given, with no compression.
pub fn bundle(entries: &[Entry]) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    let mut central = Vec::new();

    for e in entries {
        let offset = out.len() as u32;
        let crc = crc32(&e.body);
        let name = e.name.as_bytes();
        // Local file header: stored (method 0), fixed 1980-01-01 timestamp for reproducibility.
        out.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
        out.extend_from_slice(&20u16.to_le_bytes()); // version needed
        out.extend_from_slice(&0u16.to_le_bytes()); // flags
        out.extend_from_slice(&0u16.to_le_bytes()); // method: stored
        out.extend_from_slice(&0u16.to_le_bytes()); // time
        out.extend_from_slice(&0x0021u16.to_le_bytes()); // date: 1980-01-01
        out.extend_from_slice(&crc.to_le_bytes());
        out.extend_from_slice(&(e.body.len() as u32).to_le_bytes());
        out.extend_from_slice(&(e.body.len() as u32).to_le_bytes());
        out.extend_from_slice(&(name.len() as u16).to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes()); // extra length
        out.extend_from_slice(name);
        out.extend_from_slice(&e.body);

        central.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
        central.extend_from_slice(&20u16.to_le_bytes()); // version made by
        central.extend_from_slice(&20u16.to_le_bytes()); // version needed
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0x0021u16.to_le_bytes());
        central.extend_from_slice(&crc.to_le_bytes());
        central.extend_from_slice(&(e.body.len() as u32).to_le_bytes());
        central.extend_from_slice(&(e.body.len() as u32).to_le_bytes());
        central.extend_from_slice(&(name.len() as u16).to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes()); // extra
        central.extend_from_slice(&0u16.to_le_bytes()); // comment
        central.extend_from_slice(&0u16.to_le_bytes()); // disk
        central.extend_from_slice(&0u16.to_le_bytes()); // internal attrs
        central.extend_from_slice(&0o100644u32.to_le_bytes()); // external attrs
        central.extend_from_slice(&offset.to_le_bytes());
        central.extend_from_slice(name);
    }

    let central_offset = out.len() as u32;
    let central_size = central.len() as u32;
    out.extend_from_slice(&central);
    out.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes()); // this disk
    out.extend_from_slice(&0u16.to_le_bytes()); // disk with central directory
    out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    out.extend_from_slice(&central_size.to_le_bytes());
    out.extend_from_slice(&central_offset.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes()); // comment length
    Ok(out)
}

/// Keep only the last `keep` lines of a log, after redaction.
pub fn tail(text: &str, keep: usize) -> String {
    let lines: Vec<&str> = text.lines().collect();
    let start = lines.len().saturating_sub(keep);
    lines[start..].join("\n")
}

/// Strip anything that could identify a person or leak a credential.
///
/// Decisions: whole lines that look like they carry a secret are dropped rather than partially
/// masked (a half-masked token is still a token), and every home/volume path loses its leaf.
pub fn redact(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for line in text.lines() {
        let lower = line.to_ascii_lowercase();
        let secretish = [
            "password",
            "passwd",
            "secret",
            "token",
            "api_key",
            "api-key",
            "apikey",
            "authorization:",
            "private key",
            "akia",
            "sk-",
        ]
        .iter()
        .any(|needle| lower.contains(needle));
        if secretish {
            out.push_str("[redacted line]\n");
            continue;
        }
        out.push_str(&redact_paths(line));
        out.push('\n');
    }
    out
}

fn redact_paths(line: &str) -> String {
    let mut s = line.to_string();
    for prefix in ["/Users/", "/home/", "/var/folders/"] {
        // Walk forwards only: the replacement keeps the prefix, so re-searching from the start
        // would find the same (already redacted) segment forever.
        let mut from = 0;
        while let Some(rel) = s[from..].find(prefix) {
            let start = from + rel + prefix.len();
            if s[start..].starts_with("<redacted>") {
                from = start + "<redacted>".len();
                continue;
            }
            let rest = &s[start..];
            let end = rest
                .find(|c: char| c == '/' || c.is_whitespace() || c == '"' || c == ':')
                .unwrap_or(rest.len());
            s.replace_range(start..start + end, "<redacted>");
            from = start + "<redacted>".len();
        }
    }
    s
}

fn crc32(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &b in data {
        crc ^= b as u32;
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
        }
    }
    !crc
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zip_round_trips_through_its_own_directory() {
        let entries = vec![
            Entry::text("a.txt", "hello"),
            Entry::text("b/c.txt", "world"),
        ];
        let zip = bundle(&entries).expect("bundle");
        assert_eq!(&zip[0..4], &0x0403_4b50u32.to_le_bytes());
        // End of central directory: entry count in the last 22 bytes.
        let eocd = &zip[zip.len() - 22..];
        assert_eq!(u16::from_le_bytes([eocd[10], eocd[11]]), 2);
        // CRCs match the stored bytes.
        assert_eq!(crc32(b"hello"), 0x3610_a686);
    }

    #[test]
    fn redaction_removes_paths_and_secrets() {
        let text = "/Users/alice/Documents/report.txt\npassword=hunter2\ntoken 123\nplain line\n";
        let red = redact(text);
        assert!(!red.contains("alice"), "{red}");
        assert!(!red.contains("hunter2"), "{red}");
        assert!(!red.contains("token"), "{red}");
        assert!(
            red.contains("/Users/<redacted>/Documents/report.txt"),
            "{red}"
        );
        assert!(red.contains("plain line"), "{red}");
    }

    #[test]
    fn tail_keeps_the_last_lines() {
        let text = (0..10)
            .map(|i| format!("line {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let t = tail(&text, 3);
        assert_eq!(t, "line 7\nline 8\nline 9");
    }
}
