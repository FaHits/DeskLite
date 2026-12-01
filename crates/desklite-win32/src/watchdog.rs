use std::os::windows::process::CommandExt;
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};

use windows::Win32::Foundation::{CloseHandle, HANDLE, HWND, WAIT_OBJECT_0};
use windows::Win32::System::Diagnostics::Debug::{
    EXCEPTION_CONTINUE_SEARCH, EXCEPTION_POINTERS, SetUnhandledExceptionFilter,
};
use windows::Win32::System::Threading::{
    CREATE_NO_WINDOW, CreateEventW, GetCurrentProcessId, INFINITE, OpenEventW, OpenProcess,
    PROCESS_SYNCHRONIZE, SYNCHRONIZATION_SYNCHRONIZE, SetEvent, WaitForSingleObject,
};
use windows::Win32::UI::WindowsAndMessaging::{
    FindWindowExW, FindWindowW, GetDesktopWindow, IsWindow, SW_SHOW, ShowWindowAsync,
};
use windows::core::{HSTRING, w};

use crate::desktop_listview::{probe_desktop_window_tree, restore_all_desktop_icons};

const WATCHDOG_FLAG: &str = "--desktop-watchdog";

static CACHED_DEFVIEW_HWND: AtomicIsize = AtomicIsize::new(0);
static CACHED_LISTVIEW_HWND: AtomicIsize = AtomicIsize::new(0);

fn clean_exit_event_name(pid: u32) -> HSTRING {
    HSTRING::from(format!("Local\\DeskLiteCleanExit_{pid}"))
}

/// Refreshes cached desktop `SHELLDLL_DefView` / `SysListView32` handles for lock-free
/// unhandled-exception recovery.
pub fn refresh_cached_desktop_handles() {
    if let Some(tree) = probe_desktop_window_tree() {
        CACHED_DEFVIEW_HWND.store(tree.shell_def_view.0 as isize, Ordering::Release);
        CACHED_LISTVIEW_HWND.store(tree.list_view.0 as isize, Ordering::Release);
    }
}

/// Checks CLI arguments for `--desktop-watchdog <parent_pid>`. When present, waits for the
/// parent process to exit and restores Windows desktop icons if the clean-exit event was not signaled.
pub fn handle_watchdog_cli_args(args: &[String]) -> Option<i32> {
    let pos = args.iter().position(|a| a == WATCHDOG_FLAG)?;
    let pid: u32 = args.get(pos + 1)?.parse().ok()?;
    let event_name = clean_exit_event_name(pid);

    unsafe {
        // Hold our own handle to the clean-exit event while waiting so parent termination
        // cannot destroy the kernel object before we read its signaled state.
        let pre_event = OpenEventW(SYNCHRONIZATION_SYNCHRONIZE, false, &event_name).ok();

        if let Ok(parent) = OpenProcess(PROCESS_SYNCHRONIZE, false, pid) {
            let _ = WaitForSingleObject(parent, INFINITE);
            let _ = CloseHandle(parent);
        }

        let event_handle = pre_event
            .or_else(|| OpenEventW(SYNCHRONIZATION_SYNCHRONIZE, false, &event_name).ok());

        let clean_exit = match event_handle {
            Some(ev) => {
                let signaled = WaitForSingleObject(ev, 0) == WAIT_OBJECT_0;
                let _ = CloseHandle(ev);
                signaled
            }
            None => false,
        };

        if !clean_exit {
            restore_all_desktop_icons();
        }
    }

    Some(0)
}

/// Guard owning the clean-exit named event for the out-of-process desktop-icon watchdog.
pub struct DesktopWatchdogGuard {
    clean_event: isize,
    signaled: AtomicBool,
}

impl DesktopWatchdogGuard {
    /// Marks the current exit as clean so the watchdog leaves desktop icon restoration to normal teardown.
    pub fn signal_clean_exit(&self) {
        if !self.signaled.swap(true, Ordering::AcqRel) && self.clean_event != 0 {
            unsafe {
                let _ = SetEvent(HANDLE(self.clean_event as *mut _));
            }
        }
    }
}

