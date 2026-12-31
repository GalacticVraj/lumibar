//! File operations for Lumi Files, through Windows' own engine (`IFileOperation`): conflicts,
//! elevation prompts, long paths and progress look and behave exactly like Explorer's.
//! Each operation runs on its own COM STA thread; the caller waits for the result.
//! Also the Windows clipboard for files (CF_HDROP + "Preferred DropEffect"), so copy and paste
//! work between Lumi Files, Explorer and other apps.

use std::cell::RefCell;
use std::mem::ManuallyDrop;
use std::rc::Rc;
use std::sync::atomic::{AtomicIsize, Ordering};

use serde::Serialize;
use windows::core::{implement, w, Interface, Result, GUID, HRESULT, HSTRING, PCWSTR};
use windows::Win32::Foundation::{E_ABORT, E_FAIL, FILETIME, HWND, LPARAM, LRESULT, POINT, POINTL, WPARAM};
use windows::Win32::UI::WindowsAndMessaging::{CreatePopupMenu, DestroyMenu, GetCursorPos, GetMenuItemCount, GetMenuItemID, InsertMenuW, SetForegroundWindow, TrackPopupMenuEx, HMENU, MF_BYPOSITION, MF_ENABLED, MF_GRAYED, MF_SEPARATOR, MF_STRING, SW_SHOWNORMAL, TPM_RETURNCMD, TPM_RIGHTBUTTON};
use windows::Win32::Storage::FileSystem::{FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_NORMAL};
use windows::Win32::System::Com::*;
use windows::Win32::System::DataExchange::{IsClipboardFormatAvailable, RegisterClipboardFormatW};
use windows::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE};
use windows::Win32::System::Ole::{IDropTarget, OleFlushClipboard, OleGetClipboard, OleInitialize, OleSetClipboard, OleUninitialize, ReleaseStgMedium, CF_HDROP, DROPEFFECT_COPY, DROPEFFECT_LINK, DROPEFFECT_MOVE};
use windows::Win32::System::SystemServices::{MK_LBUTTON, MODIFIERKEYS_FLAGS, SFGAO_FOLDER};
use windows::Win32::UI::Shell::Common::ITEMIDLIST;
use windows::Win32::UI::Shell::PropertiesSystem::{PSGetPropertyKeyFromName, PROPERTYKEY};
use windows::Win32::UI::Shell::*;

/// The Lumi Files window, so Windows' dialogs (conflicts, elevation, progress) belong to it.
pub(super) static OWNER: AtomicIsize = AtomicIsize::new(0);

#[derive(Debug, Clone)]
pub(super) enum Op {
    Copy { paths: Vec<String>, dest: String },
    Move { paths: Vec<String>, dest: String },
    Rename { path: String, name: String },
    NewFolder { dest: String },
    /// An empty file, e.g. "New Text Document.txt" (numbered if taken, like Explorer).
    NewFile { dest: String, name: String },
    /// To the Recycle Bin.
    Recycle { paths: Vec<String> },
    /// For good (Windows asks first unless `quiet`).
    Delete { paths: Vec<String> },
    /// Back out of the Recycle Bin, by `BinItem::id` or (the newest) original path.
    Restore { paths: Vec<String> },
    /// Out of the Recycle Bin for good, by `BinItem::id` or original path (Windows asks first unless `quiet`).
    Purge { paths: Vec<String> },
}

#[derive(Debug, Default, Clone, Serialize)]
pub(super) struct OpResult {
    pub ok: bool,
    /// Where the items are now (copies, moved or renamed items, the new folder, restored files).
    pub created: Vec<String>,
    /// The user cancelled or skipped something in Windows' dialog.
    pub aborted: bool,
    /// Something took the place of (or merged into) what was already there: moving or recycling
    /// `created` would take that along, so it can't be undone.
    pub replaced: bool,
    /// To the Recycle Bin: the paths that went, also when others failed.
    pub gone: Vec<String>,
    pub error: Option<String>,
}

/// Run `f` on a fresh OLE (STA) thread and wait for it.
fn on_ole<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> Option<T> {
    std::thread::Builder::new()
        .name("files-op".into())
        .spawn(move || {
            unsafe {
                let _ = OleInitialize(None);
            }
            let r = f();
            unsafe { OleUninitialize() };
            r
        })
        .ok()?
        .join()
        .ok()
}

/// Send one file to the Recycle Bin without any UI. One the bin can't take (too big, no bin on
/// that drive) stays where it is. True when it's gone.
pub(crate) fn to_bin(path: &str) -> bool {
    run(Op::Recycle { paths: vec![path.to_string()] }, true);
    !super::fsx::present(std::path::Path::new(path))
}

/// Do `op` and wait. `quiet` hides all of Windows' UI (tests and `to_bin`).
pub(super) fn run(op: Op, quiet: bool) -> OpResult {
    on_ole(move || perform(&op, quiet).unwrap_or_else(|e| OpResult { error: Some(e.message().to_string()), ..Default::default() })).unwrap_or_else(|| OpResult { error: Some("the operation thread failed".into()), ..Default::default() })
}

#[derive(Default)]
struct Tally {
    created: Vec<String>,
    failed: Option<String>,
    /// A copy or move: the folder it goes into. Only what lands right there counts as created;
    /// a copied folder's insides are part of it.
    into: Option<String>,
    /// Places the operation puts something at that were already taken.
    there: Vec<String>,
    replaced: bool,
    /// Refuse to delete what the Recycle Bin can't take (nobody can be asked).
    bin_only: bool,
    /// A copy or move: its progress goes to the island once it has run a moment.
    prog: Option<Prog>,
}

struct Prog {
    moving: bool,
    items: usize,
    t0: std::time::Instant,
    sent: Option<(u32, std::time::Instant)>,
}

impl Prog {
    fn new(moving: bool, items: usize) -> Prog {
        Prog { moving, items, t0: std::time::Instant::now(), sent: None }
    }
    /// `done` of `total`: the percentage to show now, if it's worth showing. Quick operations
    /// (under 0.6 s) never show; then at most ~8 updates a second, and only when it moved.
    fn step(&mut self, total: u32, done: u32) -> Option<u32> {
        if total == 0 || self.t0.elapsed().as_millis() < 600 {
            return None;
        }
        let pct = (done as u64 * 100 / total as u64).min(100) as u32;
        if self.sent.is_some_and(|(p, t)| p == pct || t.elapsed().as_millis() < 120) {
            return None;
        }
        self.sent = Some((pct, std::time::Instant::now()));
        Some(pct)
    }
}

#[implement(IFileOperationProgressSink)]
struct Sink(Rc<RefCell<Tally>>);

impl Sink {
    fn post(&self, hr: HRESULT, new: Option<&IShellItem>) -> Result<()> {
        let mut t = self.0.borrow_mut();
        if hr.is_ok() {
            if let Some(p) = new.and_then(path_of).filter(|p| t.into.as_ref().is_none_or(|d| same_folder(&parent(p), d))) {
                t.replaced |= t.there.iter().any(|x| same_folder(x, &p));
                t.created.push(p);
            }
        } else if t.failed.is_none() {
            t.failed = Some(hr.message().to_string());
        }
        Ok(())
    }
}

