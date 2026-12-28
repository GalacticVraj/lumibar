//! WebView2 bootstrap shared by every LumiBar window that hosts a page (the Settings board,
//! Lumi Files). One environment per run, so all of them share one browser process.
//!
//! WebView2 is started by calling the installed runtime's `EmbeddedBrowserWebView.dll`
//! directly (what WebView2Loader does), so LumiBar stays one exe on the GNU toolchain with no
//! loader DLL to ship.

use std::cell::RefCell;
use std::path::PathBuf;

pub use webview2_com::Microsoft::Web::WebView2::Win32::*;
use webview2_com::{CreateCoreWebView2EnvironmentCompletedHandler, TrySuspendCompletedHandler};
use windows::core::{s, Error, Interface, Result, HRESULT, HSTRING, PCWSTR};
use windows::Win32::Foundation::{E_NOINTERFACE, E_POINTER};
use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
use windows::Win32::System::Registry::{RegGetValueW, HKEY, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ};

/// A hidden page is closed after this long, and with the last one the whole browser exits.
pub const IDLE_RELEASE_MS: u32 = 5 * 60 * 1000;

type Waiter = Box<dyn FnOnce(Result<ICoreWebView2Environment>)>;

thread_local! {
    static ENV: RefCell<Option<ICoreWebView2Environment>> = const { RefCell::new(None) };
    /// Callers waiting for the environment that is being created.
    static WAITING: RefCell<Vec<Waiter>> = const { RefCell::new(Vec::new()) };
}

/// `CreateWebViewEnvironmentWithOptionsInternal(checkRunningInstance, runtimeType (0 =
/// installed), userDataFolder, environmentOptions, handler)`, the runtime's own entry point.
type CreateEnv = unsafe extern "system" fn(bool, i32, PCWSTR, *mut core::ffi::c_void, *mut core::ffi::c_void) -> HRESULT;

/// Hands `done` the run's environment: at once if it exists, else once it has been created.
/// Err only if creation couldn't even start (then `done` has been called with the error too).
pub fn start_env(done: Waiter) -> Result<()> {
    if let Some(e) = ENV.with(|e| e.borrow().clone()) {
        done(Ok(e));
        return Ok(());
    }
    let first = WAITING.with(|w| {
        let mut w = w.borrow_mut();
        w.push(done);
        w.len() == 1
    });
    if !first {
        return Ok(());
    }
    create().inspect_err(|e| answer(Err(e.clone())))
}

/// The browser process died: the next `start_env` builds a fresh environment.
pub fn forget_env() {
    ENV.with(|e| e.borrow_mut().take());
}

fn answer(r: Result<ICoreWebView2Environment>) {
    if let Ok(e) = &r {
        ENV.with(|x| *x.borrow_mut() = Some(e.clone()));
    }
    // Taken first: a waiter may call start_env again.
    for w in WAITING.with(|w| std::mem::take(&mut *w.borrow_mut())) {
        w(r.clone());
    }
}

fn create() -> Result<()> {
    let dll = client_dll().ok_or_else(|| Error::new(E_NOINTERFACE, "WebView2 runtime not found"))?;
    #[cfg(not(test))]
    let data = PathBuf::from(crate::install::data_root("LOCALAPPDATA").unwrap_or_default()).join(crate::DATA_DIR).join("WebView2");
    // Tests get their own folder: two processes can't share one while either is starting or
    // stopping its browser (0x8007139F), and the installed LumiBar is usually running.
    #[cfg(test)]
    let data = std::env::temp_dir().join(format!("lumibar-test-webview2-{}-{:?}", std::process::id(), std::thread::current().id()).replace(['(', ')'], ""));
    unsafe {
        let lib = LoadLibraryW(&HSTRING::from(dll.as_path()))?;
        let f = GetProcAddress(lib, s!("CreateWebViewEnvironmentWithOptionsInternal")).ok_or_else(Error::from_win32)?;
        let f: CreateEnv = std::mem::transmute(f);
        let handler = CreateCoreWebView2EnvironmentCompletedHandler::create(Box::new(|hr, env| {
            answer(hr.and_then(|_| env.ok_or_else(|| Error::from(E_POINTER))));
            Ok(())
        }));
        let data = HSTRING::from(data.as_path());
        f(true, 0, PCWSTR(data.as_ptr()), std::ptr::null_mut(), handler.as_raw()).ok()
    }
}

