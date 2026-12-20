//! Temporary diagnostic: dump record 0's attribute chain from a freshly built image.
//! `cargo run -p ferrite-core --example dump`

use ferrite_core::attr;
use ferrite_core::boot::BootSector;
use ferrite_core::mkfs::{self, ImageOptions};
use ferrite_core::mft::Record;

fn main() {
    let bytes = mkfs::build(&ImageOptions::default()).expect("build");
    let boot = BootSector::parse(&bytes[..512]).expect("boot");
    let off = (boot.mft_lcn * boot.cluster_size() as u64) as usize;
    let rec_size = boot.mft_record_size().expect("rec size") as usize;
    println!("mft_lcn={} off={:#x} rec_size={rec_size} cluster={}", boot.mft_lcn, off, boot.cluster_size());

    let raw = &bytes[off..off + rec_size];
    println!("hdr: {:02x?}", &raw[..0x40]);
    let attrs_off = u16::from_le_bytes([raw[0x14], raw[0x15]]) as usize;
    let used = u32::from_le_bytes(raw[0x18..0x1C].try_into().map(|b| b).expect("used"));
    println!("attrs_off={attrs_off:#x} used={used:#x}");

    let mut p = attrs_off;
    while p + 8 <= used as usize {
        let t = u32::from_le_bytes(raw[p..p + 4].try_into().expect("t"));
        let l = u32::from_le_bytes(raw[p + 4..p + 8].try_into().expect("l"));
        println!("  attr at {p:#x}: type={t:#x} len={l}");
        if t == attr::ATTR_END || l < 8 {
            break;
        }
        p += l as usize;
    }

    let rec = Record::parse(raw.to_vec(), 0, boot.bytes_per_sector as u32).expect("parse record");
    println!("record parsed: used={} dir={}", rec.used_size, rec.is_dir());
    match rec.attributes() {
        Ok(list) => {
            println!("attributes: {}", list.len());
            for a in &list {
                println!(
                    "  type={:#x} name={:?} size={}",
                    a.type_code,
                    a.name,
                    a.stream_size()
                );
            }
        }
        Err(e) => println!("attribute parse error: {e}"),
    }
}
