//! What Lumi Files needs the Windows shell for: thumbnails (as PNG), opening files, Explorer,
//! recent files and Quick Access pins. Shell calls run on a small pool of COM (STA) threads so
//! a slow thumbnail never holds up the server or the UI.

use std::sync::mpsc::{self, Receiver, SyncSender};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use windows::core::{Interface, HSTRING, PCWSTR};
use windows::Win32::Foundation::{HGLOBAL, SIZE};
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::Graphics::Imaging::*;
use windows::Win32::Storage::FileSystem::WIN32_FIND_DATAW;
use windows::Win32::System::Com::StructuredStorage::{CreateStreamOnHGlobal, GetHGlobalFromStream};
use windows::Win32::System::Com::*;
use windows::Win32::System::Memory::{GlobalLock, GlobalSize, GlobalUnlock};
use windows::Win32::System::SystemServices::SFGAO_FILESYSTEM;
use windows::Win32::UI::Shell::PropertiesSystem::{PSGetPropertyKeyFromName, PROPERTYKEY};
pub(super) use windows::Win32::UI::Shell::{SIIGBF, SIIGBF_BIGGERSIZEOK, SIIGBF_ICONONLY, SIIGBF_INCACHEONLY, SIIGBF_THUMBNAILONLY};
use windows::Win32::UI::Shell::*;
use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

type Job = Box<dyn FnOnce() + Send>;

fn pool() -> &'static SyncSender<Job> {
    static POOL: OnceLock<SyncSender<Job>> = OnceLock::new();
    POOL.get_or_init(|| {
        let (tx, rx) = mpsc::sync_channel::<Job>(64);
        let rx: Arc<Mutex<Receiver<Job>>> = Arc::new(Mutex::new(rx));
        for i in 0..2 {
            let rx = rx.clone();
            let _ = std::thread::Builder::new().name(format!("files-shell-{i}")).spawn(move || {
                unsafe {
                    let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
                }
                loop {
                    let job = { rx.lock().unwrap().recv() };
                    match job {
                        Ok(j) => j(),
                        Err(_) => break,
                    }
                }
            });
        }
        tx
    })
}

/// Run `f` on a shell (COM STA) thread and wait up to `wait` for its answer. None when the
/// queue is full or `f` takes too long (it may still finish; its answer is dropped).
pub(super) fn on_shell<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static, wait: Duration) -> Option<T> {
    let (tx, rx) = mpsc::channel();
    pool()
        .try_send(Box::new(move || {
            let _ = tx.send(f());
        }))
        .ok()?;
    rx.recv_timeout(wait).ok()
}

#[derive(Debug)]
pub(super) enum ThumbErr {
    /// Windows has no thumbnail for this kind of file.
    None,
    /// The file couldn't be read.
    Failed,
}

/// The shell item for `path`.
pub(super) fn item_for(path: &str) -> windows::core::Result<IShellItem> {
    unsafe { SHCreateItemFromParsingName(&HSTRING::from(path), None) }
}

/// Thumbnails only, never the file's icon; for a file that lives in the cloud, only what's
/// already cached (asking would download it).
pub(super) fn thumb_flags(online_only: bool) -> SIIGBF {
    let mut f = SIIGBF_THUMBNAILONLY.0 | SIIGBF_BIGGERSIZEOK.0;
    if online_only {
        f |= SIIGBF_INCACHEONLY.0;
    }
    SIIGBF(f)
}

/// 32-bit BGRA from the shell → straight alpha for PNG. All-zero alpha means "no alpha".
pub(super) fn fix_alpha(px: &mut [u8]) {
    if px.chunks_exact(4).all(|p| p[3] == 0) {
        px.chunks_exact_mut(4).for_each(|p| p[3] = 255);
        return;
    }
    for p in px.chunks_exact_mut(4) {
        let a = p[3] as u32;
        if a > 0 && a < 255 {
            for c in &mut p[..3] {
                *c = ((*c as u32 * 255 + a / 2) / a).min(255) as u8;
            }
        }
    }
}