impl Drop for DesktopWatchdogGuard {
    fn drop(&mut self) {
        self.signal_clean_exit();
        if self.clean_event != 0 {
            unsafe {
                let _ = CloseHandle(HANDLE(self.clean_event as *mut _));
            }
            self.clean_event = 0;
        }
    }
}

/// Spawns a lightweight hidden watchdog subprocess (`--desktop-watchdog <pid>`) that restores
/// native desktop icons if the main process aborts, crashes, or is terminated externally.
pub fn spawn_desktop_watchdog() -> Option<DesktopWatchdogGuard> {
    let pid = unsafe { GetCurrentProcessId() };
    let event_name = clean_exit_event_name(pid);
    let event_handle = unsafe { CreateEventW(None, true, false, &event_name) }.ok()?;
    if event_handle.is_invalid() {
        return None;
    }

    let Ok(exe) = std::env::current_exe() else {
        unsafe {
            let _ = CloseHandle(event_handle);
        }
        return None;
    };

    let spawn_res = Command::new(exe)
        .arg(WATCHDOG_FLAG)
        .arg(pid.to_string())
        .creation_flags(CREATE_NO_WINDOW.0)
        .spawn();

    if spawn_res.is_err() {
        unsafe {
            let _ = CloseHandle(event_handle);
        }
        return None;
    }

    Some(DesktopWatchdogGuard {
        clean_event: event_handle.0 as isize,
        signaled: AtomicBool::new(false),
    })
}

unsafe fn show_async_if_valid(hwnd: HWND) {
    if !hwnd.is_invalid() && unsafe { IsWindow(Some(hwnd)).as_bool() } {
        unsafe {
            let _ = ShowWindowAsync(hwnd, SW_SHOW);
        }
    }
}

unsafe extern "system" fn unhandled_exception_desktop_restore_filter(
    _info: *const EXCEPTION_POINTERS,
) -> i32 {
    // Strictly lock-free and allocation-free: safe even during heap corruption or mutex poison.
    let cached_def = CACHED_DEFVIEW_HWND.load(Ordering::Acquire);
    let cached_lv = CACHED_LISTVIEW_HWND.load(Ordering::Acquire);
    if cached_def != 0 {
        unsafe { show_async_if_valid(HWND(cached_def as *mut _)) };
    }
    if cached_lv != 0 {
        unsafe { show_async_if_valid(HWND(cached_lv as *mut _)) };
    }

    if let Ok(progman) = unsafe { FindWindowW(w!("Progman"), None) }
        && !progman.is_invalid()
    {
        if let Ok(def_view) = unsafe { FindWindowExW(Some(progman), None, w!("SHELLDLL_DefView"), None) }
            && !def_view.is_invalid()
        {
            unsafe { show_async_if_valid(def_view) };
            if let Ok(lv) = unsafe { FindWindowExW(Some(def_view), None, w!("SysListView32"), None) } {
                unsafe { show_async_if_valid(lv) };
            }
        } else {
            let desktop = unsafe { GetDesktopWindow() };
            let mut worker = HWND::default();
            for _ in 0..256 {
                let Ok(w) = (unsafe { FindWindowExW(Some(desktop), Some(worker), w!("WorkerW"), None) })
                else {
                    break;
                };
                if w.is_invalid() {
                    break;
                }
                worker = w;
                if let Ok(def_view) =
                    unsafe { FindWindowExW(Some(worker), None, w!("SHELLDLL_DefView"), None) }
                    && !def_view.is_invalid()
                {
                    unsafe { show_async_if_valid(def_view) };
                    if let Ok(lv) =
                        unsafe { FindWindowExW(Some(def_view), None, w!("SysListView32"), None) }
                    {
                        unsafe { show_async_if_valid(lv) };
                    }
                    break;
                }
            }
        }
    }

    EXCEPTION_CONTINUE_SEARCH
}

/// Installs a lock-free `SetUnhandledExceptionFilter` that asynchronously restores
/// `SHELLDLL_DefView` / `SysListView32` visibility before process crash teardown.
pub fn install_unhandled_exception_desktop_restore() {
    refresh_cached_desktop_handles();
    unsafe {
        let _ = SetUnhandledExceptionFilter(Some(unhandled_exception_desktop_restore_filter));
    }
}