#[allow(non_snake_case)]
impl IFileOperationProgressSink_Impl for Sink_Impl {
    fn StartOperations(&self) -> Result<()> {
        Ok(())
    }
    fn FinishOperations(&self, _: HRESULT) -> Result<()> {
        Ok(())
    }
    fn PreRenameItem(&self, _: u32, _: Option<&IShellItem>, _: &PCWSTR) -> Result<()> {
        Ok(())
    }
    fn PostRenameItem(&self, _: u32, _: Option<&IShellItem>, _: &PCWSTR, hr: HRESULT, new: Option<&IShellItem>) -> Result<()> {
        self.post(hr, new)
    }
    fn PreMoveItem(&self, _: u32, _: Option<&IShellItem>, _: Option<&IShellItem>, _: &PCWSTR) -> Result<()> {
        Ok(())
    }
    fn PostMoveItem(&self, _: u32, _: Option<&IShellItem>, _: Option<&IShellItem>, _: &PCWSTR, hr: HRESULT, new: Option<&IShellItem>) -> Result<()> {
        self.post(hr, new)
    }
    fn PreCopyItem(&self, _: u32, _: Option<&IShellItem>, _: Option<&IShellItem>, _: &PCWSTR) -> Result<()> {
        Ok(())
    }
    fn PostCopyItem(&self, _: u32, _: Option<&IShellItem>, _: Option<&IShellItem>, _: &PCWSTR, hr: HRESULT, new: Option<&IShellItem>) -> Result<()> {
        self.post(hr, new)
    }
    fn PreDeleteItem(&self, flags: u32, _: Option<&IShellItem>) -> Result<()> {
        // Windows leaves this flag out when the item would be deleted for good.
        if self.0.borrow().bin_only && flags & TSF_DELETE_RECYCLE_IF_POSSIBLE.0 as u32 == 0 {
            return Err(E_ABORT.into());
        }
        Ok(())
    }
    fn PostDeleteItem(&self, _: u32, _: Option<&IShellItem>, hr: HRESULT, _: Option<&IShellItem>) -> Result<()> {
        self.post(hr, None)
    }
    fn PreNewItem(&self, _: u32, _: Option<&IShellItem>, _: &PCWSTR) -> Result<()> {
        Ok(())
    }
    fn PostNewItem(&self, _: u32, _: Option<&IShellItem>, _: &PCWSTR, _: &PCWSTR, _: u32, hr: HRESULT, new: Option<&IShellItem>) -> Result<()> {
        self.post(hr, new)
    }
    fn UpdateProgress(&self, total: u32, done: u32) -> Result<()> {
        let mut t = self.0.borrow_mut();
        if let Some(p) = &mut t.prog {
            if let Some(pct) = p.step(total, done) {
                let (moving, items) = (p.moving, p.items);
                crate::event::run_on_ui(move || crate::plugins::notify::fileop_progress(moving, items, pct));
            }
        }
        Ok(())
    }
    fn ResetTimer(&self) -> Result<()> {
        Ok(())
    }
    fn PauseTimer(&self) -> Result<()> {
        Ok(())
    }
    fn ResumeTimer(&self) -> Result<()> {
        Ok(())
    }
}

fn path_of(i: &IShellItem) -> Option<String> {
    unsafe {
        let p = i.GetDisplayName(SIGDN_FILESYSPATH).ok()?;
        let s = p.to_string().ok();
        CoTaskMemFree(Some(p.0 as _));
        s
    }
}

fn item(path: &str) -> Result<IShellItem> {
    super::shell::item_for(path)
}

fn file_name(path: &str) -> String {
    std::path::Path::new(path).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
}

fn parent(path: &str) -> String {
    let p = std::path::Path::new(path).parent().map(|x| x.to_string_lossy().into_owned()).unwrap_or_default();
    if p.len() == 2 && p.ends_with(':') {
        p + "\\"
    } else {
        p
    }
}

fn same_folder(a: &str, b: &str) -> bool {
    let t = |s: &str| s.trim_end_matches(['\\', '/']).to_lowercase();
    t(a) == t(b)
}

/// `dir\name`, if something is already there.
fn taken(dir: &str, name: &str) -> Option<String> {
    let p = format!(r"{}\{name}", dir.trim_end_matches('\\'));
    super::fsx::present(std::path::Path::new(&p)).then_some(p)
}

fn not_in_bin(path: &str) -> windows::core::Error {
    windows::core::Error::new(E_FAIL, format!("{} isn't in the Recycle Bin", file_name(path)))
}