/// Hidden: invisible, asked to use little memory, and suspended (each step skipped on runtimes
/// that lack it). Shown: the reverse.
pub fn set_hidden(c: &ICoreWebView2Controller, hidden: bool) {
    unsafe {
        let wv = c.CoreWebView2().ok();
        if hidden {
            let _ = c.SetIsVisible(false);
            if let Some(w19) = wv.as_ref().and_then(|w| w.cast::<ICoreWebView2_19>().ok()) {
                let _ = w19.SetMemoryUsageTargetLevel(COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL_LOW);
            }
            if let Some(w3) = wv.as_ref().and_then(|w| w.cast::<ICoreWebView2_3>().ok()) {
                let _ = w3.TrySuspend(&TrySuspendCompletedHandler::create(Box::new(|_, _| Ok(()))));
            }
        } else {
            if let Some(w3) = wv.as_ref().and_then(|w| w.cast::<ICoreWebView2_3>().ok()) {
                let _ = w3.Resume();
            }
            if let Some(w19) = wv.as_ref().and_then(|w| w.cast::<ICoreWebView2_19>().ok()) {
                let _ = w19.SetMemoryUsageTargetLevel(COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL_NORMAL);
            }
            let _ = c.SetIsVisible(true);
        }
    }
}

pub(crate) fn reg_sz(root: HKEY, key: &str, name: &str) -> Option<String> {
    let mut buf = [0u16; 1024];
    let mut n = (buf.len() * 2) as u32;
    unsafe { RegGetValueW(root, &HSTRING::from(key), &HSTRING::from(name), RRF_RT_REG_SZ, None, Some(buf.as_mut_ptr() as _), Some(&mut n)).ok().ok()? };
    let s = String::from_utf16_lossy(&buf[..(n as usize / 2).saturating_sub(1)]);
    (!s.is_empty()).then_some(s)
}

/// The installed (Evergreen, stable channel) runtime's client DLL.
pub fn client_dll() -> Option<PathBuf> {
    const KEY: &str = r"Microsoft\EdgeUpdate\ClientState\{F3017226-FE2A-4295-8BDF-00C3A9A7E4C5}";
    [(HKEY_CURRENT_USER, "Software"), (HKEY_LOCAL_MACHINE, r"SOFTWARE\WOW6432Node"), (HKEY_LOCAL_MACHINE, "SOFTWARE")]
        .into_iter()
        .filter_map(|(root, pre)| reg_sz(root, &format!(r"{pre}\{KEY}"), "EBWebView"))
        .map(|dir| PathBuf::from(dir).join(r"EBWebView\x64\EmbeddedBrowserWebView.dll"))
        .find(|p| p.exists())
}

/// Tests: pump window messages and LumiBar's UI queue until `until` or `secs` pass.
#[cfg(test)]
pub(crate) fn pump(until: &dyn Fn() -> bool, secs: u64) {
    use windows::Win32::UI::WindowsAndMessaging::{DispatchMessageW, PeekMessageW, TranslateMessage, MSG, PM_REMOVE};
    let end = std::time::Instant::now() + std::time::Duration::from_secs(secs);
    while !until() && std::time::Instant::now() < end {
        unsafe {
            let mut m = MSG::default();
            while PeekMessageW(&mut m, None, 0, 0, PM_REMOVE).as_bool() {
                let _ = TranslateMessage(&m);
                DispatchMessageW(&m);
            }
        }
        while let Some(ev) = crate::event::pop() {
            if let crate::event::Event::Run(f) = ev {
                f();
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::rc::Rc;

    #[test]
    #[ignore = "starts the WebView2 runtime"]
    fn environment_is_shared() {
        unsafe {
            let _ = windows::Win32::System::Com::CoInitializeEx(None, windows::Win32::System::Com::COINIT_APARTMENTTHREADED);
        }
        let got: Rc<RefCell<Vec<windows::core::Result<ICoreWebView2Environment>>>> = Rc::default();
        for i in 1..=2 {
            let g = got.clone();
            start_env(Box::new(move |r| g.borrow_mut().push(r))).expect("environment started");
            pump(&|| got.borrow().len() == i, 20);
        }
        let got = got.borrow();
        assert_eq!(got.len(), 2, "both callers answered");
        let a = got[0].as_ref().expect("first environment");
        let b = got[1].as_ref().expect("second environment");
        assert_eq!(a.as_raw(), b.as_raw(), "one shared environment");
        assert!(std::env::var_os("WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS").is_none(), "browser flags don't leak to programs LumiBar starts");
    }
}
