//! The volume an outsider reads: three header conventions only an outside driver could find.
//!
//! Every test in the tree before this one asked ferrite_core what it thought of its own bytes, so a
//! convention read the same way on both sides cancelled out. The Sleuth Kit (TSK) — a separate NTFS
//! implementation used by forensic tools — reads the same bytes with no agreement to make, and it
//! found three defects in an hour (F-631, F-632, F-633):
//!
//! * `$VOLUME_INFORMATION` was written with the version at byte 0. TSK answers "unknown version:
//!   0.0" and refuses the whole volume; worse, the dirty flag lived at byte 4, which Windows leaves
//!   as padding, so a volume Windows left dirty would have read as clean.
//! * The index header's `index_length` counts the header itself, not just the entries, so every
//!   directory this crate wrote held fewer names than any other reader could see.
//! * A created directory carried the "in use" bit in its record header but not the "directory" bit,
//!   so TSK read it as a file and refused to open it as a directory.
//!
//! These tests pin the bytes an outsider looks at, because our own reader agreed with us.

use std::sync::Arc;

use ferrite_core::Volume;
use ferrite_core::attr::{ATTR_VOLUME_INFORMATION, VOLINFO_FLAGS, VOLINFO_MAJOR, VOLINFO_MINOR};
use ferrite_core::blockdev::{BlockDevice, MemDevice};
use ferrite_core::mft::{RECORD_FLAG_DIRECTORY, RECORD_FLAG_IN_USE};
use ferrite_core::mkfs::{self, ImageOptions, Node};
use ferrite_core::write::Writer;

fn image_with(tree: Vec<Node>, size_bytes: u64) -> Vec<u8> {
    mkfs::build(&ImageOptions {
        tree,
        size_bytes,
        index_growth_room: true,
        ..ImageOptions::default()
    })
    .expect("image")
}