fn perform(op: &Op, quiet: bool) -> Result<OpResult> {
    unsafe {
        let fo: IFileOperation = CoCreateInstance(&FileOperation, None, CLSCTX_ALL)?;
        let mut flags = FOF_ALLOWUNDO.0 | FOF_NOCONFIRMMKDIR.0;
        match op {
            // Permanent: Windows asks "are you sure" (unless quiet).
            Op::Delete { .. } | Op::Purge { .. } => flags &= !FOF_ALLOWUNDO.0,
            // To the bin without a question (it can be undone); warn if it's too big for the bin.
            Op::Recycle { .. } => flags |= FOFX_RECYCLEONDELETE.0 | FOF_NOCONFIRMATION.0 | FOF_WANTNUKEWARNING.0,
            Op::NewFolder { .. } | Op::NewFile { .. } => flags |= FOF_RENAMEONCOLLISION.0,
            // Pasting where the file already is makes "name - Copy", like Explorer; other clashes
            // get Windows' replace / skip dialog.
            Op::Copy { paths, dest } if paths.iter().any(|p| same_folder(&parent(p), dest)) => flags |= FOF_RENAMEONCOLLISION.0,
            _ => {}
        }
        if quiet {
            flags |= FOF_NO_UI.0;
        }
        fo.SetOperationFlags(FILEOPERATION_FLAGS(flags))?;
        let owner = OWNER.load(Ordering::Relaxed);
        if owner != 0 && !quiet {
            let _ = fo.SetOwnerWindow(HWND(owner as _));
        }
        let tally = Rc::new(RefCell::new(Tally::default()));
        tally.borrow_mut().prog = match op {
            Op::Copy { paths, .. } if !quiet => Some(Prog::new(false, paths.len())),
            Op::Move { paths, .. } if !quiet => Some(Prog::new(true, paths.len())),
            _ => None,
        };
        tally.borrow_mut().bin_only = quiet && matches!(op, Op::Recycle { .. });
        let sink: IFileOperationProgressSink = Sink(tally.clone()).into();
        let cookie = fo.Advise(&sink)?;
        let queued = (|| -> Result<()> {
            match op {
                Op::Copy { paths, dest } => {
                    let d = item(dest)?;
                    let into = path_of(&d);
                    tally.borrow_mut().there = paths.iter().filter_map(|p| taken(into.as_deref()?, &file_name(p))).collect();
                    tally.borrow_mut().into = into;
                    for p in paths {
                        fo.CopyItem(&item(p)?, &d, PCWSTR::null(), None)?;
                    }
                }
                Op::Move { paths, dest } => {
                    let d = item(dest)?;
                    let into = path_of(&d);
                    tally.borrow_mut().there = paths.iter().filter_map(|p| taken(into.as_deref()?, &file_name(p))).collect();
                    tally.borrow_mut().into = into;
                    for p in paths {
                        fo.MoveItem(&item(p)?, &d, PCWSTR::null(), None)?;
                    }
                }
                Op::Rename { path, name } => {
                    // (Only the case changing isn't a clash: that's the item itself.)
                    tally.borrow_mut().there = taken(&parent(path), name).into_iter().filter(|p| !same_folder(p, path)).collect();
                    fo.RenameItem(&item(path)?, &HSTRING::from(name.as_str()), None)?
                }
                Op::NewFolder { dest } => fo.NewItem(&item(dest)?, FILE_ATTRIBUTE_DIRECTORY.0, w!("New folder"), PCWSTR::null(), None)?,
                Op::NewFile { dest, name } => fo.NewItem(&item(dest)?, FILE_ATTRIBUTE_NORMAL.0, &HSTRING::from(name.as_str()), PCWSTR::null(), None)?,
                Op::Recycle { paths } | Op::Delete { paths } => {
                    for p in paths {
                        fo.DeleteItem(&item(p)?, None)?;
                    }
                }
                Op::Purge { paths } => {
                    let bin = bin_walk();
                    for p in paths {
                        let (_, it) = in_bin(&bin, p).ok_or_else(|| not_in_bin(p))?;
                        fo.DeleteItem(it, None)?;
                    }
                }
                Op::Restore { paths } => {
                    let bin = bin_walk();
                    let mut any = false;
                    for p in paths {
                        // One that isn't there doesn't keep the others in the bin.
                        let Some((b, it)) = in_bin(&bin, p) else {
                            tally.borrow_mut().failed = Some(not_in_bin(p).message().to_string());
                            continue;
                        };
                        let (dir, name) = (parent(&b.path), file_name(&b.path));
                        tally.borrow_mut().there.extend(taken(&dir, &name));
                        fo.MoveItem(it, &item(&dir)?, &HSTRING::from(name), None)?;
                        any = true;
                    }
                    if !any {
                        return Err(not_in_bin(paths.first().map_or("", |p| p.as_str())));
                    }
                }
            }
            Ok(())
        })();
        let ran = queued.is_ok();
        let done = queued.and_then(|_| fo.PerformOperations());
        let aborted = fo.GetAnyOperationsAborted().map(|b| b.as_bool()).unwrap_or(false);
        let _ = fo.Unadvise(cookie);
        let t = std::mem::take(&mut *tally.borrow_mut());
        let error = done.err().map(|e| e.message().to_string()).or(t.failed);
        if let Some(p) = t.prog.filter(|p| p.sent.is_some()) {
            let ok = error.is_none() && !aborted;
            crate::event::run_on_ui(move || crate::plugins::notify::fileop_done(p.moving, ok));
        }
        let gone = match op {
            Op::Recycle { paths } if ran => paths.iter().filter(|p| !super::fsx::present(std::path::Path::new(p))).cloned().collect(),
            _ => Vec::new(),
        };
        Ok(OpResult { ok: error.is_none() && !aborted, created: t.created, aborted, replaced: t.replaced, gone, error })
    }
}

fn key(name: &str) -> Option<PROPERTYKEY> {
    let mut k = PROPERTYKEY::default();
    unsafe { PSGetPropertyKeyFromName(&HSTRING::from(name), &mut k).ok()? };
    Some(k)
}

/// Something in the Recycle Bin, by where it was deleted from.
#[derive(Debug, Clone, Serialize)]
pub(super) struct BinItem {
    /// Its file inside the bin: tells apart items deleted from the same place.
    pub id: String,
    pub name: String,
    /// Where it was: restoring puts it back here.
    pub path: String,
    pub from: String,
    /// When it was deleted (Unix ms).
    pub deleted: i64,
    pub size: u64,
    pub dir: bool,
    pub ext: String,
}

/// Every item in the Recycle Bin, with the shell item that stands for it. Call on an OLE thread.
fn bin_walk() -> Vec<(BinItem, IShellItem)> {
    let mut out = Vec::new();
    unsafe {
        let (Some(from_k), Some(name_k), Some(date_k), Some(size_k)) = (key("System.Recycle.DeletedFrom"), key("System.FileName"), key("System.Recycle.DateDeleted"), key("System.Size")) else { return out };
        let Ok(bin) = SHGetKnownFolderItem::<_, IShellItem>(&FOLDERID_RecycleBinFolder, KF_FLAG_DEFAULT, None) else { return out };
        let Ok(items) = bin.BindToHandler::<_, IEnumShellItems>(None, &BHID_EnumItems) else { return out };
        loop {
            let mut one = [None];
            let mut n = 0u32;
            if items.Next(&mut one, Some(&mut n)).is_err() || n == 0 {
                break;
            }
            let Some(it) = one[0].take() else { break };
            let Ok(i2) = it.cast::<IShellItem2>() else { continue };
            let text = |k: &PROPERTYKEY| -> Option<String> {
                let p = i2.GetString(k).ok()?;
                let s = p.to_string().ok();
                CoTaskMemFree(Some(p.0 as _));
                s
            };
            let (Some(from), Some(name)) = (text(&from_k), text(&name_k)) else { continue };
            let ft = i2.GetFileTime(&date_k).map(|f: FILETIME| ((f.dwHighDateTime as u64) << 32) | f.dwLowDateTime as u64).unwrap_or(0);
            let deleted = if ft > 116_444_736_000_000_000 { ((ft - 116_444_736_000_000_000) / 10_000) as i64 } else { 0 };
            let dir = it.GetAttributes(SFGAO_FOLDER).map(|a| a.0 & SFGAO_FOLDER.0 != 0).unwrap_or(false) && !name.to_ascii_lowercase().ends_with(".zip");
            let size = i2.GetUInt64(&size_k).unwrap_or(0);
            let ext = if dir { String::new() } else { std::path::Path::new(&name).extension().map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_default() };
            let path = format!(r"{}\{name}", from.trim_end_matches('\\'));
            let id = path_of(&it).unwrap_or_else(|| path.clone());
            out.push((BinItem { id, name, path, from, deleted, size, dir, ext }, it));
        }
    }
    out
}

/// What's in the Recycle Bin, newest first. Call on an OLE thread.
pub(super) fn bin_list() -> Vec<BinItem> {
    let mut v: Vec<BinItem> = bin_walk().into_iter().map(|(b, _)| b).collect();
    v.sort_by(|a, b| b.deleted.cmp(&a.deleted));
    v
}

