//! `$UpCase`: the volume's own case-folding table.
//!
//! INV-6: case folding comes from the table on this volume, because that is the table the
//! Windows machine that formatted it also used. We never apply a locale rule of our own.

use std::cmp::Ordering;

use crate::error::{Error, Result};

pub const TABLE_BYTES: usize = 65_536 * 2;

#[derive(Clone)]
pub struct UpCase {
    table: Vec<u16>,
}

impl UpCase {
    pub fn from_bytes(bytes: &[u8]) -> Result<Self> {
        if bytes.len() < TABLE_BYTES {
            return Err(Error::Corrupt("$UpCase table is short"));
        }
        let table: Vec<u16> = bytes[..TABLE_BYTES]
            .chunks_exact(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect();
        Ok(Self { table })
    }

    pub fn fold(&self, c: u16) -> u16 {
        self.table.get(c as usize).copied().unwrap_or(c)
    }

    /// Fold a whole name for comparison; never used to rewrite stored bytes (INV-6).
    pub fn fold_name(&self, name: &[u16]) -> Vec<u16> {
        name.iter().map(|c| self.fold(*c)).collect()
    }

    pub fn eq_name(&self, a: &[u16], b: &[u16]) -> bool {
        if a.len() != b.len() {
            return false;
        }
        a.iter().zip(b).all(|(x, y)| self.fold(*x) == self.fold(*y))
    }

    /// NTFS collation, simplified to upcased code-unit order (enough for sorted index walks).
    pub fn cmp_name(&self, a: &[u16], b: &[u16]) -> Ordering {
        let mut i = 0;
        loop {
            match (a.get(i), b.get(i)) {
                (None, None) => return Ordering::Equal,
                (None, Some(_)) => return Ordering::Less,
                (Some(_), None) => return Ordering::Greater,
                (Some(x), Some(y)) => {
                    let (fx, fy) = (self.fold(*x), self.fold(*y));
                    match fx.cmp(&fy) {
                        Ordering::Equal => i += 1,
                        other => return other,
                    }
                }
            }
        }
    }

    /// Build a table for a volume we format ourselves (`mkfs`).
    ///
    /// This is an approximation of the Windows table built from Rust's Unicode uppercase
    /// mapping. It is only used for images we create; every mount reads the real table from disk.
    pub fn synthesize() -> Self {
        let mut table = Vec::with_capacity(65_536);
        for c in 0u32..65_536 {
            let folded = match char::from_u32(c) {
                Some(ch) => {
                    let mut it = ch.to_uppercase();
                    match (it.next(), it.next()) {
                        (Some(up), None) => up as u32,
                        _ => c,
                    }
                }
                None => c,
            };
            table.push(if folded <= 0xFFFF {
                folded as u16
            } else {
                c as u16
            });
        }
        Self { table }
    }

    pub fn to_bytes(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(TABLE_BYTES);
        for c in &self.table {
            out.extend_from_slice(&c.to_le_bytes());
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn folds_ascii_and_keeps_unknown_units() {
        let up = UpCase::synthesize();
        assert_eq!(up.fold(b'a' as u16), b'A' as u16);
        assert_eq!(up.fold(0x0A00), 0x0A00); // Gurmukhi letter: no case, stays put
        assert!(up.eq_name(&['r' as u16, 'E' as u16], &['R' as u16, 'e' as u16]));
        assert!(!up.eq_name(&['a' as u16], &['a' as u16, 'b' as u16]));
    }

    #[test]
    fn collation_sorts_case_insensitively() {
        let up = UpCase::synthesize();
        use std::cmp::Ordering;
        assert_eq!(up.cmp_name(&['a' as u16], &['B' as u16]), Ordering::Less);
        assert_eq!(up.cmp_name(&['b' as u16], &['B' as u16]), Ordering::Equal);
    }

    #[test]
    fn rejects_short_table() {
        assert!(matches!(
            UpCase::from_bytes(&[0u8; 100]),
            Err(Error::Corrupt(_))
        ));
    }
}
