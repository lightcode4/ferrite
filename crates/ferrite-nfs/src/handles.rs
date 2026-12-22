//! File handles: 12 bytes a client may keep for as long as it likes.
//!
//! A handle is `index | generation`, resolved through a table the server owns. That indirection is
//! the whole point: a path in a handle would break on rename, and a record number alone would let a
//! client that kept a handle after `unlink` reopen a *recycled* record — the same number, a
//! different file. The generation catches exactly that and answers `NFS3ERR_STALE`.

use std::collections::HashMap;

/// What a handle resolves to: a path for the engine and the record for `fileid`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Handle {
    pub path: String,
    pub record: u64,
}

#[derive(Debug, Clone)]
struct Slot {
    handle: Handle,
    generation: u64,
    live: bool,
}

/// The table. Not thread-safe by itself; `server` owns it behind a mutex alongside the volume.
pub struct HandleTable {
    slots: Vec<Slot>,
    by_path: HashMap<String, usize>,
    next_generation: u64,
}

/// Bytes of a handle: 4 index + 8 generation.
pub const HANDLE_LEN: usize = 12;

impl Default for HandleTable {
    fn default() -> Self {
        Self::new()
    }
}

impl HandleTable {
    pub fn new() -> Self {
        Self {
            slots: Vec::new(),
            by_path: HashMap::new(),
            next_generation: 1,
        }
    }

    /// Seed the root, which must be handle 0 so a client's first `MOUNT` handle is stable.
    pub fn with_root(root_record: u64) -> Self {
        let mut table = Self::new();
        table.intern("/", root_record);
        table
    }

    /// The handle for a path, creating one if this is the first time anyone asked.
    pub fn intern(&mut self, path: &str, record: u64) -> [u8; HANDLE_LEN] {
        if let Some(&index) = self.by_path.get(path) {
            if let Some(slot) = self.slots.get_mut(index) {
                slot.handle.record = record;
                slot.live = true;
                return encode(index, slot.generation);
            }
        }
        let generation = self.next_generation;
        self.next_generation = self.next_generation.saturating_add(1);
        let index = self.slots.len();
        self.slots.push(Slot {
            handle: Handle {
                path: path.to_string(),
                record,
            },
            generation,
            live: true,
        });
        self.by_path.insert(path.to_string(), index);
        encode(index, generation)
    }

    /// Resolve a handle from the wire. `None` means "stale": either the generation is wrong, the
    /// entry was retired, or the bytes are not a handle we ever issued.
    pub fn resolve(&self, bytes: &[u8]) -> Option<Handle> {
        if bytes.len() != HANDLE_LEN {
            return None;
        }
        let index = u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) as usize;
        let generation = u64::from_be_bytes([
            bytes[4], bytes[5], bytes[6], bytes[7], bytes[8], bytes[9], bytes[10], bytes[11],
        ]);
        let slot = self.slots.get(index)?;
        if !slot.live || slot.generation != generation {
            return None;
        }
        Some(slot.handle.clone())
    }

    /// A path was renamed: every handle below it follows, so a client mid-copy keeps working.
    pub fn note_rename(&mut self, from: &str, to: &str) {
        let prefix = format!("{from}/");
        let moves: Vec<(usize, String)> = self
            .slots
            .iter()
            .enumerate()
            .filter(|(_, s)| s.live)
            .filter_map(|(i, s)| {
                if s.handle.path == from {
                    Some((i, to.to_string()))
                } else {
                    s.handle
                        .path
                        .strip_prefix(&prefix)
                        .map(|rest| (i, format!("{to}/{rest}")))
                }
            })
            .collect();
        for (index, new_path) in moves {
            if let Some(slot) = self.slots.get_mut(index) {
                self.by_path.remove(&slot.handle.path);
                slot.handle.path = new_path.clone();
                self.by_path.insert(new_path, index);
            }
        }
    }

    /// A path is gone: its handles go stale rather than pointing at whatever reuses the record.
    pub fn note_removed(&mut self, path: &str) {
        let prefix = format!("{path}/");
        for slot in &mut self.slots {
            if slot.live && (slot.handle.path == path || slot.handle.path.starts_with(&prefix)) {
                slot.live = false;
            }
        }
        self.by_path
            .retain(|p, _| p != path && !p.starts_with(&prefix));
    }

    /// Live handles, for tests and for the mount point's diagnostics.
    pub fn live_count(&self) -> usize {
        self.slots.iter().filter(|s| s.live).count()
    }
}

fn encode(index: usize, generation: u64) -> [u8; HANDLE_LEN] {
    let mut out = [0u8; HANDLE_LEN];
    out[..4].copy_from_slice(&(index as u32).to_be_bytes());
    out[4..].copy_from_slice(&generation.to_be_bytes());
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_root_handle_is_stable_and_resolves() {
        let table = HandleTable::with_root(5);
        let root = encode(0, 1);
        assert_eq!(table.resolve(&root).unwrap().path, "/");
        assert_eq!(table.resolve(&root).unwrap().record, 5);
    }

    #[test]
    fn a_random_byte_string_is_stale_not_a_panic() {
        let table = HandleTable::with_root(5);
        for garbage in [&b""[..], &b"abc"[..], &[0xff; 12][..], &[0u8; 12][..]] {
            assert_eq!(table.resolve(garbage), None);
        }
    }

    #[test]
    fn a_rename_carries_every_handle_below_it() {
        let mut table = HandleTable::with_root(5);
        let dir = table.intern("/Old", 42);
        let child = table.intern("/Old/inner.txt", 43);
        table.note_rename("/Old", "/New");
        assert_eq!(table.resolve(&dir).unwrap().path, "/New");
        assert_eq!(table.resolve(&child).unwrap().path, "/New/inner.txt");
    }

    #[test]
    fn a_deleted_path_goes_stale_and_does_not_reopen_a_recycled_record() {
        let mut table = HandleTable::with_root(5);
        let doomed = table.intern("/gone.txt", 99);
        table.note_removed("/gone.txt");
        assert_eq!(
            table.resolve(&doomed),
            None,
            "the handle must not survive the file"
        );
        // A new file that recycles record 99 gets a different generation.
        let reused = table.intern("/gone.txt", 99);
        assert_ne!(reused, doomed);
    }

    #[test]
    fn interning_twice_returns_the_same_handle() {
        let mut table = HandleTable::with_root(5);
        let a = table.intern("/a.txt", 7);
        let b = table.intern("/a.txt", 7);
        assert_eq!(a, b);
        assert_eq!(table.live_count(), 2);
    }
}
