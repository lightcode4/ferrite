//! `$LogFile`: the Windows log, described and created but never replayed.
//!
//! The log is a ring of 4 KiB pages guarded by update-sequence arrays. Its first two pages are
//! restart pages (`RSTR`), each holding a restart area and one client record per writer. Windows
//! writes `NTFS` as the client name. The real volume this was measured against
//! (`docs/witness.md`) has exactly that shape: two `RSTR` pages, `restart_area_offset 0x30`,
//! `record_length 48`, `log_page_data_offset 0x40`, one client at `+0x70`.
//!
//! What we do with it:
//!
//! * **Read** enough to say whether a volume's log is empty, holds records someone else must
//!   replay, or cannot be understood at all — which is a different answer from "the file has a
//!   size" (F-610).
//! * **Write** a clean one at format time, because Paragon's `chkntfs` refused every volume we
//!   made with `Failed to load NTFS journal`, and a real NTFS driver refuses to mount a volume
//!   whose log it cannot load.
//!
//! Replay is not implemented, and the log we write says so honestly: every LSN is zero, which is
//! the state Windows leaves a freshly formatted volume in.

/// The page size NTFS fixes in the restart page (`system_page_size`).
pub const PAGE: usize = 4096;

/// The log a fresh volume gets: 64 pages, the smallest size Windows' own tools treat as a log
/// (real volumes use 64 MiB; nothing in the format ties the size to the volume).
pub const DEFAULT_BYTES: u64 = 64 * PAGE as u64;

/// What a volume's log says about the session that last touched it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    /// Usable and holding nothing: a fresh format, or a session that flushed and closed.
    Empty,
    /// Holds records that only an NTFS driver can replay.
    NeedsReplay,
    /// Not a log we can read (missing or damaged restart pages).
    Unreadable,
}

impl State {
    pub fn as_str(self) -> &'static str {
        match self {
            State::Empty => "empty",
            State::NeedsReplay => "needs replay",
            State::Unreadable => "unreadable",
        }
    }
}

/// One `RSTR` page, after its update-sequence array has been undone.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RestartPage {
    pub current_lsn: i64,
    pub log_clients: u16,
    pub client_free_list: u16,
    pub client_in_use_list: u16,
    pub flags: u16,
    pub seq_number_bits: u32,
    pub restart_area_length: u16,
    pub client_array_offset: u16,
    pub file_size: i64,
    pub last_lsn_data_length: u32,
    pub record_length: u16,
    pub log_page_data_offset: u16,
    pub restart_log_open_count: u32,
    pub oldest_lsn: i64,
    pub client_restart_lsn: i64,
    pub client_name: String,
}

fn u16le(b: &[u8], o: usize) -> u16 {
    u16::from_le_bytes([b[o], b[o + 1]])
}

fn u32le(b: &[u8], o: usize) -> u32 {
    u32::from_le_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]])
}

fn i64le(b: &[u8], o: usize) -> i64 {
    let mut v = [0u8; 8];
    v.copy_from_slice(&b[o..o + 8]);
    i64::from_le_bytes(v)
}