/// Windows' thumbnail of `path`, at most `px` on its longer side, as PNG. Call on a shell thread.
pub(super) fn thumbnail_png(path: &str, px: u32, online_only: bool) -> Result<Vec<u8>, ThumbErr> {
    unsafe {
        let item: IShellItemImageFactory = item_for(path).and_then(|i| i.cast()).map_err(|_| ThumbErr::Failed)?;
        let side = px.clamp(16, 2048) as i32;
        let hbm = item.GetImage(SIZE { cx: side, cy: side }, thumb_flags(online_only)).map_err(|_| ThumbErr::None)?;
        let r = bitmap_png(hbm);
        let _ = DeleteObject(hbm);
        r.ok_or(ThumbErr::Failed)
    }
}

/// The icon Windows shows for `path` (its app's icon), as PNG. Call on a shell thread.
pub(super) fn icon_png(path: &str, px: u32) -> Result<Vec<u8>, ThumbErr> {
    unsafe {
        let item: IShellItemImageFactory = item_for(path).and_then(|i| i.cast()).map_err(|_| ThumbErr::Failed)?;
        let side = px.clamp(16, 256) as i32;
        let hbm = item.GetImage(SIZE { cx: side, cy: side }, SIIGBF(SIIGBF_ICONONLY.0 | SIIGBF_BIGGERSIZEOK.0)).map_err(|_| ThumbErr::None)?;
        let r = bitmap_png(hbm);
        let _ = DeleteObject(hbm);
        r.ok_or(ThumbErr::Failed)
    }
}

unsafe fn bitmap_png(hbm: HBITMAP) -> Option<Vec<u8>> {
    let mut bm = BITMAP::default();
    if GetObjectW(hbm, std::mem::size_of::<BITMAP>() as i32, Some(&mut bm as *mut _ as _)) == 0 {
        return None;
    }
    let (w, h) = (bm.bmWidth, bm.bmHeight.abs());
    let mut bi = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: w,
            biHeight: -h, // top-down
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };
    let mut px = vec![0u8; (w * h * 4) as usize];
    let dc = GetDC(None);
    let lines = GetDIBits(dc, hbm, 0, h as u32, Some(px.as_mut_ptr() as _), &mut bi, DIB_RGB_COLORS);
    ReleaseDC(None, dc);
    if lines == 0 {
        return None;
    }
    fix_alpha(&mut px);
    encode_png(w as u32, h as u32, &px)
}

unsafe fn encode_png(w: u32, h: u32, bgra: &[u8]) -> Option<Vec<u8>> {
    let f: IWICImagingFactory = CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER).ok()?;
    let stream = CreateStreamOnHGlobal(HGLOBAL::default(), true).ok()?;
    let enc = f.CreateEncoder(&GUID_ContainerFormatPng, std::ptr::null()).ok()?;
    enc.Initialize(&stream, WICBitmapEncoderNoCache).ok()?;
    let mut frame = None;
    enc.CreateNewFrame(&mut frame, std::ptr::null_mut()).ok()?;
    let frame = frame?;
    frame.Initialize(None).ok()?;
    frame.SetSize(w, h).ok()?;
    let mut fmt = GUID_WICPixelFormat32bppBGRA;
    frame.SetPixelFormat(&mut fmt).ok()?;
    frame.WritePixels(h, w * 4, bgra).ok()?;
    frame.Commit().ok()?;
    enc.Commit().ok()?;
    let hg = GetHGlobalFromStream(&stream).ok()?;
    let n = GlobalSize(hg);
    let p = GlobalLock(hg) as *const u8;
    if p.is_null() {
        return None;
    }
    let out = std::slice::from_raw_parts(p, n).to_vec();
    let _ = GlobalUnlock(hg);
    // The stream's size can be smaller than the HGLOBAL's: trim to the PNG's end (IEND + CRC).
    let end = out.windows(4).rposition(|w| w == b"IEND").map(|i| i + 8).unwrap_or(out.len());
    Some(out[..end].to_vec())
}

