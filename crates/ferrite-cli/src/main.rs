//! `ferrite` — thin CLI over `ferrite-core`.
//!
//! Part 1 surface: `info`, `ls`, `cat`, `verify`, `image create`. Every command takes the image
//! (or, later, device) explicitly; nothing defaults to "the first NTFS volume found"
//! (AGENTS.md §4).

use std::process::ExitCode;
use std::sync::Arc;

use ferrite_core::blockdev::{BlockDevice, FileDevice};
use ferrite_core::mkfs::{self, ImageOptions, Node};
use ferrite_core::{Error, Volume};

const EXIT_OK: u8 = 0;
const EXIT_USAGE: u8 = 2;
const EXIT_NOT_FOUND: u8 = 3;
const EXIT_PERMISSION: u8 = 4;
const EXIT_REFUSED: u8 = 5;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match run(&args) {
        Ok(code) => ExitCode::from(code),
        Err(e) => {
            eprintln!("ferrite: {e}");
            ExitCode::from(exit_code_for(&e))
        }
    }
}

fn exit_code_for(e: &Error) -> u8 {
    match e {
        Error::NotFound => EXIT_NOT_FOUND,
        Error::InvalidArg(_) | Error::NotDir => EXIT_USAGE,
        Error::ReadOnly => EXIT_PERMISSION,
        Error::Unsupported(_) | Error::Corrupt(_) | Error::Refused(_) | Error::Fault { .. } => {
            EXIT_REFUSED
        }
        Error::Io(io) if io.kind() == std::io::ErrorKind::PermissionDenied => EXIT_PERMISSION,
        Error::Io(_) => EXIT_REFUSED,
    }
}

fn usage() -> u8 {
    eprintln!(
        "usage:
  ferrite info <image> [--json]
  ferrite ls <image> [path] [--json]
  ferrite cat <image> <path>
  ferrite verify <image> [--deep] [--json]
  ferrite repair <image> [--wal DIR] [--json]
  ferrite rollback <image> [--wal DIR] [--json]
  ferrite image create <out> [--size BYTES] [--cluster BYTES] [--label NAME]"
    );
    EXIT_USAGE
}

fn open(path: &str) -> ferrite_core::Result<Volume> {
    let dev: Arc<dyn BlockDevice> = Arc::new(FileDevice::open_read_only(path)?);
    Volume::open(dev)
}