/// Undo the update-sequence array and parse the page.
///
/// The array is the fixup NTFS uses on every multi-sector structure: `usa_count - 1` numbers in
/// the header replace the last two bytes of each 512-byte sector, and each replacement must still
/// hold the page's sequence number. A page that does not is a torn write and is not parsed.
fn parse_restart_page(page: &[u8]) -> Option<RestartPage> {
    if page.len() < PAGE || &page[..4] != b"RSTR" {
        return None;
    }
    let usa_ofs = u16le(page, 4) as usize;
    let usa_count = u16le(page, 6) as usize;
    if usa_count < 2 || usa_ofs + usa_count * 2 > page.len() {
        return None;
    }
    let sequence = u16le(page, usa_ofs);
    // The array has one entry per sector plus the sequence number, so the sector size is implied
    // by its length — a page does not record it, and 4096-byte-sector volumes exist (F-610).
    let sector = PAGE / (usa_count - 1);
    if !(512..=PAGE).contains(&sector) || PAGE % sector != 0 {
        return None;
    }
    let mut fixed = page[..PAGE].to_vec();
    for i in 1..usa_count {
        let end = i * sector;
        if end > PAGE {
            return None;
        }
        if u16le(&fixed, end - 2) != sequence {
            return None;
        }
        let from = usa_ofs + i * 2;
        let (a, b) = (fixed[from], fixed[from + 1]);
        fixed[end - 2..end].copy_from_slice(&[a, b]);
    }

    let ra = u16le(&fixed, 0x18) as usize;
    if ra + 0x2C > PAGE {
        return None;
    }
    let r = &fixed[ra..];
    let mut out = RestartPage {
        current_lsn: i64le(r, 0),
        log_clients: u16le(r, 8),
        client_free_list: u16le(r, 10),
        client_in_use_list: u16le(r, 12),
        flags: u16le(r, 14),
        seq_number_bits: u32le(r, 16),
        // The restart area is 48 bytes up to `restart_log_open_count`; the two length fields are
        // 16-bit, which is why they share one word with the offsets that follow them.
        restart_area_length: u16le(r, 20),
        client_array_offset: u16le(r, 22),
        file_size: i64le(r, 24),
        last_lsn_data_length: u32le(r, 32),
        record_length: u16le(r, 36),
        log_page_data_offset: u16le(r, 38),
        restart_log_open_count: u32le(r, 40),
        ..Default::default()
    };

    // The client record the in-use list points at. A log with no client in use still has one
    // record to read (the empty log of a fresh format), so the first slot is used as a fallback.
    let slot = if out.client_in_use_list == 0xFFFF {
        0
    } else {
        out.client_in_use_list as usize
    };
    let co = ra + out.client_array_offset as usize + slot * out.record_length.max(0x30) as usize;
    if co + 0x60 <= PAGE {
        let c = &fixed[co..];
        out.oldest_lsn = i64le(c, 0);
        out.client_restart_lsn = i64le(c, 8);
        let name_len = u32le(c, 28) as usize;
        if name_len % 2 == 0 && name_len <= 0x40 && co + 32 + name_len <= PAGE {
            out.client_name = c[32..32 + name_len]
                .chunks(2)
                .map(|w| char::from_u32(u16le(w, 0) as u32).unwrap_or('?'))
                .collect();
        }
    }
    Some(out)
}

/// Read the first restart page of a log image.
pub fn first_page(log: &[u8]) -> Option<RestartPage> {
    parse_restart_page(log)
}

/// What state the log is in, from its own pages rather than its size (F-610).
pub fn state(log: &[u8]) -> State {
    let Some(page) = parse_restart_page(log) else {
        return State::Unreadable;
    };
    if page.file_size <= 0 || page.log_clients == 0 {
        return State::Unreadable;
    }
    if page.current_lsn == 0 && page.oldest_lsn == 0 && page.client_restart_lsn == 0 {
        return State::Empty;
    }
    State::NeedsReplay
}

/// Build a clean log: two restart pages, one client called `NTFS`, every LSN zero.
///
/// Every field here was read off a volume Windows formatted (`docs/witness.md`), including the
/// ones that look arbitrary: `restart_area_length 0xE0` with the client array at `+0x40`,
/// `record_length 48`, and log data starting `0x40` bytes into a page.
pub fn build(size: u64, sector_size: u32) -> Vec<u8> {
    let size = size.max(2 * PAGE as u64);
    let mut log = vec![0u8; size as usize];
    let page = restart_page(size, sector_size);
    log[..PAGE].copy_from_slice(&page);
    log[PAGE..2 * PAGE].copy_from_slice(&page);
    log
}