/// What's in the Recycle Bin, from another thread.
pub(super) fn bin_list_now() -> Vec<BinItem> {
    on_ole(bin_list).unwrap_or_default()
}

/// The Recycle Bin's item with this id, or else the one deleted from `path` (the most recently
/// deleted, if several).
fn in_bin<'a>(bin: &'a [(BinItem, IShellItem)], path: &str) -> Option<&'a (BinItem, IShellItem)> {
    bin.iter().find(|(b, _)| b.id == path).or_else(|| bin.iter().filter(|(b, _)| same_folder(&b.path, path)).max_by_key(|(b, _)| b.deleted))
}

/// Empty the Recycle Bin (Windows asks first).
pub(super) fn empty_bin() -> bool {
    unsafe { SHEmptyRecycleBinW(HWND(OWNER.load(Ordering::Relaxed) as _), PCWSTR::null(), 0).is_ok() }
}

/// The shell's array of these items (all from one folder). Call on an OLE thread.
fn item_array(paths: &[String]) -> Option<IShellItemArray> {
    unsafe {
        let mut pidls = Vec::new();
        let mut ok = true;
        for p in paths {
            let mut pidl: *mut ITEMIDLIST = std::ptr::null_mut();
            if SHParseDisplayName(&HSTRING::from(p.as_str()), None, &mut pidl, 0, None).is_err() {
                ok = false;
                break;
            }
            pidls.push(pidl);
        }
        let ptrs: Vec<*const ITEMIDLIST> = pidls.iter().map(|&p| p as *const _).collect();
        let arr = if ok && !ptrs.is_empty() { SHCreateShellItemArrayFromIDLists(&ptrs).ok() } else { None };
        pidls.iter().for_each(|&x| CoTaskMemFree(Some(x as _)));
        arr
    }
}

/// Windows' own data object for these files (what Explorer puts on the clipboard or drags).
fn data_object(paths: &[String]) -> Option<IDataObject> {
    unsafe { item_array(paths)?.BindToHandler::<_, IDataObject>(None, &BHID_DataObject).ok() }
}

/// Menu command ids handed to the shell start here.
const MENU_FIRST: u32 = 1;
/// Our own "Paste" in a folder's menu, past the ids the shell may use.
const MENU_PASTE: u32 = 0x8000;

thread_local! {
    /// The shell menu on screen, so its owner-drawn and lazily filled submenus (Send to, Open
    /// with) get their window messages.
    static MENU: RefCell<Option<IContextMenu2>> = const { RefCell::new(None) };
}

/// Windows' right-click menu for these items (those in the first item's folder), filled in.
fn shell_menu_for(paths: &[String], extended: bool) -> Option<(IContextMenu, HMENU)> {
    let first = parent(paths.first()?);
    let same: Vec<String> = paths.iter().filter(|p| same_folder(&parent(p), &first)).cloned().collect();
    unsafe {
        let cm: IContextMenu = item_array(&same)?.BindToHandler(None, &BHID_SFUIObject).ok()?;
        let menu = CreatePopupMenu().ok()?;
        let flags = CMF_NORMAL | CMF_EXPLORE | CMF_CANRENAME | if extended { CMF_EXTENDEDVERBS } else { 0 };
        if cm.QueryContextMenu(menu, 0, MENU_FIRST, 0x7FFF, flags).is_err() {
            let _ = DestroyMenu(menu);
            return None;
        }
        Some((cm, menu))
    }
}

/// Windows' menu for a folder's empty space (New ▸, Paste, Open in Terminal, …), filled in.
fn bg_menu_for(dir: &str) -> Option<(IContextMenu, HMENU)> {
    unsafe {
        let sf: IShellFolder = item(dir).ok()?.BindToHandler(None, &BHID_SFObject).ok()?;
        let cm: IContextMenu = sf.CreateViewObject(HWND(OWNER.load(Ordering::Relaxed) as _)).ok()?;
        let menu = CreatePopupMenu().ok()?;
        if cm.QueryContextMenu(menu, 0, MENU_FIRST, 0x7FFF, CMF_NORMAL).is_err() {
            let _ = DestroyMenu(menu);
            return None;
        }
        // Windows adds Paste only when the folder is open in an Explorer window.
        let on = if IsClipboardFormatAvailable(CF_HDROP.0 as u32).is_ok() { MF_ENABLED } else { MF_GRAYED };
        let _ = InsertMenuW(menu, 0, MF_BYPOSITION | MF_SEPARATOR, 0, None);
        let _ = InsertMenuW(menu, 0, MF_BYPOSITION | MF_STRING | on, MENU_PASTE as usize, w!("&Paste"));
        Some((cm, menu))
    }
}

/// Show Windows' menu for a folder's empty space at the cursor and run what's picked; returns the
/// verb when it's one Lumi Files does itself.
pub(super) fn bg_menu(dir: &str) -> Option<String> {
    let (cm, menu) = bg_menu_for(dir)?;
    track(cm, menu)
}

/// Windows' "Open with" dialog for a file.
pub(super) fn open_with(path: &str) {
    let p = HSTRING::from(path);
    let info = OPENASINFO { pcszFile: PCWSTR(p.as_ptr()), pcszClass: PCWSTR::null(), oaifInFlags: OAIF_ALLOW_REGISTRATION | OAIF_REGISTER_EXT | OAIF_EXEC };
    unsafe {
        let _ = SHOpenWithDialog(HWND(OWNER.load(Ordering::Relaxed) as _), &info);
    }
}

/// Show Windows' right-click menu at the cursor and run what's picked. Returns the verb when it's
/// one Lumi Files does itself ("rename", "delete": in place, and undoable).
pub(super) fn shell_menu(paths: &[String], extended: bool) -> Option<String> {
    let (cm, menu) = shell_menu_for(paths, extended)?;
    track(cm, menu)
}

/// Show a shell menu at the cursor and run what's picked; returns the verbs Lumi Files does itself.
fn track(cm: IContextMenu, menu: HMENU) -> Option<String> {
    let owner = HWND(OWNER.load(Ordering::Relaxed) as _);
    unsafe {
        let mut pt = POINT::default();
        let _ = GetCursorPos(&mut pt);
        MENU.with(|m| *m.borrow_mut() = cm.cast().ok());
        let _ = SetForegroundWindow(owner);
        let cmd = TrackPopupMenuEx(menu, (TPM_RETURNCMD | TPM_RIGHTBUTTON).0, pt.x, pt.y, owner, None).0 as u32;
        MENU.with(|m| *m.borrow_mut() = None);
        let _ = DestroyMenu(menu);
        if cmd < MENU_FIRST {
            return None;
        }
        if cmd == MENU_PASTE {
            return Some("paste".into());
        }
        let id = (cmd - MENU_FIRST) as usize;
        let verb = verb_of(&cm, id);
        if matches!(verb.as_str(), "rename" | "delete" | "NewFolder") {
            return Some(verb);
        }
        invoke(&cm, id, pt);
        None
    }
}