/// `open` on a thread of its own, so a question from Windows ("allow this app to make changes?")
/// doesn't hold up the thumbnails. False only when it failed; still busy after `wait` isn't that.
pub(super) fn open_wait(path: String, wait: Duration) -> bool {
    let (tx, rx) = mpsc::channel();
    let spawned = std::thread::Builder::new().name("files-open".into()).spawn(move || unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let _ = tx.send(open(&path));
        CoUninitialize();
    });
    spawned.is_ok() && !matches!(rx.recv_timeout(wait), Ok(false))
}

/// The folder a file starts in: its own, as from Explorer (scripts use relative paths).
fn start_dir(path: &str) -> HSTRING {
    std::path::Path::new(path).parent().map(|d| HSTRING::from(d.as_os_str())).unwrap_or_default()
}

/// Open with the file's default action (what a double-click in Explorer does). Shell thread.
pub(super) fn open(path: &str) -> bool {
    let file = HSTRING::from(path);
    let mut sei = SHELLEXECUTEINFOW {
        cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOASYNC,
        lpFile: PCWSTR(file.as_ptr()),
        nShow: SW_SHOWNORMAL.0,
        ..Default::default()
    };
    unsafe {
        // Beyond 260 characters a plain path isn't accepted; the item's ID list always is.
        if path.len() >= 260 {
            let Ok(pidl) = item_for(path).and_then(|i| SHGetIDListFromObject(&i)) else { return false };
            sei.fMask |= SEE_MASK_IDLIST;
            sei.lpFile = PCWSTR::null();
            sei.lpIDList = pidl as _;
            let ok = ShellExecuteExW(&mut sei).is_ok();
            CoTaskMemFree(Some(pidl as _));
            return ok;
        }
        let dir = start_dir(path);
        if !dir.is_empty() {
            sei.lpDirectory = PCWSTR(dir.as_ptr());
        }
        ShellExecuteExW(&mut sei).is_ok()
    }
}

/// Show `path` in Explorer: the file selected in its folder, or the folder itself.
pub(super) fn open_in_explorer(path: &str, select: bool) -> bool {
    use std::os::windows::process::CommandExt;
    let arg = if select { format!("/select,\"{path}\"") } else { format!("\"{path}\"") };
    super::takeover::pass(); // asked for Explorer: don't catch this window
    std::process::Command::new("explorer.exe").raw_arg(arg).spawn().is_ok()
}

fn known_path(id: &windows::core::GUID) -> Option<String> {
    unsafe {
        let p = SHGetKnownFolderPath(id, KF_FLAG_DEFAULT, None).ok()?;
        let s = p.to_string().ok();
        CoTaskMemFree(Some(p.0 as _));
        s
    }
}

/// Files Windows lists under Recent, newest first, that still exist. Shell thread.
pub(super) fn recent_files(max: usize) -> Vec<String> {
    let Some(dir) = known_path(&FOLDERID_Recent) else { return Vec::new() };
    let mut links: Vec<(std::time::SystemTime, std::path::PathBuf)> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.path().extension().is_some_and(|x| x.eq_ignore_ascii_case("lnk")))
        .filter_map(|e| Some((e.metadata().ok()?.modified().ok()?, e.path())))
        .collect();
    links.sort_by(|a, b| b.0.cmp(&a.0));
    let mut out = Vec::new();
    for (_, lnk) in links {
        if out.len() >= max {
            break;
        }
        if let Some(t) = link_target(&lnk) {
            if std::path::Path::new(&t).is_file() && !out.contains(&t) {
                out.push(t);
            }
        }
    }
    out
}

/// The newest `max` recent files with their Windows icons (PNG), for the dashboard. Blocks: worker
/// threads only.
pub(crate) fn recent_with_icons(max: usize) -> Vec<(String, Option<Vec<u8>>)> {
    let files = on_shell(move || recent_files(max), Duration::from_secs(5)).unwrap_or_default();
    files.into_iter().map(|p| (p.clone(), on_shell(move || icon_png(&p, 32).ok(), Duration::from_secs(2)).flatten())).collect()
}

