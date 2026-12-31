//! ZIPs open like folders. The first look unpacks one into LumiBar's own cache, so previews,
//! opening, copying and dragging out all work as on any folder; the page shows it at the ZIP's
//! place and doesn't let anything in it be changed (the ZIP itself never is). Copies go after three
//! days. What can't be read here (a password, damage, too big) is left to Windows.

use std::fs::File;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

/// More than this unpacked is left to Windows.
const MAX: u64 = 4 << 30;
const KEEP: Duration = Duration::from_secs(3 * 24 * 3600);

/// Where the copies live. The Store version's AppData is redirected: other apps (a drop, "Open
/// with") need the folder's real name.
fn base() -> Option<PathBuf> {
    let d = PathBuf::from(std::env::var_os("LOCALAPPDATA")?).join("LumiBar").join("Zips");
    std::fs::create_dir_all(&d).ok()?;
    let real = d.canonicalize().ok()?;
    Some(PathBuf::from(real.to_string_lossy().trim_start_matches(r"\\?\")))
}

pub(super) fn is_copy(path: &str) -> bool {
    base().is_some_and(|b| path.to_lowercase().starts_with(&format!("{}\\", b.to_string_lossy().to_lowercase())))
}

/// The folder with what's in `zip`, unpacked now if it isn't yet.
pub(super) fn open(zip: &str) -> Result<String, String> {
    open_in(&base().ok_or("no place to unpack to")?, Path::new(zip))
}

fn open_in(base: &Path, zip: &Path) -> Result<String, String> {
    use std::hash::{Hash, Hasher};
    let m = std::fs::metadata(zip).map_err(|e| e.to_string())?;
    let mut h = std::collections::hash_map::DefaultHasher::new();
    (zip.to_string_lossy().to_lowercase(), m.len(), m.modified().ok()).hash(&mut h);
    let slot = base.join(format!("{:016x}", h.finish()));
    let dir = slot.join(zip.file_name().ok_or("no name")?);
    static ONE: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _one = ONE.lock().unwrap_or_else(|e| e.into_inner());
    clean(base, &slot);
    if !dir.is_dir() {
        let part = slot.join("part");
        let _ = std::fs::remove_dir_all(&part);
        std::fs::create_dir_all(&part).map_err(|e| e.to_string())?;
        if let Err(e) = unpack(zip, &part, MAX).and_then(|_| std::fs::rename(&part, &dir).map_err(|e| e.to_string())) {
            let _ = std::fs::remove_dir_all(&slot);
            return Err(e);
        }
    }
    let _ = std::fs::write(slot.join("used"), b""); // its time says when it was last wanted
    Ok(dir.to_string_lossy().into_owned())
}

/// Drop the copies nobody looked at for a while.
fn clean(base: &Path, keep: &Path) {
    for e in std::fs::read_dir(base).into_iter().flatten().flatten() {
        let used = std::fs::metadata(e.path().join("used")).or_else(|_| e.metadata()).and_then(|m| m.modified()).unwrap_or(SystemTime::now());
        if e.path() != keep && used.elapsed().is_ok_and(|t| t > KEEP) {
            let _ = std::fs::remove_dir_all(e.path());
        }
    }
}

/// An entry's place under the folder; None for one that points outside it.
fn inside(name: &str) -> Option<PathBuf> {
    let mut out = PathBuf::new();
    for part in name.split(['/', '\\']).filter(|p| !p.is_empty() && *p != ".") {
        if part == ".." {
            return None;
        }
        // What Windows can't have in a name (":" would also write a hidden stream).
        let s: String = part.chars().map(|c| if c < ' ' || "<>:\"|?*".contains(c) { '_' } else { c }).collect();
        let s = s.trim_end_matches(['.', ' ']);
        out.push(if s.is_empty() { "_" } else { s });
    }
    (!out.as_os_str().is_empty()).then_some(out)
}

fn unpack(zip: &Path, to: &Path, max: u64) -> Result<(), String> {
    let mut z = zip::ZipArchive::new(File::open(zip).map_err(|e| e.to_string())?).map_err(|e| e.to_string())?;
    // "Downloaded from the internet" goes on to the files, as Windows does it: its warnings stay.
    let mark = std::fs::read(format!("{}:Zone.Identifier", zip.to_string_lossy())).ok();
    let mut left = max;
    for i in 0..z.len() {
        let mut f = z.by_index(i).map_err(|e| e.to_string())?; // also: it needs a password
        let Some(p) = inside(f.name()).map(|p| to.join(p)) else { continue };
        if f.is_dir() {
            std::fs::create_dir_all(&p).map_err(|e| e.to_string())?;
            continue;
        }
        if let Some(d) = p.parent() {
            std::fs::create_dir_all(d).map_err(|e| e.to_string())?;
        }
        let mut out = File::create(&p).map_err(|e| e.to_string())?;
        // Count what really comes out: the size a ZIP claims can be a lie.
        let n = std::io::copy(&mut (&mut f).take(left + 1), &mut out).map_err(|e| e.to_string())?;
        left = left.checked_sub(n).ok_or("too big")?;
        if let Some(t) = f.last_modified().and_then(modified) {
            let _ = out.set_modified(t);
        }
        drop(out);
        if let Some(m) = &mark {
            let _ = File::create(format!("{}:Zone.Identifier", p.to_string_lossy())).and_then(|mut s| s.write_all(m));
        }
    }
    Ok(())
}

/// A ZIP's date (local time) as the PC's.
fn modified(d: zip::DateTime) -> Option<SystemTime> {
    use windows::Win32::Foundation::{FILETIME, SYSTEMTIME};
    use windows::Win32::System::Time::{SystemTimeToFileTime, TzSpecificLocalTimeToSystemTime};
    let local = SYSTEMTIME { wYear: d.year(), wMonth: d.month() as u16, wDay: d.day() as u16, wHour: d.hour() as u16, wMinute: d.minute() as u16, wSecond: d.second() as u16, ..Default::default() };
    let (mut utc, mut ft) = (SYSTEMTIME::default(), FILETIME::default());
    unsafe {
        TzSpecificLocalTimeToSystemTime(None, &local, &mut utc).ok()?;
        SystemTimeToFileTime(&utc, &mut ft).ok()?;
    }
    let t = ((ft.dwHighDateTime as u64) << 32) | ft.dwLowDateTime as u64; // 100 ns since 1601
    SystemTime::UNIX_EPOCH.checked_add(Duration::from_nanos(t.checked_sub(116_444_736_000_000_000)?.checked_mul(100)?))
}

#[cfg(test)]
mod tests {
    use super::*;
    use zip::write::SimpleFileOptions;

    #[test]
    fn opens_like_a_folder_and_stays_inside_it() {
        let d = std::env::temp_dir().join(format!("lumibar-unzip-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let zip = d.join("é notes.zip");
        let mut w = zip::ZipWriter::new(File::create(&zip).unwrap());
        for (n, t) in [("sub/नमस्ते.txt", "hi"), ("../out.txt", "no"), ("C:/x.txt", "x"), ("a.txt:evil", "e")] {
            w.start_file(n, SimpleFileOptions::default()).unwrap();
            w.write_all(t.as_bytes()).unwrap();
        }
        w.finish().unwrap();
        std::fs::write(format!("{}:Zone.Identifier", zip.to_string_lossy()), "[ZoneTransfer]\r\nZoneId=3").unwrap();
        let base = d.join("cache");
        let dir = PathBuf::from(open_in(&base, &zip).unwrap());
        assert_eq!(dir.file_name(), zip.file_name());
        let hi = dir.join("sub").join("नमस्ते.txt");
        assert_eq!(std::fs::read_to_string(&hi).unwrap(), "hi");
        assert!(std::fs::read_to_string(format!("{}:Zone.Identifier", hi.to_string_lossy())).unwrap().contains("ZoneId=3"));
        assert!(!base.join("out.txt").exists() && !dir.parent().unwrap().join("out.txt").exists());
        assert!(dir.join("C_").join("x.txt").exists() && dir.join("a.txt_evil").exists());
        // Again: the same copy. Too much inside, or not a ZIP: an error and nothing left behind.
        std::fs::write(dir.join("mine"), "").unwrap();
        assert_eq!(PathBuf::from(open_in(&base, &zip).unwrap()), dir);
        assert!(dir.join("mine").exists());
        assert!(unpack(&zip, &d.join("small"), 1).is_err());
        let bad = d.join("bad.zip");
        std::fs::write(&bad, "nope").unwrap();
        assert!(open_in(&base, &bad).is_err());
        assert_eq!(std::fs::read_dir(&base).unwrap().count(), 1);
        std::fs::remove_dir_all(&d).unwrap();
    }
}