/// A shell menu command's name ("copy", "properties"), if it has one.
fn verb_of(cm: &IContextMenu, id: usize) -> String {
    let mut buf = [0u8; 64];
    match unsafe { cm.GetCommandString(id, GCS_VERBA, None, windows::core::PSTR(buf.as_mut_ptr()), 64) } {
        Ok(()) => String::from_utf8_lossy(&buf[..buf.iter().position(|&c| c == 0).unwrap_or(0)]).into_owned(),
        Err(_) => String::new(),
    }
}

/// Run a shell menu command.
fn invoke(cm: &IContextMenu, id: usize, pt: POINT) -> bool {
    let info = CMINVOKECOMMANDINFOEX {
        cbSize: std::mem::size_of::<CMINVOKECOMMANDINFOEX>() as u32,
        fMask: 0x4000 /* CMIC_MASK_UNICODE */ | CMIC_MASK_PTINVOKE,
        hwnd: HWND(OWNER.load(Ordering::Relaxed) as _),
        lpVerb: windows::core::PCSTR(id as *const u8),
        lpVerbW: PCWSTR(id as *const u16),
        nShow: SW_SHOWNORMAL.0,
        ptInvoke: pt,
        ..Default::default()
    };
    unsafe { cm.InvokeCommand(&info as *const _ as *const CMINVOKECOMMANDINFO).is_ok() }
}

/// The id of the command called `verb` in a filled-in shell menu.
fn find_verb(cm: &IContextMenu, menu: HMENU, verb: &str) -> Option<usize> {
    let ids: Vec<u32> = unsafe { (0..GetMenuItemCount(menu)).map(|i| GetMenuItemID(menu, i)).collect() };
    ids.into_iter().filter(|&id| id != u32::MAX && id >= MENU_FIRST).map(|id| (id - MENU_FIRST) as usize).find(|&id| verb_of(cm, id).eq_ignore_ascii_case(verb))
}

/// Do one of Windows' own commands on these items without showing its menu. False when Windows
/// doesn't offer it for them. UI thread.
pub(super) fn run_verb(paths: &[String], verb: &str) -> bool {
    match verb {
        "zip" => return send_to(paths, SEND_ZIP),
        "desktop" => return send_to(paths, SEND_DESKTOP),
        "terminal" => return paths.first().is_some_and(|p| terminal(p)),
        _ => {}
    }
    let Some((cm, menu)) = shell_menu_for(paths, false) else { return false };
    let mut pt = POINT::default();
    let ok = unsafe {
        let _ = GetCursorPos(&mut pt);
        find_verb(&cm, menu, verb).is_some_and(|id| invoke(&cm, id, pt))
    };
    unsafe {
        let _ = DestroyMenu(menu);
    }
    ok
}

/// Explorer's Send to > Compressed (zipped) folder, and > Desktop (create shortcut).
const SEND_ZIP: GUID = GUID::from_u128(0x888DCA60_FC0A_11CF_8F0F_00C04FD7D062);
const SEND_DESKTOP: GUID = GUID::from_u128(0x9E56BE61_C50F_11CF_9A2C_00A0C90A90CE);

/// Hand the items to a Send to target, as Explorer does: by dropping them on it.
fn send_to(paths: &[String], target: GUID) -> bool {
    let Some(data) = data_object(paths) else { return false };
    unsafe {
        let Ok(t) = CoCreateInstance::<_, IDropTarget>(&target, None, CLSCTX_INPROC_SERVER) else { return false };
        let (pt, mut eff) = (POINTL::default(), DROPEFFECT_COPY | DROPEFFECT_LINK);
        if t.DragEnter(&data, MK_LBUTTON, pt, &mut eff).is_err() {
            return false;
        }
        eff = DROPEFFECT_COPY | DROPEFFECT_LINK;
        t.Drop(&data, MODIFIERKEYS_FLAGS(0), pt, &mut eff).is_ok()
    }
}

/// Windows Terminal in this folder; PowerShell where Terminal isn't installed.
fn terminal(dir: &str) -> bool {
    let run = |exe: PCWSTR, args: PCWSTR| unsafe { ShellExecuteW(None, w!("open"), exe, args, &HSTRING::from(dir), SW_SHOWNORMAL).0 as isize > 32 };
    // The folder goes as the working directory: no quoting to get wrong.
    run(w!("wt.exe"), w!("-d .")) || run(w!("powershell.exe"), PCWSTR::null())
}

/// Forward a window message to the shell menu on screen, if any (host window procedure).
pub(super) fn menu_msg(msg: u32, wp: WPARAM, lp: LPARAM) -> Option<LRESULT> {
    MENU.with(|m| {
        let m = m.borrow();
        let cm = m.as_ref()?;
        unsafe {
            if let Ok(c3) = cm.cast::<IContextMenu3>() {
                let mut r = LRESULT(0);
                return c3.HandleMenuMsg2(msg, wp, lp, Some(&mut r)).ok().map(|_| r);
            }
            cm.HandleMenuMsg(msg, wp, lp).ok().map(|_| LRESULT(0))
        }
    })
}

/// Windows' Properties window for these items.
pub(super) fn properties(paths: &[String]) {
    unsafe {
        match paths {
            [] => {}
            [one] => {
                let _ = SHObjectProperties(HWND(OWNER.load(Ordering::Relaxed) as _), SHOP_FILEPATH, &HSTRING::from(one.as_str()), PCWSTR::null());
            }
            many => {
                if let Some(d) = data_object(many) {
                    let _ = SHMultiFileProperties(&d, 0);
                }
            }
        }
    }
}

/// The files in a data object (CF_HDROP), as any app would read them.
fn hdrop_paths(data: &IDataObject) -> Vec<String> {
    let fe = FORMATETC { cfFormat: CF_HDROP.0, ptd: std::ptr::null_mut(), dwAspect: DVASPECT_CONTENT.0, lindex: -1, tymed: TYMED_HGLOBAL.0 as u32 };
    let mut paths = Vec::new();
    unsafe {
        if let Ok(mut med) = data.GetData(&fe) {
            let hdrop = HDROP(med.u.hGlobal.0);
            let n = DragQueryFileW(hdrop, u32::MAX, None);
            for i in 0..n {
                let len = DragQueryFileW(hdrop, i, None) as usize;
                let mut buf = vec![0u16; len + 1];
                DragQueryFileW(hdrop, i, Some(&mut buf));
                paths.push(String::from_utf16_lossy(&buf[..len]));
            }
            ReleaseStgMedium(&mut med);
        }
    }
    paths
}

