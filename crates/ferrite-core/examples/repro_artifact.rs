//! Reproduce one fuzzer artifact and say where the memory goes.
//!
//! `cargo +nightly fuzz run volume` reported an OOM; the CLI refuses the same bytes with a clean
//! "corrupt volume", which means the allocation happens somewhere the CLI never reaches — or reaches
//! first. This prints the path and the requested size instead of guessing.

use std::sync::Arc;

use ferrite_core::Volume;
use ferrite_core::blockdev::{BlockDevice, MemDevice};

fn main() {
    let path = std::env::args().nth(1).expect("usage: repro <artifact>");
    let bytes = std::fs::read(&path).expect("artifact");
    eprintln!("artifact {} bytes", bytes.len());
    let dev: Arc<dyn BlockDevice> = Arc::new(MemDevice::new(bytes));
    match Volume::open(dev) {
        Ok(vol) => {
            eprintln!("opened");
            let _ = vol.info();
            let _ = vol.verify_basic();
            let _ = ferrite_core::verify::verify_deep(&vol);
            let mut dirs = vec![String::new()];
            while let Some(dir) = dirs.pop() {
                if let Ok(entries) = vol.list(&dir) {
                    for e in entries {
                        let p = format!("/{}", e.name);
                        eprintln!("entry {} dir={} size={}", p, e.is_dir, e.size);
                        if e.is_dir {
                            dirs.push(p);
                        } else {
                            let _ = vol.read_file(&p);
                        }
                    }
                }
            }
            eprintln!("survived");
        }
        Err(e) => eprintln!("refused: {e}"),
    }
}
