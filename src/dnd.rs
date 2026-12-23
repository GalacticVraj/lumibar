//! Drag-and-drop onto the dock. The dock window is an OLE drop target, so while you drag a file
//! (from Explorer, a browser, …) LumiBar sees the drag passing over it: touching the bottom edge
//! brings a tucked-away dock up, hovering an app's icon brings that app's window forward (like
//! the stock taskbar), and dropping onto an icon opens the files with that app.

use std::cell::RefCell;

use windows::core::{implement, Result, HSTRING, PCWSTR};
use windows::Win32::Foundation::{HWND, POINTL};
use windows::Win32::System::Com::{IDataObject, DVASPECT_CONTENT, FORMATETC, TYMED_HGLOBAL};
use windows::Win32::System::Ole::{IDropTarget, IDropTarget_Impl, OleInitialize, RegisterDragDrop, ReleaseStgMedium, DROPEFFECT, DROPEFFECT_COPY, DROPEFFECT_NONE};
use windows::Win32::System::SystemServices::MODIFIERKEYS_FLAGS;
use windows::Win32::UI::Shell::{DragQueryFileW, ShellExecuteW, HDROP};
use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

use crate::event::{self, Event};
use crate::motion::Rect;

pub const ENTER: u8 = 0;
pub const OVER: u8 = 1;
pub const LEAVE: u8 = 2;
pub const DROP: u8 = 3;
/// Zone markers on the island while a file drag is over it: its left half keeps the files on
/// the shelf, its right half sends them to a phone.
pub const PHONE: &str = "::phone";
pub const SHELF: &str = "::shelf";

thread_local! {
    /// Icon rects (screen px) and the exe that can open dropped files there (None = can't).
    static ZONES: RefCell<Vec<(Rect, Option<String>)>> = const { RefCell::new(Vec::new()) };
    static DATA: RefCell<Option<IDataObject>> = const { RefCell::new(None) };
}

/// The dock publishes where its icons are after each layout.
pub fn set_zones(z: Vec<(Rect, Option<String>)>) {
    ZONES.with(|c| *c.borrow_mut() = z);
}

fn exe_at(x: i32, y: i32) -> Option<String> {
    ZONES.with(|z| z.borrow().iter().find(|(r, _)| r.contains(x as f64, y as f64)).and_then(|(_, e)| e.clone()))
}

fn effect(pt: &POINTL) -> DROPEFFECT {
    if exe_at(pt.x, pt.y).is_some() { DROPEFFECT_COPY } else { DROPEFFECT_NONE }
}

fn post(phase: u8, pt: &POINTL) {
    if phase != OVER {
        crate::dlog(&format!("dnd: phase {phase} at {},{} zone {:?}", pt.x, pt.y, exe_at(pt.x, pt.y)));
    }
    event::post(Event::Drag { phase, x: pt.x, y: pt.y });
}

/// Paths of the files being dragged (CF_HDROP).
fn files(data: &IDataObject) -> Vec<String> {
    let fmt = FORMATETC { cfFormat: 15, ptd: std::ptr::null_mut(), dwAspect: DVASPECT_CONTENT.0, lindex: -1, tymed: TYMED_HGLOBAL.0 as u32 };
    let mut out = Vec::new();
    unsafe {
        let Ok(mut medium) = data.GetData(&fmt) else { return out };
        let hdrop = HDROP(medium.u.hGlobal.0);
        let n = DragQueryFileW(hdrop, u32::MAX, None);
        for i in 0..n {
            let mut buf = [0u16; 1024];
            let len = DragQueryFileW(hdrop, i, Some(&mut buf)) as usize;
            out.push(String::from_utf16_lossy(&buf[..len]));
        }
        ReleaseStgMedium(&mut medium);
    }
    out
}

#[implement(IDropTarget)]
struct Target;

