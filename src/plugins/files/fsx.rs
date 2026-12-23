//! File-system work for Lumi Files: listings, known places, drives, Explorer's view settings.
//! Paths go to Windows as `\\?\` paths, so folders deeper than 260 characters work.

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::Serialize;
use windows::core::HSTRING;
use windows::Win32::Foundation::*;
use windows::Win32::Storage::FileSystem::*;
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::System::Threading::{CreateEventW, SetEvent, WaitForMultipleObjects, WaitForSingleObject, INFINITE};
use windows::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};
use windows::Win32::System::Registry::{RegGetValueW, HKEY_CURRENT_USER, RRF_RT_REG_DWORD};
use windows::Win32::UI::Shell::*;
use windows::Win32::UI::WindowsAndMessaging::{RegisterDeviceNotificationW, UnregisterDeviceNotification, DBT_DEVTYP_HANDLE, DEVICE_NOTIFY_WINDOW_HANDLE, DEV_BROADCAST_HANDLE, HDEVNOTIFY};

#[derive(Debug, Clone, Serialize)]
pub(super) struct Entry {
    pub name: String,
    pub path: String,
    pub dir: bool,
    pub size: u64,
    /// Last write, unix milliseconds.
    pub modified: i64,
    pub hidden: bool,
    pub system: bool,
    /// A cloud placeholder whose data isn't on this PC (reading it would download it).
    pub online_only: bool,
    /// Lower-case extension without the dot; empty for folders.
    pub ext: String,
    /// A junction or symlink: searches don't walk into it (it may loop back).
    #[serde(skip)]
    pub reparse: bool,
}

#[derive(Debug)]
pub(super) enum ListErr {
    Denied,
    Missing,
    Unavailable,
    Other(String),
}

