//! XDR, the encoding NFS speaks (RFC 4506).
//!
//! Only the shapes NFSv3 uses, and deliberately total: a decode reads from a slice, returns
//! `None` on a short read and never panics. Every count in the wire format is attacker-controlled
//! — a client can claim a 4 GiB opaque — so lengths are checked against the bytes actually present
//! before anything is allocated (INV-4: nothing that can panic, and nothing that trusts a length).

/// Big-endian reader over a borrowed buffer.
pub struct Reader<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl<'a> Reader<'a> {
    pub fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, at: 0 }
    }

    /// The bytes from the cursor on. For diagnostics only.
    pub fn raw(&self) -> &'a [u8] {
        self.bytes.get(self.at..).unwrap_or_default()
    }

    pub fn left(&self) -> usize {
        self.bytes.len().saturating_sub(self.at)
    }

    fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        let end = self.at.checked_add(n)?;
        let slice = self.bytes.get(self.at..end)?;
        self.at = end;
        Some(slice)
    }

    pub fn u32(&mut self) -> Option<u32> {
        let b = self.take(4)?;
        Some(u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
    }

    pub fn i32(&mut self) -> Option<i32> {
        self.u32().map(|v| v as i32)
    }

    pub fn u64(&mut self) -> Option<u64> {
        let hi = u64::from(self.u32()?);
        let lo = u64::from(self.u32()?);
        Some((hi << 32) | lo)
    }

    pub fn bool(&mut self) -> Option<bool> {
        self.u32().map(|v| v != 0)
    }

    /// A failed read leaves the cursor where it was, so a caller can try another shape without
    /// having consumed half a header.
    fn rewound<T>(&mut self, f: impl FnOnce(&mut Self) -> Option<T>) -> Option<T> {
        let start = self.at;
        let out = f(self);
        if out.is_none() {
            self.at = start;
        }
        out
    }

    /// Variable-length opaque, padded to four bytes. The length is checked against what is left
    /// *before* a slice is taken, so a claimed 2^32-1 length costs nothing.
    pub fn opaque(&mut self) -> Option<&'a [u8]> {
        self.rewound(|r| r.opaque_inner())
    }

    fn opaque_inner(&mut self) -> Option<&'a [u8]> {
        let len = self.u32()? as usize;
        let padded = len.checked_add(3)? & !3;
        let raw = self.take(padded)?;
        raw.get(..len)
    }

    /// Fixed-length opaque, e.g. an NFS file handle of known size.
    pub fn fixed(&mut self, n: usize) -> Option<&'a [u8]> {
        self.rewound(|r| r.fixed_inner(n))
    }

    fn fixed_inner(&mut self, n: usize) -> Option<&'a [u8]> {
        let padded = n.checked_add(3)? & !3;
        let raw = self.take(padded)?;
        raw.get(..n)
    }

    pub fn string(&mut self) -> Option<String> {
        let bytes = self.opaque()?;
        // NFSv3 names are UTF-8 by fiat on macOS clients; a client that sends something else gets a
        // decode failure rather than a lossy name (INV-6).
        String::from_utf8(bytes.to_vec()).ok()
    }
}

/// Big-endian writer, appended into a `Vec`.
pub struct Writer {
    pub bytes: Vec<u8>,
}

impl Default for Writer {
    fn default() -> Self {
        Self::new()
    }
}

impl Writer {
    pub fn new() -> Self {
        Self { bytes: Vec::new() }
    }

    pub fn with_capacity(n: usize) -> Self {
        Self {
            bytes: Vec::with_capacity(n),
        }
    }

    pub fn u32(&mut self, v: u32) -> &mut Self {
        self.bytes.extend_from_slice(&v.to_be_bytes());
        self
    }

    pub fn i32(&mut self, v: i32) -> &mut Self {
        self.u32(v as u32)
    }

    pub fn u64(&mut self, v: u64) -> &mut Self {
        self.u32((v >> 32) as u32).u32(v as u32)
    }

    pub fn bool(&mut self, v: bool) -> &mut Self {
        self.u32(u32::from(v))
    }

    pub fn opaque(&mut self, v: &[u8]) -> &mut Self {
        self.u32(v.len() as u32).raw_padded(v)
    }

    pub fn raw_padded(&mut self, v: &[u8]) -> &mut Self {
        self.bytes.extend_from_slice(v);
        while self.bytes.len() % 4 != 0 {
            self.bytes.push(0);
        }
        self
    }

    pub fn string(&mut self, v: &str) -> &mut Self {
        self.opaque(v.as_bytes())
    }
}

/// A reply body that is nothing but one status word, e.g. `NFS3ERR_NOTSUPP`.
pub fn code(status: u32) -> Vec<u8> {
    let mut w = Writer::with_capacity(4);
    w.u32(status);
    w.bytes
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_every_shape() {
        let mut w = Writer::new();
        w.u32(0xdead_beef).u64(0x0102_0304_0506_0708).bool(true);
        w.opaque(b"ab").string("hello").i32(-1);
        let mut r = Reader::new(&w.bytes);
        assert_eq!(r.u32(), Some(0xdead_beef));
        assert_eq!(r.u64(), Some(0x0102_0304_0506_0708));
        assert_eq!(r.bool(), Some(true));
        assert_eq!(r.opaque(), Some(&b"ab"[..]));
        assert_eq!(r.string().as_deref(), Some("hello"));
        assert_eq!(r.i32(), Some(-1));
        assert_eq!(r.left(), 0);
    }

    #[test]
    fn a_claimed_length_cannot_outrun_the_buffer() {
        // 0xffff_ffff bytes claimed, four present. Must be `None`, not an allocation.
        let bytes = [0xff, 0xff, 0xff, 0xff, 0, 0, 0, 0];
        let mut r = Reader::new(&bytes);
        assert_eq!(r.opaque(), None);
        assert_eq!(r.left(), 8, "a failed read does not consume");
    }

    #[test]
    fn padding_is_written_and_skipped() {
        let mut w = Writer::new();
        w.string("abc").u32(7);
        assert_eq!(w.bytes, vec![0, 0, 0, 3, b'a', b'b', b'c', 0, 0, 0, 0, 7]);
        let mut r = Reader::new(&w.bytes);
        assert_eq!(r.string().as_deref(), Some("abc"));
        assert_eq!(r.u32(), Some(7));
    }

    #[test]
    fn bad_utf8_is_refused_rather_than_mangled() {
        let mut w = Writer::new();
        w.opaque(&[0xff, 0xfe]);
        let mut r = Reader::new(&w.bytes);
        assert_eq!(r.string(), None);
    }
}