impl IDropTarget_Impl for Target_Impl {
    fn DragEnter(&self, data: Option<&IDataObject>, _keys: MODIFIERKEYS_FLAGS, pt: &POINTL, eff: *mut DROPEFFECT) -> Result<()> {
        DATA.with(|d| *d.borrow_mut() = data.cloned());
        post(ENTER, pt);
        unsafe { *eff = effect(pt) };
        Ok(())
    }
    fn DragOver(&self, _keys: MODIFIERKEYS_FLAGS, pt: &POINTL, eff: *mut DROPEFFECT) -> Result<()> {
        post(OVER, pt);
        unsafe { *eff = effect(pt) };
        Ok(())
    }
    fn DragLeave(&self) -> Result<()> {
        DATA.with(|d| *d.borrow_mut() = None);
        event::post(Event::Drag { phase: LEAVE, x: -1, y: -1 });
        Ok(())
    }
    fn Drop(&self, data: Option<&IDataObject>, _keys: MODIFIERKEYS_FLAGS, pt: &POINTL, eff: *mut DROPEFFECT) -> Result<()> {
        DATA.with(|d| *d.borrow_mut() = None);
        post(DROP, pt);
        unsafe { *eff = DROPEFFECT_NONE };
        // Dropped on an app icon: open the files with that app.
        if let (Some(exe), Some(data)) = (exe_at(pt.x, pt.y), data) {
            let paths = files(data);
            crate::dlog(&format!("dnd: drop {} file(s) on {exe}", paths.len()));
            if !paths.is_empty() && (exe == SHELF || exe == PHONE) {
                // Return to the drag source at once (it waits for us); do the work after.
                let phone = exe == PHONE;
                event::run_on_ui(move || if phone { crate::plugins::phonedrop::share(paths) } else { crate::plugins::shelf::take(paths) });
                unsafe { *eff = DROPEFFECT_COPY };
            } else if !paths.is_empty() {
                let args: String = paths.iter().map(|p| format!("\"{p}\" ")).collect();
                unsafe {
                    ShellExecuteW(None, &HSTRING::from("open"), &HSTRING::from(exe.as_str()), &HSTRING::from(args.trim_end()), PCWSTR::null(), SW_SHOWNORMAL);
                    *eff = DROPEFFECT_COPY;
                }
            }
        }
        Ok(())
    }
}

/// Make `h` (the dock window) a drop target. Call once on the UI thread.
pub fn register(h: HWND) {
    unsafe {
        let _ = OleInitialize(None);
        let t: IDropTarget = Target.into();
        let _ = RegisterDragDrop(h, &t);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::System::Com::CoTaskMemFree;
    use windows::Win32::UI::Shell::Common::ITEMIDLIST;
    use windows::Win32::UI::Shell::{BHID_DataObject, IShellItemArray, SHCreateShellItemArrayFromIDLists, SHParseDisplayName};

    /// Lumi Files drags shell items (an item array's data object), not a classic file list.
    #[test]
    fn reads_files_dragged_from_lumi_files() {
        let dir = std::env::temp_dir().join(format!("lumibar-dnd-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let a = dir.join("a.txt");
        let b = dir.join("b.txt");
        std::fs::write(&a, "a").unwrap();
        std::fs::write(&b, "b").unwrap();
        let paths = [a.to_string_lossy().to_string(), b.to_string_lossy().to_string()];
        unsafe {
            let _ = OleInitialize(None);
            let pidls: Vec<*mut ITEMIDLIST> = paths
                .iter()
                .map(|p| {
                    let mut pidl = std::ptr::null_mut();
                    SHParseDisplayName(&HSTRING::from(p.as_str()), None, &mut pidl, 0, None).unwrap();
                    pidl
                })
                .collect();
            let ptrs: Vec<*const ITEMIDLIST> = pidls.iter().map(|&p| p as *const _).collect();
            let arr: IShellItemArray = SHCreateShellItemArrayFromIDLists(&ptrs).unwrap();
            pidls.iter().for_each(|&x| CoTaskMemFree(Some(x as _)));
            let data: IDataObject = arr.BindToHandler(None, &BHID_DataObject).unwrap();
            let got = files(&data);
            assert_eq!(got.iter().map(|p| p.to_lowercase()).collect::<Vec<_>>(), paths.iter().map(|p| p.to_lowercase()).collect::<Vec<_>>());
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