fn run(args: &[String]) -> ferrite_core::Result<u8> {
    if args.is_empty() {
        return Ok(usage());
    }
    let json = args.iter().any(|a| a == "--json");
    let deep = args.iter().any(|a| a == "--deep");
    let positional: Vec<&String> = args.iter().filter(|a| !a.starts_with("--")).collect();

    match args[0].as_str() {
        "info" => {
            let Some(path) = positional.get(1) else { return Ok(usage()) };
            let vol = open(path)?;
            let info = vol.info()?;
            if json {
                println!(
                    "{{\"label\":{},\"serial\":{},\"cluster_size\":{},\"size_bytes\":{},\"cluster_count\":{},\"mft_record_size\":{},\"index_block_size\":{},\"dirty\":{},\"logfile_bytes\":{},\"read_only\":{}}}",
                    info.label.as_ref().map(|l| format!("\"{l}\"")).unwrap_or_else(|| "null".to_string()),
                    info.serial,
                    info.cluster_size,
                    info.size_bytes,
                    info.cluster_count,
                    info.mft_record_size,
                    info.index_block_size,
                    info.dirty,
                    info.logfile_size,
                    info.read_only
                );
            } else {
                println!("label:            {}", info.label.unwrap_or_else(|| "(none)".into()));
                println!("serial:           {:#018x}", info.serial);
                println!("geometry:         {} B sectors, {} B clusters", info.bytes_per_sector, info.cluster_size);
                println!("size:             {} bytes ({} clusters)", info.size_bytes, info.cluster_count);
                println!("$MFT record:      {} bytes", info.mft_record_size);
                println!("index block:      {} bytes", info.index_block_size);
                println!("records:          {}", info.record_capacity);
                println!("dirty:            {}", info.dirty);
                println!("$LogFile:         {} bytes", info.logfile_size);
                println!("mode:             {}", if info.read_only { "read-only" } else { "read-write" });
            }
            Ok(EXIT_OK)
        }
        "ls" => {
            let Some(path) = positional.get(1) else { return Ok(usage()) };
            let vol = open(path)?;
            let dir = positional.get(2).map(|s| s.as_str()).unwrap_or("");
            let entries = vol.list(dir)?;
            if json {
                let items: Vec<String> = entries
                    .iter()
                    .map(|e| {
                        format!(
                            "{{\"name\":{},\"size\":{},\"dir\":{},\"record\":{}}}",
                            json_string(&e.name),
                            e.size,
                            e.is_dir,
                            e.record
                        )
                    })
                    .collect();
                println!("[{}]", items.join(","));
            } else {
                for e in entries {
                    println!(
                        "{:<4} {:>10}  {}",
                        if e.is_dir { "d" } else { "-" },
                        if e.is_dir { 0 } else { e.size },
                        e.name
                    );
                }
            }
            Ok(EXIT_OK)
        }
        "cat" => {
            let (Some(path), Some(file)) = (positional.get(1), positional.get(2)) else {
                return Ok(usage());
            };
            let vol = open(path)?;
            let data = vol.read_file(file)?;
            use std::io::Write;
            std::io::stdout().write_all(&data)?;
            Ok(EXIT_OK)
        }
        "rollback" => {
            // `ferrite rollback <image> [--wal DIR]` — restore the session checkpoint (F-407).
            let Some(path) = positional.get(1) else { return Ok(usage()) };
            let wal_dir = args
                .iter()
                .position(|a| a == "--wal")
                .and_then(|i| args.get(i + 1))
                .cloned()
                .unwrap_or_else(|| format!("{path}.ferrite-wal"));
            let dev: Arc<dyn BlockDevice> = Arc::new(FileDevice::open_read_write(path)?);
            let ckpt = ferrite_core::checkpoint::Checkpoint::open(
                std::path::Path::new(&wal_dir).join("checkpoint"),
            );
            if !ckpt.exists() {
                eprintln!("ferrite: no checkpoint in {}", ckpt.dir().display());
                return Ok(EXIT_NOT_FOUND);
            }
            let report = ckpt.restore(dev.as_ref())?;
            if json {
                println!(
                    "{{\"restored\":true,\"boot_bytes\":{},\"mft_bytes\":{},\"bitmap_bytes\":{}}}",
                    report.boot_bytes, report.mft_bytes, report.bitmap_bytes
                );
            } else {
                println!(
                    "{path}: restored {} boot, {} $MFT, {} $Bitmap bytes",
                    report.boot_bytes, report.mft_bytes, report.bitmap_bytes
                );
            }
            Ok(EXIT_OK)
        }
        "verify" => {
            let Some(path) = positional.get(1) else { return Ok(usage()) };
            if deep {
                // A volume too broken to open is still a finding, not an error: the boot sector
                // is the first thing a deep verify looks at (F-405).
                let dev: Arc<dyn BlockDevice> =
                    Arc::new(FileDevice::open_read_only(path)?);
                let findings = ferrite_core::verify::verify_device(dev);
                if json {
                    let items: Vec<String> = findings
                        .iter()
                        .map(|f| {
                            format!(
                                "{{\"code\":{},\"class\":{},\"message\":{}}}",
                                f.code,
                                json_string(f.class.as_str()),
                                json_string(&f.detail)
                            )
                        })
                        .collect();
                    println!("{{\"clean\":{},\"findings\":[{}]}}", findings.is_empty(), items.join(","));
                } else if findings.is_empty() {
                    println!("{path}: clean (deep)");
                } else {
                    for f in &findings {
                        println!("{path}: {:#06x} [{}] {}", f.code, f.class.as_str(), f.detail);
                    }
                }
                return Ok(if findings.is_empty() { EXIT_OK } else { EXIT_REFUSED });
            }
            let vol = open(path)?;
            let findings = vol.verify_basic();
            if json {
                let items: Vec<String> = findings
                    .iter()
                    .map(|(code, msg)| format!("{{\"code\":{},\"message\":{}}}", code, json_string(msg)))
                    .collect();
                println!("{{\"clean\":{},\"findings\":[{}]}}", findings.is_empty(), items.join(","));
            } else if findings.is_empty() {
                println!("{path}: clean");
            } else {
                for (code, msg) in &findings {
                    println!("{path}: {code:#06x} {msg}");
                }
            }
            Ok(if findings.is_empty() { EXIT_OK } else { EXIT_REFUSED })
        }
        "repair" => {
            // `ferrite repair <image> [--wal DIR]` — reconcile $Bitmap, refuse anything else (F-406).
            let Some(path) = positional.get(1) else { return Ok(usage()) };
            let wal_dir = args
                .iter()
                .position(|a| a == "--wal")
                .and_then(|i| args.get(i + 1))
                .cloned()
                .unwrap_or_else(|| format!("{path}.ferrite-wal"));
            let dev: Arc<dyn BlockDevice> = Arc::new(FileDevice::open_read_write(path)?);
            let wal = Arc::new(ferrite_core::txn::Wal::open(&wal_dir)?);
            let vol = Volume::open_rw(dev.clone(), wal)?;
            let report = ferrite_core::repair::repair_bitmap(&vol)?;
            if let Some(reason) = &report.refused {
                if json {
                    println!(
                        "{{\"repaired\":false,\"reason\":{},\"changes\":0}}",
                        json_string(reason)
                    );
                } else {
                    println!("{path}: {reason}");
                }
                vol.close_clean()?;
                return Ok(EXIT_REFUSED);
            }
            if json {
                let items: Vec<String> = report
                    .changes
                    .iter()
                    .map(|c| {
                        format!(
                            "{{\"lcn\":{},\"was_used\":{},\"now_used\":{},\"detail\":{}}}",
                            c.lcn,
                            c.was_used,
                            c.now_used,
                            json_string(&c.detail)
                        )
                    })
                    .collect();
                println!(
                    "{{\"repaired\":true,\"changes\":[{}]}}",
                    items.join(",")
                );
            } else if report.changes.is_empty() {
                println!("{path}: $Bitmap already consistent");
            } else {
                for c in &report.changes {
                    println!(
                        "{path}: cluster {} {} -> {} ({})",
                        c.lcn,
                        if c.was_used { "used" } else { "free" },
                        if c.now_used { "used" } else { "free" },
                        c.detail
                    );
                }
                println!("{path}: {} cluster(s) reconciled", report.changes.len());
            }
            // Leave the volume clean: an open RW session sets the dirty flag (F-402).
            vol.close_clean()?;
            Ok(EXIT_OK)
        }
        "image" => {
            if positional.get(1).map(|s| s.as_str()) != Some("create") {
                return Ok(usage());
            }
            let Some(out) = positional.get(2) else { return Ok(usage()) };
            let mut opts = ImageOptions::default();
            let mut i = 0;
            while i < args.len() {
                match args[i].as_str() {
                    "--size" => {
                        if let Some(v) = args.get(i + 1).and_then(|v| parse_size(v)) {
                            opts.size_bytes = v;
                        }
                        i += 2;
                    }
                    "--cluster" => {
                        if let Some(v) = args.get(i + 1).and_then(|v| v.parse().ok()) {
                            opts.cluster_size = v;
                        }
                        i += 2;
                    }
                    "--label" => {
                        if let Some(v) = args.get(i + 1) {
                            opts.label = v.clone();
                        }
                        i += 2;
                    }
                    _ => i += 1,
                }
            }
            // Sparse: only the metadata clusters are written, so an 8 GiB image costs megabytes
            // on disk until data lands in it (F-502).
            mkfs::build_sparse(out, &opts)?;
            println!("wrote sparse image {out} ({} bytes declared)", opts.size_bytes);
            Ok(EXIT_OK)
        }
        _ => Ok(usage()),
    }
}

fn parse_size(s: &str) -> Option<u64> {
    let s = s.trim();
    let (num, mult) = if let Some(v) = s.strip_suffix("GiB").or_else(|| s.strip_suffix("G")) {
        (v, 1024u64 * 1024 * 1024)
    } else if let Some(v) = s.strip_suffix("MiB").or_else(|| s.strip_suffix("M")) {
        (v, 1024 * 1024)
    } else if let Some(v) = s.strip_suffix("KiB").or_else(|| s.strip_suffix("K")) {
        (v, 1024)
    } else {
        (s, 1)
    };
    num.trim().parse::<u64>().ok().map(|n| n * mult)
}

fn json_string(s: &str) -> String {
    let mut out = String::from("\"");
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

#[allow(dead_code)]
fn unused(_: &Node) {}