impl ListErr {
    pub fn code(&self) -> String {
        match self {
            ListErr::Denied => "denied".into(),
            ListErr::Missing => "missing".into(),
            ListErr::Unavailable => "unavailable".into(),
            ListErr::Other(m) => m.clone(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) enum SortKey {
    Name,
    Modified,
    Size,
    Kind,
}

/// `C:\x` → `\\?\C:\x`, `\\srv\share` → `\\?\UNC\srv\share`.
pub(super) fn verbatim(p: &Path) -> String {
    let s = p.to_string_lossy().replace('/', "\\");
    if s.starts_with(r"\\?\") {
        s
    } else if let Some(unc) = s.strip_prefix(r"\\") {
        format!(r"\\?\UNC\{unc}")
    } else {
        format!(r"\\?\{s}")
    }
}

/// The drive letter of `p` is not a drive on this PC.
fn drive_absent(p: &Path) -> bool {
    let s = p.to_string_lossy();
    let b = s.as_bytes();
    if b.len() >= 2 && b[1] == b':' && b[0].is_ascii_alphabetic() {
        let mask = unsafe { GetLogicalDrives() };
        return mask & (1 << (b[0].to_ascii_uppercase() - b'A')) == 0;
    }
    false
}

fn wide(buf: &[u16]) -> String {
    String::from_utf16_lossy(&buf[..buf.iter().position(|&c| c == 0).unwrap_or(buf.len())])
}

fn unix_ms(ft: FILETIME) -> i64 {
    let t = ((ft.dwHighDateTime as i64) << 32) | ft.dwLowDateTime as i64;
    (t - 116_444_736_000_000_000) / 10_000
}

fn list_err(code: WIN32_ERROR) -> ListErr {
    match code {
        ERROR_ACCESS_DENIED => ListErr::Denied,
        ERROR_FILE_NOT_FOUND | ERROR_PATH_NOT_FOUND | ERROR_DIRECTORY | ERROR_INVALID_NAME => ListErr::Missing,
        ERROR_NOT_READY | ERROR_BAD_NETPATH | ERROR_BAD_NET_NAME | ERROR_INVALID_DRIVE | ERROR_DEV_NOT_EXIST | ERROR_NETNAME_DELETED | ERROR_UNEXP_NET_ERR => ListErr::Unavailable,
        c => ListErr::Other(format!("error {}", c.0)),
    }
}

/// The folder's contents, unsorted. Hidden items only when `show_hidden`.
pub(super) fn list(dir: &Path, show_hidden: bool) -> Result<Vec<Entry>, ListErr> {
    if drive_absent(dir) {
        return Err(ListErr::Unavailable);
    }
    let base = dir.to_string_lossy().trim_end_matches(['\\', '/']).to_string();
    let pattern = HSTRING::from(format!("{}\\*", verbatim(Path::new(&base))));
    let mut d = WIN32_FIND_DATAW::default();
    let h = unsafe { FindFirstFileExW(&pattern, FindExInfoBasic, &mut d as *mut _ as _, FindExSearchNameMatch, None, FIND_FIRST_EX_LARGE_FETCH) };
    let h = match h {
        Ok(h) => h,
        Err(e) => {
            let code = WIN32_ERROR::from_error(&e).unwrap_or(WIN32_ERROR(0));
            // A drive root with nothing in it has no "." entry to find.
            if code == ERROR_FILE_NOT_FOUND && Path::new(&verbatim(dir)).is_dir() {
                return Ok(Vec::new());
            }
            return Err(list_err(code));
        }
    };
    let mut out = Vec::new();
    loop {
        let name = wide(&d.cFileName);
        let a = d.dwFileAttributes;
        let hidden = a & FILE_ATTRIBUTE_HIDDEN.0 != 0;
        if name != "." && name != ".." && (show_hidden || !hidden) {
            let is_dir = a & FILE_ATTRIBUTE_DIRECTORY.0 != 0;
            let ext = if is_dir { String::new() } else { Path::new(&name).extension().map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_default() };
            out.push(Entry {
                path: format!("{base}\\{name}"),
                dir: is_dir,
                size: if is_dir { 0 } else { ((d.nFileSizeHigh as u64) << 32) | d.nFileSizeLow as u64 },
                modified: unix_ms(d.ftLastWriteTime),
                hidden,
                system: a & FILE_ATTRIBUTE_SYSTEM.0 != 0,
                online_only: a & (FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS.0 | FILE_ATTRIBUTE_RECALL_ON_OPEN.0 | FILE_ATTRIBUTE_OFFLINE.0) != 0,
                ext,
                reparse: a & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0,
                name,
            });
        }
        if unsafe { FindNextFileW(h, &mut d) }.is_err() {
            break;
        }
    }
    unsafe {
        let _ = FindClose(h);
    }
    Ok(out)
}

fn logical_cmp(a: &str, b: &str) -> std::cmp::Ordering {
    let r = unsafe { StrCmpLogicalW(&HSTRING::from(a), &HSTRING::from(b)) };
    r.cmp(&0)
}

/// Explorer's order: folders first (either direction), then by `key`, ties by name.
pub(super) fn sort(entries: &mut [Entry], key: SortKey, desc: bool) {
    entries.sort_by(|a, b| {
        b.dir.cmp(&a.dir).then_with(|| {
            let o = match key {
                SortKey::Name => logical_cmp(&a.name, &b.name),
                SortKey::Modified => a.modified.cmp(&b.modified),
                SortKey::Size => a.size.cmp(&b.size),
                SortKey::Kind => a.ext.cmp(&b.ext),
            }
            .then_with(|| logical_cmp(&a.name, &b.name));
            if desc {
                o.reverse()
            } else {
                o
            }
        })
    });
}

/// False only when Windows says the path isn't there. A folder we may not read, or on a drive
/// that isn't ready, still exists.
pub(super) fn present(p: &Path) -> bool {
    let a = unsafe { GetFileAttributesW(&HSTRING::from(verbatim(p))) };
    if a != INVALID_FILE_ATTRIBUTES {
        return true;
    }
    let e = unsafe { GetLastError() };
    !(e == ERROR_FILE_NOT_FOUND || e == ERROR_PATH_NOT_FOUND)
}

/// One file or folder by path (for lists that come from elsewhere, like recent files).
pub(super) fn entry_of(path: &str) -> Option<Entry> {
    let m = std::fs::metadata(verbatim(Path::new(path))).ok()?;
    Some(entry_from(path, &m))
}

/// An entry from metadata already at hand (a directory walk has it for free).
pub(super) fn entry_from(path: &str, m: &std::fs::Metadata) -> Entry {
    use std::os::windows::fs::MetadataExt;
    let a = m.file_attributes();
    let p = Path::new(path);
    let ft = m.last_write_time();
    Entry {
        name: p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| path.to_string()),
        path: path.to_string(),
        dir: m.is_dir(),
        size: if m.is_dir() { 0 } else { m.len() },
        modified: unix_ms(FILETIME { dwLowDateTime: ft as u32, dwHighDateTime: (ft >> 32) as u32 }),
        hidden: a & FILE_ATTRIBUTE_HIDDEN.0 != 0,
        system: a & FILE_ATTRIBUTE_SYSTEM.0 != 0,
        online_only: a & (FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS.0 | FILE_ATTRIBUTE_RECALL_ON_OPEN.0 | FILE_ATTRIBUTE_OFFLINE.0) != 0,
        ext: if m.is_dir() { String::new() } else { p.extension().map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_default() },
        reparse: a & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0,
    }
}

/// Every item under `root` whose name contains `query` (any case), breadth first, handed over
/// in batches (at most 200, at least every 250 ms while matches wait). Unreadable folders and
/// junctions are skipped. Stops when `cancel` is set or `batch` returns false.
pub(super) fn search(root: &Path, query: &str, show_hidden: bool, cancel: &AtomicBool, mut batch: impl FnMut(Vec<Entry>) -> bool) {
    let q = query.to_lowercase();
    let mut queue = std::collections::VecDeque::from([root.to_path_buf()]);
    let mut hits: Vec<Entry> = Vec::new();
    let mut last = std::time::Instant::now();
    while let Some(dir) = queue.pop_front() {
        if cancel.load(Ordering::SeqCst) {
            return;
        }
        if hits.is_empty() && last.elapsed() >= Duration::from_secs(1) {
            last = std::time::Instant::now();
            if !batch(Vec::new()) {
                return;
            }
        }
        let Ok(items) = list(&dir, show_hidden) else { continue };
        for e in items {
            if e.dir && !e.reparse {
                queue.push_back(Path::new(&e.path).to_path_buf());
            }
            if e.name.to_lowercase().contains(&q) {
                hits.push(e);
            }
            if hits.len() >= 200 || (!hits.is_empty() && last.elapsed() >= Duration::from_millis(250)) {
                last = std::time::Instant::now();
                if !batch(std::mem::take(&mut hits)) || cancel.load(Ordering::SeqCst) {
                    return;
                }
            }
        }
    }
    if !hits.is_empty() && !cancel.load(Ordering::SeqCst) {
        batch(hits);
    }
}

#[derive(Debug, Clone, Serialize)]
pub(super) struct Place {
    pub key: &'static str,
    pub name: String,
    pub path: String,
}

fn known(id: &windows::core::GUID) -> Option<String> {
    unsafe {
        let p = SHGetKnownFolderPath(id, KF_FLAG_DEFAULT, None).ok()?;
        let s = p.to_string().ok();
        CoTaskMemFree(Some(p.0 as _));
        s
    }
}

/// Desktop, Downloads, Documents, Pictures, Music, Videos: wherever this PC keeps them.
pub(super) fn places() -> Vec<Place> {
    [
        ("desktop", "Desktop", FOLDERID_Desktop),
        ("downloads", "Downloads", FOLDERID_Downloads),
        ("documents", "Documents", FOLDERID_Documents),
        ("pictures", "Pictures", FOLDERID_Pictures),
        ("music", "Music", FOLDERID_Music),
        ("videos", "Videos", FOLDERID_Videos),
    ]
    .into_iter()
    .filter_map(|(key, name, id)| known(&id).map(|path| Place { key, name: name.into(), path }))
    .collect()
}

#[derive(Debug, Clone, Serialize)]
pub(super) struct Drive {
    pub root: String,
    pub label: String,
    pub kind: &'static str,
    pub total: u64,
    pub free: u64,
    pub ready: bool,
}

fn drive_info(root: &str) -> Option<(String, u64, u64)> {
    let r = HSTRING::from(root);
    let mut label = [0u16; 261];
    unsafe {
        let _ = GetVolumeInformationW(&r, Some(&mut label), None, None, None, None);
        let (mut avail, mut total) = (0u64, 0u64);
        GetDiskFreeSpaceExW(&r, Some(&mut avail), Some(&mut total), None).ok()?;
        Some((wide(&label), total, avail))
    }
}

/// Every drive letter, with its label and space. A drive that doesn't answer within 1 s (a
/// sleeping network share, an empty card reader) is listed as not ready.
pub(super) fn drives() -> Vec<Drive> {
    let mask = unsafe { GetLogicalDrives() };
    let mut pending = Vec::new();
    for i in 0..26u32 {
        if mask & (1 << i) == 0 {
            continue;
        }
        let root = format!("{}:\\", (b'A' + i as u8) as char);
        let kind = match unsafe { GetDriveTypeW(&HSTRING::from(root.as_str())) } {
            2 => "removable",
            3 | 6 => "fixed",
            4 => "network",
            5 => "cdrom",
            _ => continue,
        };
        let (tx, rx) = std::sync::mpsc::channel();
        let r = root.clone();
        let _ = std::thread::Builder::new().name("files-drive".into()).spawn(move || {
            let _ = tx.send(drive_info(&r));
        });
        pending.push((root, kind, rx));
    }
    let until = std::time::Instant::now() + Duration::from_secs(1);
    let mut out = Vec::new();
    for (root, kind, rx) in pending {
        let info = rx.recv_timeout(until.saturating_duration_since(std::time::Instant::now())).ok().flatten();
        let (label, total, free, ready) = match info {
            Some((l, t, f)) => (l, t, f, true),
            None => (String::new(), 0, 0, false),
        };
        let label = if !label.is_empty() {
            label
        } else {
            match kind {
                "fixed" => "Local Disk",
                "removable" => "USB Drive",
                "network" => "Network Drive",
                _ => "Drive",
            }
            .into()
        };
        out.push(Drive { root, label, kind, total, free, ready });
    }
    out
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) enum WatchEv {
    /// Something in the folder changed (at most one per 150 ms).
    Changed,
    /// The folder itself was deleted or renamed away.
    Gone,
}

/// A watch Windows tells us about before its drive goes: (notification, stop event, closed).
type Held = (isize, isize, Arc<AtomicBool>);
static HELD: Mutex<Vec<Held>> = Mutex::new(Vec::new());

/// Ask Windows to tell our window before the drive `h` is on is removed: an open handle would
/// make it refuse "Safely remove". 0 if it can't (a network drive, no window yet).
fn tell_before_removal(h: HANDLE) -> isize {
    let owner = super::ops::OWNER.load(Ordering::Relaxed);
    if owner == 0 {
        return 0;
    }
    let f = DEV_BROADCAST_HANDLE { dbch_size: std::mem::size_of::<DEV_BROADCAST_HANDLE>() as u32, dbch_devicetype: DBT_DEVTYP_HANDLE.0, dbch_handle: h, ..Default::default() };
    unsafe { RegisterDeviceNotificationW(HANDLE(owner as _), &f as *const _ as _, DEVICE_NOTIFY_WINDOW_HANDLE) }.map_or(0, |n| n.0 as isize)
}

/// Stop a watch and wait (a second at most) until its handle is closed.
fn close_now(stop: isize, closed: &AtomicBool) -> bool {
    unsafe {
        let _ = SetEvent(HANDLE(stop as _));
    }
    for _ in 0..200 {
        if closed.load(Ordering::SeqCst) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    false
}

/// The drive behind this notification is about to be removed: let go of it.
pub(super) fn let_go(notify: isize) {
    if let Ok(held) = HELD.lock() {
        held.iter().filter(|x| x.0 == notify).for_each(|(_, stop, closed)| {
            close_now(*stop, closed);
        });
    }
}

/// A running watch on one folder; dropping it stops the watch.
pub(super) struct Watch {
    stop: isize,
    notify: isize,
    #[cfg(test)]
    closed: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Drop for Watch {
    fn drop(&mut self) {
        if self.notify != 0 {
            if let Ok(mut held) = HELD.lock() {
                held.retain(|x| x.0 != self.notify);
            }
            unsafe {
                let _ = UnregisterDeviceNotification(HDEVNOTIFY(self.notify as _));
            }
        }
        unsafe {
            let _ = SetEvent(HANDLE(self.stop as _));
        }
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
        unsafe {
            let _ = CloseHandle(HANDLE(self.stop as _));
        }
    }
}

/// Watch `dir` (not its subfolders) until the returned `Watch` is dropped. None if its drive
/// can't be watched.
///
/// The open handle is on the drive's root, never on `dir`: Windows refuses to rename, move or
/// delete a folder while a handle is open on anything inside it, so watching `dir` itself would
/// lock every folder above it for LumiBar, Explorer and every app.
// ponytail: a folder on a volume mounted inside another (no drive letter) gets no live updates.
pub(super) fn watch(dir: &Path, on_change: Box<dyn Fn(WatchEv) + Send>) -> Option<Watch> {
    // Where it really is (through junctions, subst and short names): that's how changes are named.
    let real = std::fs::canonicalize(dir).unwrap_or_else(|_| verbatim(dir).into());
    let root = real.ancestors().last()?.to_path_buf();
    let inside = real.strip_prefix(&root).ok()?.to_string_lossy().trim_end_matches('\\').to_lowercase();
    let h = unsafe {
        CreateFileW(
            &HSTRING::from(root.as_path()),
            FILE_LIST_DIRECTORY.0,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            None,
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OVERLAPPED,
            None,
        )
        .ok()?
    };
    // (A mapped drive's real path is a UNC one.)
    let network = root.to_string_lossy().to_lowercase().starts_with(r"\\?\unc\");
    let stop = unsafe { CreateEventW(None, true, false, None).ok()? };
    let (hd, st) = (h.0 as isize, stop.0 as isize);
    let dir = dir.to_path_buf();
    let closed = Arc::new(AtomicBool::new(false));
    let closed2 = closed.clone();
    let notify = tell_before_removal(h);
    if notify != 0 {
        if let Ok(mut held) = HELD.lock() {
            held.push((notify, st, closed.clone()));
        }
    }
    let thread = std::thread::Builder::new()
        .name("files-watch".into())
        .spawn(move || {
            watch_loop(HANDLE(hd as _), HANDLE(st as _), &dir, &inside, network, &*on_change);
            unsafe {
                let _ = CloseHandle(HANDLE(hd as _));
            }
            closed2.store(true, Ordering::SeqCst);
        })
        .ok()?;
    Some(Watch {
        stop: st,
        notify,
        #[cfg(test)]
        closed,
        thread: Some(thread),
    })
}

/// What a change on the drive means for the watched folder.
#[derive(Debug, PartialEq)]
enum Touch {
    Nothing,
    /// Something directly in it changed.
    Inside,
    /// It, or a folder above it, was deleted or renamed.
    Itself,
}

/// `name` (relative to the drive) changed; `inside` is the watched folder there, lower-case.
fn touch(name: &str, action: u32, inside: &str) -> Touch {
    let name = name.to_lowercase();
    let parent = name.rsplit_once('\\').map_or("", |(p, _)| p);
    if parent == inside {
        return Touch::Inside;
    }
    let above = inside.strip_prefix(name.as_str()).is_some_and(|r| r.is_empty() || r.starts_with('\\'));
    if above && (action == FILE_ACTION_REMOVED.0 || action == FILE_ACTION_RENAMED_OLD_NAME.0) {
        return Touch::Itself;
    }
    Touch::Nothing
}

/// The changes in a filled ReadDirectoryChangesW buffer: (action, name).
fn changes(buf: &[u32]) -> Vec<(u32, String)> {
    let mut out = Vec::new();
    let mut at = 0;
    while at + 3 <= buf.len() {
        let (next, action, bytes) = (buf[at] as usize / 4, buf[at + 1], buf[at + 2] as usize);
        let words = &buf[at + 3..(at + 3 + bytes.div_ceil(4)).min(buf.len())];
        let wide: Vec<u16> = words.iter().flat_map(|w| [*w as u16, (*w >> 16) as u16]).take(bytes / 2).collect();
        out.push((action, String::from_utf16_lossy(&wide)));
        if next == 0 {
            break;
        }
        at += next;
    }
    out
}

fn watch_loop(h: HANDLE, stop: HANDLE, dir: &Path, inside: &str, network: bool, on_change: &dyn Fn(WatchEv)) {
    const FILTER: FILE_NOTIFY_CHANGE = FILE_NOTIFY_CHANGE(FILE_NOTIFY_CHANGE_FILE_NAME.0 | FILE_NOTIFY_CHANGE_DIR_NAME.0 | FILE_NOTIFY_CHANGE_SIZE.0 | FILE_NOTIFY_CHANGE_LAST_WRITE.0);
    let Ok(ev) = (unsafe { CreateEventW(None, true, false, None) }) else { return };
    // Room for a busy moment on the whole drive; Windows allows at most 64 KB over a network.
    let mut buf = vec![0u32; if network { 16 * 1024 } else { 128 * 1024 }];
    // When to report the changes seen so far. The rest of the drive is never quiet, so this is a
    // fixed time after the first change, not a pause in them.
    let mut due: Option<std::time::Instant> = None;
    'outer: loop {
        let mut ov = OVERLAPPED { hEvent: ev, ..Default::default() };
        let issued = unsafe { ReadDirectoryChangesW(h, buf.as_mut_ptr() as _, (buf.len() * 4) as u32, !inside.is_empty(), FILTER, None, Some(&mut ov), None) };
        if issued.is_err() {
            if !present(dir) {
                on_change(WatchEv::Gone);
            }
            break;
        }
        loop {
            let now = std::time::Instant::now();
            if due.is_some_and(|t| now >= t) {
                due = None;
                on_change(WatchEv::Changed);
            }
            let wait = due.map_or(INFINITE, |t| (t - now).as_millis() as u32 + 1);
            let r = unsafe { WaitForMultipleObjects(&[ev, stop], false, wait) };
            if r == WAIT_TIMEOUT {
                continue;
            }
            if r.0 == WAIT_OBJECT_0.0 + 1 {
                unsafe {
                    let _ = CancelIoEx(h, Some(&ov));
                    let mut n = 0;
                    let _ = GetOverlappedResult(h, &ov, &mut n, true);
                }
                break 'outer;
            }
            let mut n = 0u32;
            unsafe {
                let _ = GetOverlappedResult(h, &ov, &mut n, false);
                let _ = windows::Win32::System::Threading::ResetEvent(ev);
            }
            let seen: Vec<Touch> = changes(&buf[..n as usize / 4]).iter().map(|(a, name)| touch(name, *a, inside)).collect();
            // n == 0: more changed than the buffer holds, so it may have been this folder.
            if (n == 0 || seen.contains(&Touch::Itself)) && !present(dir) {
                on_change(WatchEv::Gone);
                break 'outer;
            }
            if n == 0 || seen.contains(&Touch::Inside) {
                due.get_or_insert_with(|| std::time::Instant::now() + Duration::from_millis(150));
            }
            // A busy drive changes all the time: let changes gather (Windows keeps them) and read
            // them together, rather than waking for each.
            if unsafe { WaitForSingleObject(stop, 100) } == WAIT_OBJECT_0 {
                break 'outer;
            }
            continue 'outer;
        }
    }
    unsafe {
        let _ = CloseHandle(ev);
    }
}

fn reg_dword(key: &str, name: &str) -> Option<u32> {
    let mut v = 0u32;
    let mut n = 4u32;
    unsafe { RegGetValueW(HKEY_CURRENT_USER, &HSTRING::from(key), &HSTRING::from(name), RRF_RT_REG_DWORD, None, Some(&mut v as *mut _ as _), Some(&mut n)).ok().ok()? };
    Some(v)
}

/// Explorer's "show hidden items" and "show file name extensions".
pub(super) fn explorer_prefs() -> (bool, bool) {
    const K: &str = r"Software\Microsoft\Windows\CurrentVersion\Explorer\Advanced";
    (reg_dword(K, "Hidden") == Some(1), reg_dword(K, "HideFileExt") == Some(0))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    /// A fresh, empty folder under %TEMP% for one test.
    pub(super) fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("lumifiles-test-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn set_hidden(p: &std::path::Path) {
        use windows::Win32::Storage::FileSystem::{SetFileAttributesW, FILE_ATTRIBUTE_HIDDEN};
        unsafe { SetFileAttributesW(&windows::core::HSTRING::from(p), FILE_ATTRIBUTE_HIDDEN).unwrap() };
    }

    fn names(v: &[Entry]) -> Vec<String> {
        v.iter().map(|e| e.name.clone()).collect()
    }

    #[test]
    fn lists_files_and_folders() {
        let d = tmp("list");
        std::fs::write(d.join("b.txt"), b"hello").unwrap();
        std::fs::create_dir(d.join("sub")).unwrap();
        std::fs::write(d.join(".hidden"), b"x").unwrap();
        set_hidden(&d.join(".hidden"));
        let mut v = list(&d, false).unwrap();
        v.sort_by(|a, b| a.name.cmp(&b.name));
        assert_eq!(names(&v), ["b.txt", "sub"]);
        assert_eq!(v[0].size, 5);
        assert_eq!(v[0].ext, "txt");
        assert!(v[1].dir);
        assert_eq!(v[0].path, d.join("b.txt").to_string_lossy());
        assert!(v[0].modified > 1_700_000_000_000, "unix ms");
        let all = list(&d, true).unwrap();
        let h = all.iter().find(|e| e.name == ".hidden").expect("hidden listed when asked");
        assert!(h.hidden);
    }

    #[test]
    fn natural_sort_matches_explorer() {
        let d = tmp("sort");
        for n in ["file10.txt", "file2.txt", "File1.txt", "a"] {
            std::fs::write(d.join(n), b"").unwrap();
        }
        let mut v = list(&d, false).unwrap();
        sort(&mut v, SortKey::Name, false);
        assert_eq!(names(&v), ["a", "File1.txt", "file2.txt", "file10.txt"]);
        std::fs::create_dir(d.join("z")).unwrap();
        let mut v = list(&d, false).unwrap();
        sort(&mut v, SortKey::Name, true);
        assert_eq!(v[0].name, "z", "folders first, also descending");
        assert_eq!(v[1].name, "file10.txt");
    }

    #[test]
    fn missing_and_denied() {
        assert!(matches!(list(std::path::Path::new(r"C:\does-not-exist-xyz-lumi"), false), Err(ListErr::Missing)));
        assert!(matches!(list(std::path::Path::new(r"C:\System Volume Information"), false), Err(ListErr::Denied)));
    }

    #[test]
    fn long_paths() {
        let mut d = tmp("long");
        while d.to_string_lossy().len() < 300 {
            d.push("a-fairly-long-folder-name-for-testing");
        }
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("deep.txt"), b"1").unwrap();
        let v = list(&d, false).unwrap();
        assert_eq!(names(&v), ["deep.txt"]);
        assert!(v[0].path.len() > 260);
        assert!(!v[0].path.starts_with(r"\\?\"));
    }

    #[test]
    fn unavailable_drive() {
        let mask = unsafe { windows::Win32::Storage::FileSystem::GetLogicalDrives() };
        let free = (b'D'..=b'Z').find(|c| mask & (1 << (c - b'A')) == 0).expect("a free drive letter");
        let root = format!("{}:\\", free as char);
        assert!(matches!(list(std::path::Path::new(&root), false), Err(ListErr::Unavailable)));
    }

    #[test]
    fn places_and_drives() {
        let p = places();
        let dl = p.iter().find(|p| p.key == "downloads").expect("downloads place");
        assert!(std::path::Path::new(&dl.path).is_dir());
        assert_eq!(p.len(), 6);
        let d = drives();
        let c = d.iter().find(|d| d.root.eq_ignore_ascii_case(r"C:\")).expect("C: drive");
        assert_eq!(c.kind, "fixed");
        assert!(c.ready && c.total > c.free && c.free > 0);
    }

    fn watcher(dir: &std::path::Path) -> (Watch, std::sync::mpsc::Receiver<WatchEv>) {
        let (tx, rx) = std::sync::mpsc::channel();
        let tx = std::sync::Mutex::new(tx);
        let w = watch(dir, Box::new(move |e| {
            let _ = tx.lock().unwrap().send(e);
        }))
        .expect("watching");
        (w, rx)
    }

    #[test]
    fn watch_sees_new_file() {
        let d = tmp("watch-new");
        let (_w, rx) = watcher(&d);
        std::thread::sleep(Duration::from_millis(100));
        std::fs::write(d.join("new.txt"), b"1").unwrap();
        assert_eq!(rx.recv_timeout(Duration::from_secs(2)).ok(), Some(WatchEv::Changed));
    }

    #[test]
    fn watching_a_folder_never_locks_the_ones_above_it() {
        // Windows refuses to rename, move or delete a folder while a handle is open on anything
        // inside it: a watch on X\\sub must not stop anyone (us, Explorer, an app) renaming X.
        let d = tmp("watch-lock");
        let (x, y) = (d.join("X"), d.join("Y"));
        std::fs::create_dir_all(x.join("sub")).unwrap();
        let (_w, rx) = watcher(&x.join("sub"));
        std::thread::sleep(Duration::from_millis(100));
        std::fs::write(x.join("sub").join("a.txt"), b"1").unwrap();
        assert_eq!(rx.recv_timeout(Duration::from_secs(2)).ok(), Some(WatchEv::Changed), "still live");
        std::fs::rename(&x, &y).expect("the parent can be renamed while a subfolder is watched");
        std::fs::remove_dir_all(&y).expect("and deleted");
    }

    #[test]
    fn what_a_change_on_the_drive_means() {
        let (gone, old, changed) = (FILE_ACTION_REMOVED.0, FILE_ACTION_RENAMED_OLD_NAME.0, FILE_ACTION_MODIFIED.0);
        let t = |name, action| touch(name, action, r"users\you\docs");
        assert_eq!(t(r"Users\you\Docs\a.txt", changed), Touch::Inside);
        assert_eq!(t(r"Users\you\Docs\sub\a.txt", changed), Touch::Nothing, "deeper");
        assert_eq!(t(r"Users\you\Docs2", gone), Touch::Nothing);
        assert_eq!(t(r"Users\you\Doc", gone), Touch::Nothing);
        assert_eq!(t(r"Users\you", old), Touch::Itself);
        assert_eq!(t(r"Users\you\Docs", gone), Touch::Itself);
        assert_eq!(t(r"Users\you", changed), Touch::Nothing);
        assert_eq!(touch("a.txt", changed, ""), Touch::Inside, "the drive itself");
    }

    #[test]
    fn watch_ignores_the_rest_of_the_drive() {
        let d = tmp("watch-scope");
        std::fs::create_dir_all(d.join("in").join("deep")).unwrap();
        std::fs::create_dir_all(d.join("in2")).unwrap();
        let (_w, rx) = watcher(&d.join("in"));
        std::thread::sleep(Duration::from_millis(100));
        std::fs::write(d.join("in2").join("a.txt"), b"1").unwrap();
        assert!(rx.recv_timeout(Duration::from_millis(600)).is_err(), "a neighbour whose name starts the same");
    }

    #[test]
    fn watch_reports_gone() {
        let d = tmp("watch-gone").join("x");
        std::fs::create_dir_all(&d).unwrap();
        let (_w, rx) = watcher(&d);
        std::thread::sleep(Duration::from_millis(100));
        std::fs::remove_dir_all(&d).unwrap();
        let end = std::time::Instant::now() + Duration::from_secs(2);
        let mut gone = false;
        while let Some(left) = end.checked_duration_since(std::time::Instant::now()) {
            match rx.recv_timeout(left) {
                Ok(WatchEv::Gone) => {
                    gone = true;
                    break;
                }
                Ok(_) => {}
                Err(_) => break,
            }
        }
        assert!(gone, "Gone reported");
    }

    #[test]
    fn an_ejected_drive_is_let_go_at_once() {
        let d = tmp("watch-eject");
        let (w, rx) = watcher(&d);
        assert!(close_now(w.stop, &w.closed), "its handle is closed");
        assert_eq!(rx.recv_timeout(Duration::from_secs(1)), Err(std::sync::mpsc::RecvTimeoutError::Disconnected), "and whoever listens hears it");
    }

    #[test]
    fn drop_stops() {
        let d = tmp("watch-drop");
        let (w, rx) = watcher(&d);
        drop(w);
        std::thread::sleep(Duration::from_millis(600));
        std::fs::write(d.join("late.txt"), b"1").unwrap();
        assert!(rx.recv_timeout(Duration::from_millis(500)).is_err(), "no events after drop");
    }

    fn found(root: &std::path::Path, q: &str) -> Vec<String> {
        let cancel = std::sync::atomic::AtomicBool::new(false);
        let mut out = Vec::new();
        search(root, q, false, &cancel, |b| {
            out.extend(b.into_iter().map(|e| e.name));
            true
        });
        out.sort();
        out
    }

    #[test]
    fn search_finds_nested() {
        let d = tmp("search");
        std::fs::create_dir_all(d.join("a").join("b")).unwrap();
        std::fs::create_dir_all(d.join("c")).unwrap();
        std::fs::write(d.join("a").join("b").join("Report-2026.pdf"), b"").unwrap();
        std::fs::write(d.join("c").join("report.txt"), b"").unwrap();
        std::fs::write(d.join("c").join("other.txt"), b"").unwrap();
        assert_eq!(found(&d, "report"), ["Report-2026.pdf", "report.txt"]);
    }

    #[test]
    fn search_cancels() {
        let d = tmp("search-cancel");
        for i in 0..5 {
            let sub = d.join(format!("d{i}"));
            std::fs::create_dir_all(&sub).unwrap();
            for j in 0..300 {
                std::fs::write(sub.join(format!("hit-{j}.txt")), b"").unwrap();
            }
        }
        let cancel = std::sync::atomic::AtomicBool::new(false);
        let mut batches = 0;
        search(&d, "hit", false, &cancel, |_| {
            batches += 1;
            cancel.store(true, std::sync::atomic::Ordering::SeqCst);
            true
        });
        assert_eq!(batches, 1, "nothing after cancel");
    }

    #[test]
    fn search_stops_when_client_gone() {
        // A query with no hits must still check in, so a closed stream stops the walk.
        let cancel = std::sync::atomic::AtomicBool::new(false);
        let t = std::time::Instant::now();
        let mut calls = 0;
        search(std::path::Path::new(r"C:\Windows"), "zzqq-no-such-name-xx", false, &cancel, |_| {
            calls += 1;
            false
        });
        assert!(calls >= 1, "checked in");
        assert!(t.elapsed() < Duration::from_secs(3), "stopped early ({:?})", t.elapsed());
    }

    #[test]
    fn search_skips_junction_loop() {
        let d = tmp("search-loop");
        std::fs::write(d.join("needle.txt"), b"").unwrap();
        let made = std::process::Command::new("cmd").args(["/c", "mklink", "/J"]).arg(d.join("loop")).arg(&d).output().map(|o| o.status.success()).unwrap_or(false);
        if !made {
            eprintln!("mklink /J unavailable; skipped");
            return;
        }
        let t = std::time::Instant::now();
        assert_eq!(found(&d, "needle"), ["needle.txt"]);
        assert!(t.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn error_codes_serialise() {
        assert_eq!(ListErr::Denied.code(), "denied");
        assert_eq!(ListErr::Missing.code(), "missing");
        assert_eq!(ListErr::Unavailable.code(), "unavailable");
    }
}
