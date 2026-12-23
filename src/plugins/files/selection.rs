//! What's selected in Lumi Files, for other apps (Orbit's Alt+Q reads it the way it reads
//! Explorer's selection). Kept in a small named shared-memory block, rewritten on every change:
//!
//! `Local\LumiFiles.Selection`, 64 KiB: u32 (little-endian) byte count, then that many bytes of
//! UTF-16LE paths separated by '\n'. Nothing selected (or the window closed): count 0.

use std::cell::RefCell;

use windows::core::HSTRING;
use windows::Win32::Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE};
use windows::Win32::System::Memory::*;

pub const NAME: &str = r"Local\LumiFiles.Selection";
const SIZE: usize = 64 * 1024;

pub(super) struct Block {
    map: HANDLE,
    view: MEMORY_MAPPED_VIEW_ADDRESS,
}

impl Block {
    pub(super) fn create(name: &str) -> Option<Block> {
        unsafe {
            let map = CreateFileMappingW(INVALID_HANDLE_VALUE, None, PAGE_READWRITE, 0, SIZE as u32, &HSTRING::from(name)).ok()?;
            let view = MapViewOfFile(map, FILE_MAP_WRITE, 0, 0, SIZE);
            if view.Value.is_null() {
                let _ = CloseHandle(map);
                return None;
            }
            Some(Block { map, view })
        }
    }

    /// Write `paths` (as many whole paths as fit).
    pub(super) fn publish(&self, paths: &[String]) {
        let mut units: Vec<u16> = Vec::new();
        for p in paths {
            let w: Vec<u16> = p.encode_utf16().collect();
            let extra = w.len() + usize::from(!units.is_empty());
            if 4 + (units.len() + extra) * 2 > SIZE {
                break;
            }
            if !units.is_empty() {
                units.push(b'\n' as u16);
            }
            units.extend(w);
        }
        unsafe {
            let base = self.view.Value as *mut u8;
            // Count 0 first, so a reader never sees a count bigger than the text written so far.
            std::ptr::write_unaligned(base as *mut u32, 0);
            std::ptr::copy_nonoverlapping(units.as_ptr() as *const u8, base.add(4), units.len() * 2);
            std::ptr::write_unaligned(base as *mut u32, (units.len() * 2) as u32);
        }
    }
}

impl Drop for Block {
    fn drop(&mut self) {
        unsafe {
            let _ = UnmapViewOfFile(self.view);
            let _ = CloseHandle(self.map);
        }
    }
}

thread_local! {
    static BLOCK: RefCell<Option<Block>> = const { RefCell::new(None) };
}

/// Lumi Files' selection changed (page → host): publish it for other apps.
pub fn publish(paths: &[String]) {
    BLOCK.with(|b| {
        let mut b = b.borrow_mut();
        if b.is_none() {
            *b = Block::create(NAME);
        }
        if let Some(b) = b.as_ref() {
            b.publish(paths);
        }
    });
}

/// Read a published selection (what other apps do; here for tests and the contract).
#[cfg(test)]
pub fn read(name: &str) -> Option<Vec<String>> {
    unsafe {
        let map = OpenFileMappingW(FILE_MAP_READ.0, false, &HSTRING::from(name)).ok()?;
        let view = MapViewOfFile(map, FILE_MAP_READ, 0, 0, SIZE);
        let out = if view.Value.is_null() {
            None
        } else {
            let base = view.Value as *const u8;
            let n = (std::ptr::read_unaligned(base as *const u32) as usize).min(SIZE - 4) / 2;
            let text = std::slice::from_raw_parts(base.add(4) as *const u16, n);
            let s = String::from_utf16_lossy(text);
            let _ = UnmapViewOfFile(view);
            Some(if s.is_empty() { Vec::new() } else { s.split('\n').map(String::from).collect() })
        };
        let _ = CloseHandle(map);
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn published_selection_reads_back() {
        let name = format!(r"Local\LumiFilesTest.Selection.{}", std::process::id());
        let paths = vec![r"C:\Users\you\Documents\a.txt".to_string(), r"C:\Users\you\Documents\b é.pdf".to_string()];
        let block = Block::create(&name).expect("shared memory");
        block.publish(&paths);
        assert_eq!(read(&name), Some(paths.clone()));
        block.publish(&[]);
        assert_eq!(read(&name), Some(vec![]));
        let many: Vec<String> = (0..5000).map(|i| format!(r"C:\a very long folder name\file number {i:05}.txt")).collect();
        block.publish(&many);
        let got = read(&name).unwrap();
        assert!(!got.is_empty() && got.len() < many.len() && many.starts_with(&got), "too many to fit: the first ones, whole");
    }
}
