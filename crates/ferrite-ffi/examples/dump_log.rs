//! Debug aid: show how a real volume lays out `$LogFile`.
//! `cargo run -p ferrite-ffi --example dump_log -- /dev/disk6s1`
use ferrite_core::blockdev::FileDevice;
use ferrite_core::volume::Volume;

fn u16le(b: &[u8], o: usize) -> u16 {
    u16::from_le_bytes([b[o], b[o + 1]])
}
fn u32le(b: &[u8], o: usize) -> u32 {
    u32::from_le_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]])
}
fn u64le(b: &[u8], o: usize) -> u64 {
    let mut v = [0u8; 8];
    v.copy_from_slice(&b[o..o + 8]);
    u64::from_le_bytes(v)
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let path = &args[1];
    let dev = match FileDevice::open_device(path, false) {
        Ok(d) => d,
        Err(_) => {
            let f = ferrite_ffi::device_open::authorized_file(path, false).unwrap();
            FileDevice::from_file(f, false).unwrap()
        }
    };
    let vol = Volume::open(std::sync::Arc::new(dev)).unwrap();
    let rec = vol.record(2).unwrap();
    for a in rec.attributes().unwrap() {
        if a.type_code == 0x80 {
            println!(
                "$LogFile $DATA: resident={} name={:?}",
                !matches!(a.value, ferrite_core::attr::Value::NonResident(_)),
                a.name
            );
            if let ferrite_core::attr::Value::NonResident(nr) = &a.value {
                println!(
                    "  data_size={} alloc_size={} runs={:?}",
                    nr.data_size,
                    nr.alloc_size,
                    nr.runs.iter().take(4).collect::<Vec<_>>()
                );
            }
        }
    }
    let data = vol.attr_bytes(&rec.attr(0x80).unwrap().unwrap()).unwrap();
    println!("read {} bytes; first 24: {:02x?}", data.len(), &data[..24]);
    println!(
        "journal::state -> {:?}",
        ferrite_core::journal::state(&data)
    );
    for (label, off) in [("last page", data.len() - 4096), ("page 2", 8192)] {
        println!(
            "{label} at {off}: {:?}",
            String::from_utf8_lossy(&data[off..off + 4])
        );
    }
    for row in 0..22 {
        let o = 0x30 + row * 16;
        let line: Vec<String> = (0..16).map(|i| format!("{:02x}", data[o + i])).collect();
        println!("{o:#06x}  {}", line.join(" "));
    }
    for page in 0..2usize {
        let p = &data[page * 4096..];
        println!("--- page {page} ({:?})", String::from_utf8_lossy(&p[..4]));
        println!(
            "  usa_ofs={:#x} usa_count={} chkdsk_lsn={} sys_page={} log_page={} ra_off={:#x} minor={} major={}",
            u16le(p, 4),
            u16le(p, 6),
            u64le(p, 8),
            u32le(p, 16),
            u32le(p, 20),
            u16le(p, 24),
            u16le(p, 26),
            u16le(p, 28)
        );
        let ra = u16le(p, 24) as usize;
        let r = &p[ra..];
        println!(
            "  RA: current_lsn={} log_clients={} free={:#x} in_use={:#x} flags={:#x} seq_bits={} ra_len={:#x} client_off={:#x} file_size={:#x} last_lsn_len={:#x} record_len={:#x} page_data_off={:#x} open_count={}",
            u64le(r, 0),
            u16le(r, 8),
            u16le(r, 10),
            u16le(r, 12),
            u16le(r, 14),
            u16le(r, 16),
            u32le(r, 20),
            u16le(r, 24),
            u64le(r, 32),
            u32le(r, 40),
            u16le(r, 44),
            u16le(r, 48),
            u32le(r, 52)
        );
        let co = ra + u16le(r, 24) as usize;
        let c = &p[co..];
        println!(
            "  client hdr: oldest_lsn={} client_restart_lsn={} prev={:#x} next={:#x} seq={} flags={:#x} name_len={} name_off={:#x}",
            u64le(c, 0),
            u64le(c, 8),
            u16le(c, 16),
            u16le(c, 18),
            u16le(c, 20),
            u16le(c, 22),
            u16le(c, 24),
            u16le(c, 28)
        );
        let nlen = u16le(c, 24) as usize;
        let noff = u16le(c, 28) as usize;
        let name: String = c[noff..noff + nlen]
            .chunks(2)
            .map(|x| char::from_u32(u16le(x, 0) as u32).unwrap_or('?'))
            .collect();
        println!("  name={name:?}");
    }
}