/// Drag these files with Windows' own drag: drop them on Explorer, the desktop, any app, or back
/// on Lumi Files. Runs until the drop; call on the UI thread (OLE is initialised there).
pub(super) fn drag_out(paths: &[String]) {
    let Some(data) = data_object(paths) else { return };
    // Out of a ZIP: always a copy (what's there is LumiBar's unpacked one).
    let how = if paths.iter().any(|p| super::unzip::is_copy(p)) { DROPEFFECT_COPY } else { DROPEFFECT_COPY | DROPEFFECT_MOVE | DROPEFFECT_LINK };
    // After the current event: LumiBar keeps running during the drag (the dock rises for it).
    crate::later(move || unsafe {
        super::host::drag_start();
        let _ = crate::modal(|| SHDoDragDrop(HWND(OWNER.load(Ordering::Relaxed) as _), &data, None, how));
        super::host::drag_done();
    });
}

fn drop_effect_format() -> u16 {
    unsafe { RegisterClipboardFormatW(w!("Preferred DropEffect")) as u16 }
}

/// Put files on the Windows clipboard, to be pasted here, in Explorer or in any app. None empties
/// it (a cut was pasted).
pub(crate) fn set_clipboard(paths: &[String], cut: bool) -> bool {
    let paths = paths.to_vec();
    on_ole(move || unsafe {
        if paths.is_empty() {
            return OleSetClipboard(None).is_ok();
        }
        let Some(data) = data_object(&paths) else { return false };
        let Ok(h) = GlobalAlloc(GMEM_MOVEABLE, 4) else { return false };
        let p = GlobalLock(h) as *mut u32;
        if p.is_null() {
            return false;
        }
        *p = if cut { 2 } else { 1 }; // DROPEFFECT_MOVE / DROPEFFECT_COPY
        let _ = GlobalUnlock(h);
        let fe = FORMATETC { cfFormat: drop_effect_format(), ptd: std::ptr::null_mut(), dwAspect: DVASPECT_CONTENT.0, lindex: -1, tymed: TYMED_HGLOBAL.0 as u32 };
        let mut med = STGMEDIUM { tymed: TYMED_HGLOBAL.0 as u32, u: STGMEDIUM_0 { hGlobal: h }, pUnkForRelease: ManuallyDrop::new(None) };
        if data.SetData(&fe, &mut med, true).is_err() {
            return false;
        }
        // Another app (or a shell menu) may hold the clipboard for a moment.
        for _ in 0..10 {
            if OleSetClipboard(&data).is_ok() {
                return OleFlushClipboard().is_ok();
            }
            std::thread::sleep(std::time::Duration::from_millis(30));
        }
        false
    })
    .unwrap_or(false)
}

/// Files on the Windows clipboard, and whether they were cut (move) rather than copied.
pub(super) fn get_clipboard() -> (Vec<String>, bool) {
    on_ole(|| unsafe {
        let Ok(data) = OleGetClipboard() else { return (Vec::new(), false) };
        let paths = hdrop_paths(&data);
        let fe = FORMATETC { cfFormat: drop_effect_format(), ptd: std::ptr::null_mut(), dwAspect: DVASPECT_CONTENT.0, lindex: -1, tymed: TYMED_HGLOBAL.0 as u32 };
        let mut cut = false;
        if let Ok(mut med) = data.GetData(&fe) {
            let p = GlobalLock(med.u.hGlobal) as *const u32;
            if !p.is_null() {
                cut = *p & 2 != 0;
                let _ = GlobalUnlock(med.u.hGlobal);
            }
            ReleaseStgMedium(&mut med);
        }
        (paths, cut)
    })
    .unwrap_or_default()
}