fn link_target(lnk: &std::path::Path) -> Option<String> {
    unsafe {
        let sl: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER).ok()?;
        sl.cast::<IPersistFile>().ok()?.Load(&HSTRING::from(lnk), STGM_READ).ok()?;
        let mut buf = [0u16; 1024];
        let mut fd = WIN32_FIND_DATAW::default();
        sl.GetPath(&mut buf, &mut fd, SLGP_RAWPATH.0 as u32).ok()?;
        let s = String::from_utf16_lossy(&buf[..buf.iter().position(|&c| c == 0).unwrap_or(0)]);
        (!s.is_empty()).then_some(s)
    }
}

/// Folders pinned to Quick Access (Explorer's pins), as paths. Empty on any failure. Shell thread.
pub(super) fn quick_access_pins() -> Vec<String> {
    unsafe {
        let mut key = PROPERTYKEY::default();
        if PSGetPropertyKeyFromName(&HSTRING::from("System.Home.IsPinned"), &mut key).is_err() {
            return Vec::new();
        }
        let Ok(qa) = SHCreateItemFromParsingName::<_, _, IShellItem>(&HSTRING::from("shell:::{679f85cb-0220-4080-b29b-5540cc05aab6}"), None) else { return Vec::new() };
        let Ok(items) = qa.BindToHandler::<_, IEnumShellItems>(None, &BHID_EnumItems) else { return Vec::new() };
        let mut out = Vec::new();
        loop {
            let mut one = [None];
            let mut n = 0u32;
            if items.Next(&mut one, Some(&mut n)).is_err() || n == 0 {
                break;
            }
            let Some(it) = one[0].take() else { break };
            let pinned = it.cast::<IShellItem2>().ok().and_then(|i2| i2.GetBool(&key).ok()).is_some_and(|b| b.as_bool());
            let fs = it.GetAttributes(SFGAO_FILESYSTEM).is_ok_and(|a| a.0 & SFGAO_FILESYSTEM.0 != 0);
            if pinned && fs {
                if let Ok(p) = it.GetDisplayName(SIGDN_FILESYSPATH) {
                    if let Ok(s) = p.to_string() {
                        if std::path::Path::new(&s).is_dir() {
                            out.push(s);
                        }
                    }
                    CoTaskMemFree(Some(p.0 as _));
                }
            }
        }
        out
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::time::Duration;

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("lumifiles-shell-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    /// A 64×64 24-bit BMP, red-to-blue gradient.
    pub(in crate::plugins::files) fn bmp() -> Vec<u8> {
        let (w, h) = (64u32, 64u32);
        let row = (w * 3 + 3) & !3;
        let size = 54 + row * h;
        let mut b = Vec::with_capacity(size as usize);
        b.extend_from_slice(b"BM");
        b.extend_from_slice(&size.to_le_bytes());
        b.extend_from_slice(&[0; 4]);
        b.extend_from_slice(&54u32.to_le_bytes());
        b.extend_from_slice(&40u32.to_le_bytes());
        b.extend_from_slice(&w.to_le_bytes());
        b.extend_from_slice(&h.to_le_bytes());
        b.extend_from_slice(&1u16.to_le_bytes());
        b.extend_from_slice(&24u16.to_le_bytes());
        b.extend_from_slice(&[0; 24]);
        for y in 0..h {
            for x in 0..w {
                b.extend_from_slice(&[(x * 4) as u8, 40, (255 - y * 4) as u8]);
            }
            b.resize(b.len() + (row - w * 3) as usize, 0);
        }
        b
    }

    fn thumb(p: &std::path::Path, px: u32) -> Result<Vec<u8>, ThumbErr> {
        let s = p.to_string_lossy().to_string();
        on_shell(move || thumbnail_png(&s, px, false), Duration::from_secs(10)).expect("shell pool answered")
    }

    #[test]
    fn files_start_in_their_own_folder() {
        assert_eq!(start_dir(r"C:\Tools\run.bat").to_string(), r"C:\Tools");
        assert_eq!(start_dir(r"C:\run.bat").to_string(), "C:\\");
        assert!(start_dir("C:\\").is_empty());
    }

    #[test]
    fn png_thumbnail_for_image() {
        let p = tmp("img").join("pic.bmp");
        std::fs::write(&p, bmp()).unwrap();
        let png = thumb(&p, 96).expect("a thumbnail");
        assert!(png.starts_with(b"\x89PNG\r\n\x1a\n"), "PNG bytes");
    }

    #[test]
    fn text_file_has_its_app_icon() {
        let p = tmp("icon").join("notes.txt");
        std::fs::write(&p, b"hi").unwrap();
        let s = p.to_string_lossy().to_string();
        let png = on_shell(move || icon_png(&s, 32), Duration::from_secs(10)).expect("shell pool answered").expect("an icon");
        assert!(png.starts_with(b"\x89PNG\r\n\x1a\n"), "PNG bytes");
    }

    #[test]
    fn text_has_no_thumbnail() {
        let p = tmp("txt").join("notes.txt");
        std::fs::write(&p, b"hello").unwrap();
        assert!(matches!(thumb(&p, 96), Err(ThumbErr::None)));
    }

    #[test]
    fn odd_names_round_trip() {
        let p = tmp("odd").join("a #%&+ é.bmp");
        std::fs::write(&p, bmp()).unwrap();
        assert!(thumb(&p, 96).is_ok());
    }

    #[test]
    fn missing_file_fails() {
        assert!(matches!(thumb(std::path::Path::new(r"C:\nope-lumi\x.bmp"), 96), Err(ThumbErr::Failed)));
    }

    #[test]
    fn opaque_bitmaps_get_full_alpha() {
        // Shell thumbnails of photos often come with alpha 0 everywhere: show them opaque.
        let mut px = vec![10, 20, 30, 0, 40, 50, 60, 0];
        fix_alpha(&mut px);
        assert_eq!(px, [10, 20, 30, 255, 40, 50, 60, 255]);
        // Real alpha is premultiplied by Windows: undo that for PNG.
        let mut px = vec![50, 50, 50, 128, 0, 0, 0, 0];
        fix_alpha(&mut px);
        assert_eq!(px, [100, 100, 100, 128, 0, 0, 0, 0]);
    }

    #[test]
    fn online_only_never_downloads() {
        assert!(thumb_flags(true).0 & SIIGBF_INCACHEONLY.0 != 0);
        assert!(thumb_flags(false).0 & SIIGBF_INCACHEONLY.0 == 0);
        assert!(thumb_flags(false).0 & SIIGBF_THUMBNAILONLY.0 != 0);
    }

    #[test]
    fn recent_is_files() {
        let r = on_shell(|| recent_files(20), Duration::from_secs(10)).expect("answered");
        eprintln!("recent: {} files", r.len());
        for p in r {
            assert!(std::path::Path::new(&p).is_file(), "{p}");
        }
    }

    #[test]
    fn pins_are_folders() {
        let r = on_shell(quick_access_pins, Duration::from_secs(10)).expect("answered");
        eprintln!("pins: {r:?}");
        for p in r {
            assert!(std::path::Path::new(&p).is_dir(), "{p}");
        }
    }

    fn long_dir(name: &str) -> PathBuf {
        let mut d = tmp(name);
        while d.to_string_lossy().len() < 300 {
            d.push("a-fairly-long-folder-name-for-testing");
        }
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn long_path_thumbnail() {
        let p = long_dir("long-thumb").join("deep.bmp");
        std::fs::write(&p, bmp()).unwrap();
        assert!(p.to_string_lossy().len() > 260);
        assert!(thumb(&p, 96).is_ok(), "thumbnail beyond 260 characters");
    }

    #[test]
    fn long_path_can_be_opened() {
        // Opening goes through the item's ID list, which the shell accepts at any length.
        let p = long_dir("long-open").join("deep.txt");
        std::fs::write(&p, b"x").unwrap();
        let s = p.to_string_lossy().to_string();
        let ok = on_shell(move || item_for(&s).and_then(|i| unsafe { SHGetIDListFromObject(&i) }).is_ok(), Duration::from_secs(10)).unwrap();
        assert!(ok, "an ID list for a long path");
    }

    #[test]
    fn pool_times_out() {
        assert!(on_shell(|| std::thread::sleep(Duration::from_secs(2)), Duration::from_millis(100)).is_none());
    }
}
