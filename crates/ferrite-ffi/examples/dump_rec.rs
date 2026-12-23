//! Debug aid: print the raw attributes of one MFT record on a real volume.
//! `cargo run -p ferrite-ffi --example dump_rec -- /dev/disk6s1 5`
use ferrite_core::blockdev::FileDevice;
use ferrite_core::volume::Volume;

fn u32le(b: &[u8], o: usize) -> u32 {
    u32::from_le_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]])
}
fn u16le(b: &[u8], o: usize) -> u16 {
    u16::from_le_bytes([b[o], b[o + 1]])
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let path = &args[1];
    let n: u64 = args[2].parse().unwrap();
    let dev = match FileDevice::open_device(path, false) {
        Ok(d) => d,
        Err(_) => {
            let f = ferrite_ffi::device_open::authorized_file(path, false).unwrap();
            FileDevice::from_file(f, false).unwrap()
        }
    };
    let vol = Volume::open(std::sync::Arc::new(dev)).unwrap();
    let raw = vol.mft_record_raw(n).unwrap();
    println!(
        "record {n}: sig {:?} flags {:#x} attrs_off {:#x}",
        String::from_utf8_lossy(&raw[..4]),
        u16le(&raw, 0x16),
        u16le(&raw, 0x14)
    );
    let rec = vol.record(n).unwrap();
    println!(
        "  used_size={} attrs={:?}",
        rec.used_size,
        rec.attributes().map(|a| a.len())
    );
    println!("  attr(0x90) -> {:?}", rec.attr(0x90).map(|a| a.is_some()));
    println!("  read_dir -> {:?}", vol.dir_entries(n).map(|e| e.len()));
    let mut o = u16le(&raw, 0x14) as usize;
    while o + 4 <= raw.len() {
        let t = u32le(&raw, o);
        if t == 0xFFFF_FFFF {
            break;
        }
        let len = u32le(&raw, o + 4) as usize;
        if len == 0 {
            break;
        }
        let nr = raw[o + 8];
        let nlen = raw[o + 9] as usize;
        let noff = u16le(&raw, o + 10) as usize;
        let vlen = u32le(&raw, o + 16);
        let voff = u16le(&raw, o + 20) as usize;
        let name: String = raw[o + noff..o + noff + 2 * nlen]
            .chunks(2)
            .map(|c| char::from_u32(u16le(c, 0) as u32).unwrap_or('?'))
            .collect();
        println!("  attr {t:#x} nr={nr} len={len} vlen={vlen} voff={voff} name={name:?}");
        if t == 0x20 && nr == 1 {
            let v = &raw[o + voff..o + voff + vlen as usize];
            let mut p = 0;
            while p + 26 <= v.len() {
                let at = u32le(v, p);
                if at == 0xFFFF_FFFF {
                    break;
                }
                let elen = u16le(v, p + 4) as usize;
                let base = u64::from_le_bytes([
                    v[p + 16],
                    v[p + 17],
                    v[p + 18],
                    v[p + 19],
                    v[p + 20],
                    v[p + 21],
                    0,
                    0,
                ]) & 0x0000_FFFF_FFFF_FFFF;
                println!("    list entry attr {at:#x} len {elen} rec {base}");
                if elen == 0 {
                    break;
                }
                p += elen;
            }
        }
        o += len;
    }
}