fn open_rw(bytes: Vec<u8>) -> (Arc<dyn BlockDevice>, Volume, std::path::PathBuf) {
    let dev: Arc<dyn BlockDevice> = Arc::new(MemDevice::new(bytes));
    let dir = std::env::temp_dir().join(format!(
        "ferrite-witness-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    let vol = Volume::open_rw(
        dev.clone(),
        Arc::new(ferrite_core::txn::Wal::open(&dir).expect("wal")),
    )
    .expect("open");
    (dev, vol, dir)
}

fn read(dev: &Arc<dyn BlockDevice>, offset: u64, len: usize) -> Vec<u8> {
    let mut buf = vec![0u8; len];
    dev.read_at(offset, &mut buf).expect("read");
    buf
}

/// Every byte of the device, so a test can look for a magic number without the engine's help.
fn snapshot(dev: &Arc<dyn BlockDevice>) -> Vec<u8> {
    let mut out = Vec::new();
    loop {
        let mut buf = vec![0u8; 1 << 20];
        let got = match dev.read_at(out.len() as u64, &mut buf) {
            Ok(()) => buf.len(),
            Err(_) => break,
        };
        if got == 0 {
            break;
        }
        out.extend_from_slice(&buf);
        if out.len() >= dev.len() as usize {
            break;
        }
    }
    out
}

/// `$VOLUME_INFORMATION`'s resident value from `$Volume` (record 3), read off the device.
fn volume_info_value(dev: &Arc<dyn BlockDevice>, vol: &Volume) -> Vec<u8> {
    let record = vol.info().expect("info");
    let offset = record.mft_lcn * vol.cluster_size() as u64 + 3 * vol.record_size() as u64;
    let mut rec = read(dev, offset, vol.record_size() as usize);
    // Undo the update sequence array so the attribute bytes are contiguous.
    let usa_off = u16::from_le_bytes([rec[4], rec[5]]) as usize;
    let usa_cnt = u16::from_le_bytes([rec[6], rec[7]]) as usize;
    let sector = vol.sector_size() as usize;
    for i in 1..usa_cnt {
        let end = i * sector;
        let saved = rec[usa_off + i * 2..usa_off + i * 2 + 2].to_vec();
        rec[end - 2..end].copy_from_slice(&saved);
    }
    let mut off = u16::from_le_bytes([rec[0x14], rec[0x15]]) as usize;
    while off + 8 <= rec.len() {
        let ty = u32::from_le_bytes(rec[off..off + 4].try_into().unwrap());
        if ty == 0xFFFF_FFFF {
            break;
        }
        let len = u32::from_le_bytes(rec[off + 4..off + 8].try_into().unwrap()) as usize;
        if ty == ATTR_VOLUME_INFORMATION {
            let vlen = u32::from_le_bytes(rec[off + 16..off + 20].try_into().unwrap()) as usize;
            let voff = u16::from_le_bytes([rec[off + 20], rec[off + 21]]) as usize;
            return rec[off + voff..off + voff + vlen].to_vec();
        }
        off += len;
    }
    panic!("$Volume has no $VOLUME_INFORMATION");
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

/// T-631 (F-631): the version sits where Windows puts it, and the dirty bit is not in padding.
#[test]
fn t_631_the_volume_information_is_where_windows_puts_it() {
    let bytes = image_with(vec![Node::file("seed.txt", "seed")], 32 * 1024 * 1024);
    let (dev, vol, dir) = open_rw(bytes);

    let value = volume_info_value(&dev, &vol);
    assert!(
        value.len() >= 12,
        "$VOLUME_INFORMATION must be at least 12 bytes, got {}",
        value.len()
    );
    assert_eq!(value[VOLINFO_MAJOR], 3, "major version");
    assert_eq!(value[VOLINFO_MINOR], 1, "minor version");
    assert_eq!(
        u16::from_le_bytes([value[VOLINFO_FLAGS], value[VOLINFO_FLAGS + 1]]),
        0,
        "a freshly formatted volume is not dirty"
    );
    assert_eq!(
        &value[..VOLINFO_MAJOR],
        &[0u8; VOLINFO_MAJOR],
        "the eight bytes before the version are reserved, and TSK reads byte 0 as the version"
    );
    assert!(!vol.info().expect("info").dirty);

    // The bit the engine sets has to be the bit Windows reads.
    vol.set_dirty(true).expect("set dirty");
    let value = volume_info_value(&dev, &vol);
    assert_eq!(
        u16::from_le_bytes([value[VOLINFO_FLAGS], value[VOLINFO_FLAGS + 1]]) & 1,
        1,
        "VOLUME_DIRTY is bit 0 of the flags at +10"
    );
    assert_eq!(
        u16::from_le_bytes([value[4], value[5]]),
        0,
        "nothing may be written where Windows keeps padding"
    );
    assert!(
        vol.info().expect("info").dirty,
        "the engine reads its own bit"
    );
    vol.set_dirty(false).expect("clear dirty");
    assert!(!vol.info().expect("info").dirty);
    let _ = std::fs::remove_dir_all(dir);
}

/// T-632 (F-632): a directory of a hundred names is a B-tree, and its headers use Windows' arithmetic.
#[test]
fn t_632_the_index_headers_count_their_own_header() {
    let bytes = image_with(vec![Node::file("seed.txt", "seed")], 64 * 1024 * 1024);
    let (dev, vol, dir) = open_rw(bytes);
    {
        let writer = Writer::new(&vol);
        writer.create_dir("/", "many").expect("mkdir");
        for i in 1..=120 {
            writer
                .create_file("/many", &format!("n{i}.txt"), b"written through ferrite\n")
                .expect("create");
        }
        vol.sync().ok();
    }

    let dump = snapshot(&dev);
    let block = vol.index_block_size() as usize;
    let mut blocks = 0usize;
    let mut at = 0usize;
    while let Some(found) = find(&dump[at..], b"INDX") {
        let start = at + found;
        if start % 512 == 0 && start + 0x28 <= dump.len() {
            let begin = u32::from_le_bytes(dump[start + 0x18..start + 0x1C].try_into().unwrap());
            let len = u32::from_le_bytes(dump[start + 0x1C..start + 0x20].try_into().unwrap());
            let alloc = u32::from_le_bytes(dump[start + 0x20..start + 0x24].try_into().unwrap());
            assert_eq!(
                alloc as usize,
                block - 0x18,
                "a block's allocated size is the block minus the INDEX_HEADER"
            );
            assert!(
                len >= begin && (len as usize) <= block,
                "index_length ({len:#x}) starts after the entries offset and ends inside the block"
            );
            assert_eq!(
                ((len - begin) as usize) % 8,
                0,
                "the entries area is 8-byte aligned"
            );
            blocks += 1;
        }
        at = start + 4;
    }
    assert!(
        blocks >= 2,
        "120 names must spill into more than one block, saw {blocks}"
    );

    // And every name is still there — fixing the arithmetic must not lose one.
    let entries = vol.list("/many").expect("list");
    for i in 1..=120 {
        let name = format!("n{i}.txt");
        assert!(
            entries.iter().any(|e| e.name == name),
            "{name} missing after the header fix"
        );
    }
    assert_eq!(entries.len(), 120, "no duplicates, no losses");
    let _ = std::fs::remove_dir_all(dir);
}

/// T-633 (F-633): a directory's record header says directory, not just "in use".
#[test]
fn t_633_a_created_directory_says_it_is_one_in_the_record_header() {
    let bytes = image_with(vec![Node::file("seed.txt", "seed")], 32 * 1024 * 1024);
    let (dev, vol, dir) = open_rw(bytes);
    let number = {
        let writer = Writer::new(&vol);
        writer.create_dir("/", "folder").expect("mkdir")
    };
    let offset = vol.info().expect("info").mft_lcn * vol.cluster_size() as u64
        + number * vol.record_size() as u64;
    let raw = read(&dev, offset, vol.record_size() as usize);
    let flags = u16::from_le_bytes([raw[0x16], raw[0x17]]);
    assert_eq!(
        flags & RECORD_FLAG_IN_USE,
        RECORD_FLAG_IN_USE,
        "the record is in use"
    );
    assert_eq!(
        flags & RECORD_FLAG_DIRECTORY,
        RECORD_FLAG_DIRECTORY,
        "the record header's directory bit is what TSK, Windows and ntfs-3g read instead of guessing"
    );
    let entry = vol.lookup("/folder").expect("lookup");
    assert!(entry.is_dir, "the engine reads it as a directory too");
    let _ = std::fs::remove_dir_all(dir);
}

/// T-634 (F-634): a separator is a copy of a real entry, so it carries that entry's record number.
///
/// Both writers that know the format do it this way: ntfs-3g's `ntfs_ih_insert` duplicates the
/// median entry and grows it by a VCN, and Windows promotes the same way. Ours wrote reference 0,
/// an invented marker our own reader then depended on — so the reader was changed with it: a key
/// that points at a child block is a copy, whichever reference it carries.
#[test]
fn t_634_a_separator_carries_the_record_it_copies() {
    let bytes = image_with(vec![Node::file("seed.txt", "seed")], 64 * 1024 * 1024);
    let (_dev, vol, dir) = open_rw(bytes);
    let writer = Writer::new(&vol);
    writer.create_dir("/", "many").expect("mkdir");
    for i in 1..=120 {
        writer
            .create_file("/many", &format!("n{i}.txt"), b"copy\n")
            .expect("create");
    }
    let root_record = vol.lookup("/many").expect("lookup").record;
    let rec = vol.record(root_record).expect("record");
    let value = match &rec
        .index_attr(ferrite_core::attr::ATTR_INDEX_ROOT)
        .expect("index root")
        .expect("present")
        .value
    {
        ferrite_core::attr::Value::Resident(v) => *v,
        ferrite_core::attr::Value::NonResident(_) => panic!("$INDEX_ROOT must be resident"),
    };
    let entries = ferrite_core::index::parse_block(value, ferrite_core::index::ROOT_HEADER_OFF)
        .expect("parse root");
    let separators: Vec<_> = entries
        .iter()
        .filter(|e| !e.is_last && e.child_vcn.is_some())
        .collect();
    assert!(
        separators.len() >= 2,
        "120 names should have spilled into several blocks, got {} separators",
        separators.len()
    );
    for sep in &separators {
        assert_ne!(
            sep.file_ref, 0,
            "a separator with no record is a ghost name"
        );
        let owner = vol.record(sep.file_ref).expect("separator's record");
        let name = owner.file_name().expect("name parse").unwrap_or_else(|| {
            panic!(
                "separator {:?} names record {}, which has no file name",
                String::from_utf16_lossy(&sep.name.name),
                sep.file_ref
            )
        });
        assert_eq!(
            name.name, sep.name.name,
            "the record a separator points at carries the separator's name"
        );
        // And the block it points at really does end with that key.
        let block = vol
            .read_indx(root_record, sep.child_vcn.expect("child"))
            .expect("block");
        let keys = ferrite_core::index::parse_block(&block, ferrite_core::index::INDX_HEADER_OFF)
            .expect("parse block");
        let last = keys
            .iter()
            .rev()
            .find(|k| !k.is_last)
            .expect("block has keys");
        assert_eq!(
            last.file_ref, sep.file_ref,
            "separator copies the block's last key"
        );
        assert_eq!(
            last.name.name, sep.name.name,
            "separator copies the block's last key"
        );
    }
    // Reading still sees each name once, through the separator level.
    let listed = vol.list("/many").expect("list");
    assert_eq!(listed.len(), 120);
    let _ = std::fs::remove_dir_all(dir);
}
