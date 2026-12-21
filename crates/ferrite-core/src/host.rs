//! Moving a real directory onto an image, and an image back onto a disk (F-226 / F-227).
//!
//! This is the usable path on a machine where the FSKit extension cannot be built: `ferrite image
//! create --from DIR` gives an image with a real tree, and `ferrite export` writes that tree out
//! again. Both directions are deliberately literal — a symlink is not followed, and it is reported
//! as skipped rather than silently materialised as a copy of something else.

use std::path::{Path, PathBuf};

use crate::error::{Error, Result};
use crate::mkfs::Node;
use crate::volume::Volume;

/// What an import put into the tree, and what it left alone.
#[derive(Debug, Clone, Default)]
pub struct ImportReport {
    pub files: usize,
    pub dirs: usize,
    pub bytes: u64,
    /// Entries that were not regular files or directories, by relative path.
    pub skipped: Vec<String>,
}

/// What an export wrote out, and what it left alone.
#[derive(Debug, Clone, Default)]
pub struct ExportReport {
    pub files: usize,
    pub dirs: usize,
    pub bytes: u64,
    pub skipped: Vec<String>,
}

/// Read a host directory into an image tree, sorted by name so the image is deterministic.
pub fn tree_from_dir(root: &Path) -> Result<(Vec<Node>, ImportReport)> {
    let mut report = ImportReport::default();
    if !root.is_dir() {
        return Err(Error::InvalidArg(format!(
            "{} is not a directory",
            root.display()
        )));
    }
    let nodes = read_dir_into(root, root, &mut report)?;
    Ok((nodes, report))
}

fn read_dir_into(base: &Path, dir: &Path, report: &mut ImportReport) -> Result<Vec<Node>> {
    let mut entries: Vec<PathBuf> = std::fs::read_dir(dir)
        .map_err(|e| Error::InvalidArg(format!("cannot read {}: {e}", dir.display())))?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .collect();
    entries.sort();

    let mut nodes = Vec::with_capacity(entries.len());
    for path in entries {
        let name = match path.file_name().and_then(|n| n.to_str()) {
            Some(n) if !n.is_empty() => n.to_string(),
            _ => {
                report.skipped.push(relative(base, &path));
                continue;
            }
        };
        let meta = match std::fs::symlink_metadata(&path) {
            Ok(m) => m,
            Err(_) => {
                report.skipped.push(relative(base, &path));
                continue;
            }
        };
        if meta.file_type().is_symlink() {
            // A link is not its target: materialising it would change what the image means.
            report.skipped.push(relative(base, &path));
            continue;
        }
        if meta.is_dir() {
            let children = read_dir_into(base, &path, report)?;
            report.dirs += 1;
            nodes.push(Node::dir(&name, children));
            continue;
        }
        if !meta.is_file() {
            report.skipped.push(relative(base, &path));
            continue;
        }
        let data = match std::fs::read(&path) {
            Ok(d) => d,
            Err(_) => {
                report.skipped.push(relative(base, &path));
                continue;
            }
        };
        report.files += 1;
        report.bytes += data.len() as u64;
        nodes.push(Node::file(&name, data));
    }
    Ok(nodes)
}

fn relative(base: &Path, path: &Path) -> String {
    path.strip_prefix(base)
        .unwrap_or(path)
        .display()
        .to_string()
}

/// Write every file and directory of `vol` under `dest`, creating `dest` if needed.
pub fn export(vol: &Volume, dest: &Path) -> Result<ExportReport> {
    let mut report = ExportReport::default();
    std::fs::create_dir_all(dest)
        .map_err(|e| Error::InvalidArg(format!("cannot create {}: {e}", dest.display())))?;
    export_dir(vol, vol.root_record(), dest, &mut report)?;
    Ok(report)
}

/// Write `bytes` to `target` leaving runs of zeros as holes (F-238). The content is identical — a
/// hole reads back as zeros — but a file that stored nothing in the image does not become a dense
/// file on APFS just because it passed through us.
fn write_sparse(target: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::{Seek, SeekFrom, Write};
    const CHUNK: usize = 64 * 1024;
    let mut file = std::fs::File::create(target)?;
    for (i, chunk) in bytes.chunks(CHUNK).enumerate() {
        if chunk.iter().all(|b| *b == 0) {
            continue;
        }
        file.seek(SeekFrom::Start((i * CHUNK) as u64))?;
        file.write_all(chunk)?;
    }
    // The final length is set explicitly: the trailing hole is not written at all.
    file.set_len(bytes.len() as u64)?;
    Ok(())
}

fn export_dir(vol: &Volume, dir: u64, dest: &Path, report: &mut ExportReport) -> Result<()> {
    for entry in vol.dir_entries(dir)? {
        let target = dest.join(&entry.name);
        if entry.is_dir {
            std::fs::create_dir_all(&target).map_err(|e| {
                Error::InvalidArg(format!("cannot create {}: {e}", target.display()))
            })?;
            report.dirs += 1;
            export_dir(vol, entry.record, &target, report)?;
            continue;
        }
        if entry.flags & 0x0000_0400 != 0 {
            // A reparse point (symlink, junction): its payload is not file data.
            report.skipped.push(entry.name.clone());
            continue;
        }
        let bytes = vol.read_record_data(entry.record)?;
        match write_sparse(&target, &bytes) {
            Ok(()) => {
                report.files += 1;
                report.bytes += bytes.len() as u64;
            }
            Err(e) => {
                report.skipped.push(format!("{} ({e})", entry.name));
            }
        }
    }
    Ok(())
}