/// The clipboard is one for the whole PC: tests that use it take turns.
#[cfg(test)]
pub(super) static CLIP: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn progress_waits_a_moment_then_reports_when_it_moves() {
        let mut p = super::Prog::new(false, 3);
        assert_eq!(p.step(100, 10), None, "a quick copy never shows");
        p.t0 -= std::time::Duration::from_millis(700);
        assert_eq!(p.step(100, 10), Some(10));
        assert_eq!(p.step(100, 10), None, "no change, nothing to send");
        p.sent = p.sent.map(|(v, t)| (v, t - std::time::Duration::from_millis(200)));
        assert_eq!(p.step(200, 100), Some(50));
        assert_eq!(p.step(0, 0), None);
    }
    use std::path::{Path, PathBuf};
    use windows::Win32::UI::WindowsAndMessaging::{DispatchMessageW, PeekMessageW, MSG, PM_REMOVE};

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("lumifiles-ops-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }
    fn s(p: &Path) -> String {
        p.to_string_lossy().into_owned()
    }

    #[test]
    fn copy_into_another_folder() {
        let d = tmp("copy");
        let (a, dest) = (d.join("a.txt"), d.join("dest"));
        std::fs::write(&a, b"A").unwrap();
        std::fs::create_dir(&dest).unwrap();
        let r = run(Op::Copy { paths: vec![s(&a)], dest: s(&dest) }, true);
        assert!(r.ok, "{r:?}");
        assert_eq!(r.created, [s(&dest.join("a.txt"))]);
        assert!(a.exists() && dest.join("a.txt").exists());
    }

    #[test]
    fn a_folder_counts_as_one_item_and_undoes_cleanly() {
        // Undo recycles what was created: the folder, never its insides one by one (they're gone
        // with it, and Windows then asks about each).
        let d = tmp("copy-tree");
        let (src, dest) = (d.join("src"), d.join("dest"));
        std::fs::create_dir_all(src.join("in").join("deep")).unwrap();
        std::fs::write(src.join("in").join("a.txt"), b"A").unwrap();
        std::fs::create_dir(&dest).unwrap();
        let r = run(Op::Copy { paths: vec![s(&src)], dest: s(&dest) }, true);
        assert!(r.ok, "{r:?}");
        assert_eq!(r.created, [s(&dest.join("src"))]);
        assert!(dest.join("src").join("in").join("a.txt").exists());
        let r = run(Op::Delete { paths: r.created }, true);
        assert!(r.ok && !dest.join("src").exists(), "{r:?}");
        let r = run(Op::Move { paths: vec![s(&src)], dest: s(&dest) }, true);
        assert_eq!(r.created, [s(&dest.join("src"))], "{r:?}");
    }

    /// Run the command called `verb` in a shell menu, as a click on it does.
    fn click(cm: &IContextMenu, menu: HMENU, verb: &str) -> bool {
        find_verb(cm, menu, verb).is_some_and(|id| invoke(cm, id, POINT::default()))
    }

    #[test]
    fn windows_menus_copy_a_folder_and_offer_paste() {
        let _clip = CLIP.lock().unwrap_or_else(|e| e.into_inner());
        let d = tmp("menu-paste");
        let (src, dest) = (d.join("src"), d.join("dest"));
        std::fs::create_dir(&src).unwrap();
        std::fs::create_dir(&dest).unwrap();
        let (a, b) = (s(&src), s(&dest));
        let paste = on_ole(move || unsafe {
            let state = |on: &str| {
                let (_cm, menu) = bg_menu_for(on).expect("a menu");
                let st = windows::Win32::UI::WindowsAndMessaging::GetMenuState(menu, MENU_PASTE, windows::Win32::UI::WindowsAndMessaging::MF_BYCOMMAND);
                let _ = DestroyMenu(menu);
                st
            };
            let _ = OleSetClipboard(None);
            let empty = state(&b);
            let (cm, menu) = shell_menu_for(&[a], false).expect("a menu");
            assert!(click(&cm, menu, "copy"), "Copy runs");
            let _ = OleFlushClipboard();
            (empty, state(&b))
        });
        assert_eq!(paste, Some((MF_GRAYED.0, MF_ENABLED.0)), "Paste is there, and on once something is copied");
        assert_eq!(get_clipboard(), (vec![s(&src)], false));
    }

    /// The right-click menu's commands are found by these names, and really do their thing.
    #[test]
    fn windows_own_commands_run_by_name() {
        let d = tmp("verbs");
        let (a, dir, zip, bat) = (d.join("a.txt"), d.join("dir"), d.join("z.zip"), d.join("r.bat"));
        std::fs::write(&a, b"A").unwrap();
        std::fs::write(&bat, b"rem").unwrap();
        std::fs::write(&zip, [b"PK\x05\x06".as_slice(), &[0; 18]].concat()).unwrap();
        std::fs::create_dir(&dir).unwrap();
        for (p, verbs) in [(&a, &["print", "link", "Windows.ModernShare"][..]), (&dir, &["pintohome", "link"][..]), (&zip, &["extract"][..]), (&bat, &["runas", "edit"][..])] {
            for v in verbs {
                let p = s(p);
                let found = on_ole(move || {
                    let (cm, menu) = shell_menu_for(&[p], false).expect("a menu");
                    let f = find_verb(&cm, menu, v).is_some();
                    unsafe {
                        let _ = DestroyMenu(menu);
                    }
                    f
                });
                assert_eq!(found, Some(true), "Windows offers {v}");
            }
        }
        // Create shortcut and Compress to ZIP file, for real.
        let p = s(&a);
        let done = on_ole(move || {
            let ok = (run_verb(&[p.clone()], "link"), run_verb(&[p.clone()], "zip"), run_verb(&[p], "no-such-command"));
            // The zip is made on a thread of Windows' own, which needs this one's messages handled.
            let t = std::time::Instant::now();
            while t.elapsed().as_secs() < 10 && !std::fs::metadata(d.join("a.zip")).is_ok_and(|m| m.len() > 22) {
                unsafe {
                    let mut m = MSG::default();
                    while PeekMessageW(&mut m, None, 0, 0, PM_REMOVE).as_bool() {
                        DispatchMessageW(&m);
                    }
                }
                std::thread::sleep(std::time::Duration::from_millis(30));
            }
            (ok, std::fs::read_dir(&d).unwrap().flatten().any(|e| e.path().extension().is_some_and(|x| x == "lnk")), std::fs::metadata(d.join("a.zip")).map(|m| m.len()).unwrap_or(0))
        })
        .unwrap();
        assert_eq!(done.0, (true, true, false));
        assert!(done.1, "a shortcut beside the file");
        assert!(done.2 > 22, "a zip with the file in it: {done:?}");
    }

    #[test]
    fn copy_into_the_same_folder_makes_a_copy() {
        let d = tmp("copy-same");
        let a = d.join("a.txt");
        std::fs::write(&a, b"A").unwrap();
        let r = run(Op::Copy { paths: vec![s(&a)], dest: s(&d) }, true);
        assert!(r.ok, "{r:?}");
        assert_eq!(r.created.len(), 1);
        assert_ne!(r.created[0], s(&a));
        assert!(Path::new(&r.created[0]).exists());
    }

    #[test]
    fn move_moves() {
        let d = tmp("move");
        let (a, dest) = (d.join("a.txt"), d.join("dest"));
        std::fs::write(&a, b"A").unwrap();
        std::fs::create_dir(&dest).unwrap();
        let r = run(Op::Move { paths: vec![s(&a)], dest: s(&dest) }, true);
        assert!(r.ok, "{r:?}");
        assert_eq!(r.created, [s(&dest.join("a.txt"))]);
        assert!(!a.exists() && dest.join("a.txt").exists());
    }

    #[test]
    fn rename_renames() {
        let d = tmp("rename");
        let a = d.join("a.txt");
        std::fs::write(&a, b"A").unwrap();
        let r = run(Op::Rename { path: s(&a), name: "b.txt".into() }, true);
        assert!(r.ok, "{r:?}");
        assert_eq!(r.created, [s(&d.join("b.txt"))]);
        assert!(!a.exists() && d.join("b.txt").exists());
    }

    #[test]
    fn new_folder_twice() {
        let d = tmp("newfolder");
        let r1 = run(Op::NewFolder { dest: s(&d) }, true);
        let r2 = run(Op::NewFolder { dest: s(&d) }, true);
        assert!(r1.ok && r2.ok, "{r1:?} {r2:?}");
        assert_eq!(r1.created, [s(&d.join("New folder"))]);
        assert_eq!(r2.created, [s(&d.join("New folder (2)"))]);
        assert!(d.join("New folder (2)").is_dir());
    }

    #[test]
    fn new_text_document_twice() {
        let d = tmp("newfile");
        let r1 = run(Op::NewFile { dest: s(&d), name: "New Text Document.txt".into() }, true);
        let r2 = run(Op::NewFile { dest: s(&d), name: "New Text Document.txt".into() }, true);
        assert!(r1.ok && r2.ok, "{r1:?} {r2:?}");
        assert_eq!(r1.created, [s(&d.join("New Text Document.txt"))]);
        assert_eq!(r2.created, [s(&d.join("New Text Document (2).txt"))]);
        assert!(d.join("New Text Document (2).txt").is_file());
    }

    #[test]
    fn recycle_then_restore() {
        let d = tmp("recycle");
        let a = d.join(format!("lumi-recycle-test-{}.txt", std::process::id()));
        std::fs::write(&a, b"A").unwrap();
        let r = run(Op::Recycle { paths: vec![s(&a)] }, true);
        assert!(r.ok, "{r:?}");
        assert!(!a.exists(), "in the Recycle Bin now");
        let r = run(Op::Restore { paths: vec![s(&a)] }, true);
        assert!(r.ok, "{r:?}");
        assert!(a.exists(), "back where it was");
        assert_eq!(r.created, [s(&a)]);
        let _ = run(Op::Delete { paths: vec![s(&a)] }, true);
    }

    #[test]
    fn landing_on_something_is_reported() {
        let d = tmp("replaced");
        let (x, dest) = (d.join("X"), d.join("dest"));
        std::fs::create_dir_all(&x).unwrap();
        std::fs::create_dir_all(dest.join("X")).unwrap();
        std::fs::write(x.join("new.txt"), b"N").unwrap();
        std::fs::write(dest.join("X").join("old.txt"), b"O").unwrap();
        let r = run(Op::Copy { paths: vec![s(&x)], dest: s(&dest) }, true);
        assert!(r.replaced, "merged into a folder that was there: {r:?}");
        assert!(dest.join("X").join("old.txt").exists() && dest.join("X").join("new.txt").exists());
        let free = d.join("free");
        std::fs::create_dir(&free).unwrap();
        let r = run(Op::Copy { paths: vec![s(&x)], dest: s(&free) }, true);
        assert!(r.ok && !r.replaced, "{r:?}");
        let r = run(Op::Rename { path: s(&x), name: "x".into() }, true);
        assert!(r.ok && !r.replaced, "only its case changed: {r:?}");
    }

    #[test]
    fn a_partly_failed_recycle_says_what_went() {
        use std::os::windows::fs::OpenOptionsExt;
        let d = tmp("partial");
        let (a, b) = (d.join(format!("lumi-went-{}.txt", std::process::id())), d.join("held.txt"));
        std::fs::write(&a, b"A").unwrap();
        std::fs::write(&b, b"B").unwrap();
        let held = std::fs::OpenOptions::new().read(true).share_mode(0).open(&b).unwrap();
        let r = run(Op::Recycle { paths: vec![s(&a), s(&b)] }, true);
        drop(held);
        assert!(!r.ok, "{r:?}");
        assert_eq!(r.gone, [s(&a)]);
        assert!(b.exists());
        // One that isn't in the bin doesn't stop the one that is.
        let r = run(Op::Restore { paths: vec![s(&d.join("never.txt")), s(&a)] }, true);
        assert!(!r.ok && a.exists(), "{r:?}");
    }

    #[test]
    fn same_place_twice_in_the_bin_stays_two_items() {
        let d = tmp("bintwice");
        let a = d.join(format!("lumi-twice-{}.txt", std::process::id()));
        for text in ["1", "22"] {
            std::fs::write(&a, text).unwrap();
            assert!(to_bin(&s(&a)));
        }
        let mine = || -> Vec<BinItem> { on_ole(bin_list).unwrap().into_iter().filter(|b| b.path == s(&a)).collect() };
        let two = mine();
        assert_eq!(two.len(), 2);
        assert_ne!(two[0].id, two[1].id);
        let older = two.iter().find(|b| b.size == 1).expect("the first one");
        assert!(run(Op::Purge { paths: vec![older.id.clone()] }, true).ok);
        let left = mine();
        assert!(left.len() == 1 && left[0].size == 2, "the newer one is still there: {left:?}");
        let _ = run(Op::Purge { paths: vec![s(&a)] }, true);
    }

    #[test]
    fn delete_is_permanent() {
        let d = tmp("delete");
        let a = d.join("gone.txt");
        std::fs::write(&a, b"A").unwrap();
        let r = run(Op::Delete { paths: vec![s(&a)] }, true);
        assert!(r.ok, "{r:?}");
        assert!(!a.exists());
    }

    #[test]
    fn missing_source_fails_cleanly() {
        let d = tmp("missing");
        let r = run(Op::Copy { paths: vec![s(&d.join("nope.txt"))], dest: s(&d) }, true);
        assert!(!r.ok);
        assert!(r.error.is_some());
    }

    #[test]
    fn drag_data_carries_the_files() {
        let d = tmp("drag");
        let (a, b) = (d.join("a.txt"), d.join("b.txt"));
        std::fs::write(&a, b"A").unwrap();
        std::fs::write(&b, b"B").unwrap();
        let want = vec![s(&a), s(&b)];
        let got = on_ole(move || data_object(&want).map(|o| hdrop_paths(&o))).unwrap();
        assert_eq!(got, Some(vec![s(&a), s(&b)]));
    }

    #[test]
    fn shell_menu_has_windows_commands() {
        let d = tmp("menu");
        let (a, b) = (d.join("a.txt"), d.join("b.txt"));
        std::fs::write(&a, b"A").unwrap();
        std::fs::write(&b, b"B").unwrap();
        let paths = vec![s(&a), s(&b)];
        let verbs = on_ole(move || unsafe {
            let (cm, menu) = shell_menu_for(&paths, false).expect("a menu");
            let n = GetMenuItemCount(menu);
            let mut verbs = Vec::new();
            for i in 0..n {
                let id = GetMenuItemID(menu, i);
                if id != u32::MAX && id >= MENU_FIRST {
                    let mut buf = [0u8; 64];
                    if cm.GetCommandString((id - MENU_FIRST) as usize, GCS_VERBA, None, windows::core::PSTR(buf.as_mut_ptr()), 64).is_ok() {
                        verbs.push(String::from_utf8_lossy(&buf[..buf.iter().position(|&c| c == 0).unwrap_or(0)]).into_owned());
                    }
                }
            }
            let _ = DestroyMenu(menu);
            verbs
        })
        .unwrap();
        assert!(verbs.iter().any(|v| v == "properties"), "{verbs:?}");
        assert!(verbs.iter().any(|v| v == "delete"), "{verbs:?}");
    }

    #[test]
    fn recycle_bin_lists_then_deletes_for_good() {
        let d = tmp("binlist");
        let a = d.join(format!("lumi-binlist-{}.txt", std::process::id()));
        std::fs::write(&a, b"A").unwrap();
        assert!(run(Op::Recycle { paths: vec![s(&a)] }, true).ok);
        let list = on_ole(bin_list).unwrap();
        let mine = list.iter().find(|b| b.path == s(&a)).expect("listed in the Recycle Bin");
        assert_eq!(mine.name, a.file_name().unwrap().to_string_lossy());
        assert!(!mine.dir && mine.deleted > 0);
        let r = run(Op::Purge { paths: vec![s(&a)] }, true);
        assert!(r.ok, "{r:?}");
        assert!(!on_ole(bin_list).unwrap().iter().any(|b| b.path == s(&a)), "gone from the bin");
        assert!(!run(Op::Restore { paths: vec![s(&a)] }, true).ok, "nothing left to restore");
    }

    #[test]
    fn folder_background_menu_has_windows_commands() {
        let d = tmp("bgmenu");
        let p = s(&d);
        let n = on_ole(move || unsafe {
            let (_cm, menu) = bg_menu_for(&p).expect("a menu");
            let n = GetMenuItemCount(menu);
            let _ = DestroyMenu(menu);
            n
        })
        .unwrap();
        assert!(n > 2, "{n} items");
    }

    #[test]
    fn clipboard_round_trip() {
        let _clip = CLIP.lock().unwrap_or_else(|e| e.into_inner());
        let d = tmp("clip");
        let (a, b) = (d.join("a.txt"), d.join("b.txt"));
        std::fs::write(&a, b"A").unwrap();
        std::fs::write(&b, b"B").unwrap();
        assert!(set_clipboard(&[s(&a), s(&b)], true));
        let (paths, cut) = get_clipboard();
        assert_eq!(paths, [s(&a), s(&b)]);
        assert!(cut);
        assert!(set_clipboard(&[s(&a)], false));
        assert_eq!(get_clipboard(), (vec![s(&a)], false));
    }
}