fn restart_page(size: u64, sector_size: u32) -> Vec<u8> {
    let sector = sector_size.clamp(512, PAGE as u32) as usize;
    let mut p = vec![0u8; PAGE];
    p[..4].copy_from_slice(b"RSTR");
    let usa_ofs = 0x1Eu16;
    let usa_count = (PAGE / sector + 1) as u16;
    p[4..6].copy_from_slice(&usa_ofs.to_le_bytes());
    p[6..8].copy_from_slice(&usa_count.to_le_bytes());
    // chkdsk_lsn = 0: nothing to check, because nothing has been logged.
    p[0x10..0x14].copy_from_slice(&(PAGE as u32).to_le_bytes());
    p[0x14..0x18].copy_from_slice(&(PAGE as u32).to_le_bytes());
    p[0x18..0x1A].copy_from_slice(&0x30u16.to_le_bytes());
    p[0x1A..0x1C].copy_from_slice(&1u16.to_le_bytes()); // minor version
    p[0x1C..0x1E].copy_from_slice(&1u16.to_le_bytes()); // major version

    let ra = 0x30usize;
    let r = &mut p[ra..];
    r[0..8].copy_from_slice(&0i64.to_le_bytes()); // current_lsn
    r[8..10].copy_from_slice(&1u16.to_le_bytes()); // one client
    r[10..12].copy_from_slice(&0xFFFFu16.to_le_bytes()); // no free client
    r[12..14].copy_from_slice(&0u16.to_le_bytes()); // client 0 is in use
    r[14..16].copy_from_slice(&0u16.to_le_bytes()); // flags
    r[16..20].copy_from_slice(&40u32.to_le_bytes()); // sequence-number bits
    r[20..22].copy_from_slice(&0xE0u16.to_le_bytes()); // restart area length
    r[22..24].copy_from_slice(&0x40u16.to_le_bytes()); // client array offset
    r[24..32].copy_from_slice(&(size as i64).to_le_bytes()); // file_size
    r[32..36].copy_from_slice(&0u32.to_le_bytes()); // last_lsn_data_length
    r[36..38].copy_from_slice(&48u16.to_le_bytes()); // record_length
    r[38..40].copy_from_slice(&0x40u16.to_le_bytes()); // log_page_data_offset
    r[40..44].copy_from_slice(&1u32.to_le_bytes()); // restart_log_open_count

    // The client record, named the way Windows names it.
    let c = &mut p[ra + 0x40..];
    c[0..8].copy_from_slice(&0i64.to_le_bytes()); // oldest_lsn
    c[8..16].copy_from_slice(&0i64.to_le_bytes()); // client_restart_lsn
    c[16..18].copy_from_slice(&0xFFFFu16.to_le_bytes()); // prev
    c[18..20].copy_from_slice(&0xFFFFu16.to_le_bytes()); // next
    c[20..22].copy_from_slice(&0u16.to_le_bytes()); // sequence number
    let name: Vec<u16> = "NTFS".encode_utf16().collect();
    c[28..32].copy_from_slice(&((name.len() * 2) as u32).to_le_bytes());
    for (i, u) in name.iter().enumerate() {
        c[32 + i * 2..34 + i * 2].copy_from_slice(&u.to_le_bytes());
    }

    // Update-sequence array: the sequence number replaces the last two bytes of every sector.
    let sequence: u16 = 1;
    p[usa_ofs as usize..usa_ofs as usize + 2].copy_from_slice(&sequence.to_le_bytes());
    let mut sectors = PAGE / sector;
    while sectors > 0 {
        let end = sectors * sector;
        p[end - 2..end].copy_from_slice(&sequence.to_le_bytes());
        let slot = usa_ofs as usize + sectors * 2;
        // The original bytes were zero, and the array says so.
        p[slot..slot + 2].copy_from_slice(&0u16.to_le_bytes());
        sectors -= 1;
    }
    p
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A log we write must read back as empty, and its restart page must carry what a real one
    /// carries: two `RSTR` pages, `record_length 48`, a client called `NTFS` (F-610).
    #[test]
    fn t_610_a_fresh_log_reads_back_empty_and_shaped_like_windows() {
        let log = build(DEFAULT_BYTES, 512);
        assert_eq!(log.len(), 64 * PAGE);
        assert_eq!(&log[..4], b"RSTR");
        assert_eq!(&log[PAGE..PAGE + 4], b"RSTR");
        assert_eq!(state(&log), State::Empty);

        let page = first_page(&log).expect("the page parses");
        assert_eq!(page.record_length, 48);
        assert_eq!(page.restart_area_length, 0xE0);
        assert_eq!(page.client_array_offset, 0x40);
        assert_eq!(page.log_page_data_offset, 0x40);
        assert_eq!(page.file_size, DEFAULT_BYTES as i64);
        assert_eq!(page.log_clients, 1);
        assert_eq!(page.client_name, "NTFS");
        assert_eq!(page.current_lsn, 0);
    }

    /// A log with records in it is not empty, and a log that is not one is not guessable.
    #[test]
    fn t_610_a_log_that_holds_records_or_garbage_is_not_called_empty() {
        let mut busy = build(DEFAULT_BYTES, 512);
        // current_lsn lives at restart_area_offset + 0: a non-zero value means records to replay.
        busy[0x30..0x38].copy_from_slice(&0x1900_1AB4i64.to_le_bytes());
        assert_eq!(state(&busy), State::NeedsReplay);

        let zeros = vec![0u8; 4096];
        assert_eq!(state(&zeros), State::Unreadable);
        assert_eq!(state(&[]), State::Unreadable);

        // A torn page: the last two bytes of sector 0 no longer hold the sequence number.
        let mut torn = build(DEFAULT_BYTES, 512);
        torn[510..512].copy_from_slice(&0xDEADu16.to_le_bytes());
        assert_eq!(state(&torn), State::Unreadable);
    }

    /// Real volumes are formatted with 4 KiB sectors too; the array then has two entries.
    #[test]
    fn t_610_the_update_sequence_array_follows_the_sector_size() {
        let log = build(DEFAULT_BYTES, 4096);
        assert_eq!(state(&log), State::Empty);
        let page = first_page(&log).expect("the page parses");
        assert_eq!(page.client_name, "NTFS");
    }
}
