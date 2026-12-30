//! The few Windows-only bits: autostart, one running copy, the work area, opening a folder.
//! Elsewhere they do nothing (the app is for Windows; this only keeps it building).

pub const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
pub const RUN_VALUE: &str = "ClassroomSync";

/// Opens a folder in Explorer (creating it first, like the Python app).
pub fn open_path(p: &std::path::Path) {
    let _ = std::fs::create_dir_all(p);
    #[cfg(windows)]
    let cmd = std::process::Command::new("explorer").arg(p).spawn();
    #[cfg(target_os = "macos")]
    let cmd = std::process::Command::new("open").arg(p).spawn();
    #[cfg(not(any(windows, target_os = "macos")))]
    let cmd = std::process::Command::new("xdg-open").arg(p).spawn();
    let _ = cmd;
}

#[cfg(windows)]
mod imp {
    use super::{RUN_KEY, RUN_VALUE};
    use windows_sys::Win32::Foundation::{ERROR_ALREADY_EXISTS, GetLastError, RECT};
    use windows_sys::Win32::System::Registry::{
        HKEY_CURRENT_USER, REG_SZ, RRF_RT_ANY, RegDeleteKeyValueW, RegGetValueW, RegSetKeyValueW,
    };
    use windows_sys::Win32::System::Threading::CreateMutexW;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        FindWindowW, IsIconic, SPI_GETWORKAREA, SW_RESTORE, SetForegroundWindow, ShowWindow, SystemParametersInfoW,
    };

    fn w(s: &str) -> Vec<u16> {
        s.encode_utf16().chain([0]).collect()
    }

    /// `"<this exe>" --auto`, what "Sync when Windows starts" runs.
    pub fn autostart_command() -> String {
        let exe = std::env::current_exe().unwrap_or_default();
        format!("\"{}\" --auto", exe.display())
    }

    /// Reads the real registry state (another copy of the app may have changed it).
    pub fn autostart_enabled() -> bool {
        // SAFETY: NUL-terminated strings; no data requested.
        unsafe {
            RegGetValueW(HKEY_CURRENT_USER, w(RUN_KEY).as_ptr(), w(RUN_VALUE).as_ptr(), RRF_RT_ANY, std::ptr::null_mut(),
                         std::ptr::null_mut(), std::ptr::null_mut()) == 0
        }
    }

    pub fn set_autostart(on: bool) {
        // SAFETY: NUL-terminated strings; data is the UTF-16 command including its NUL.
        unsafe {
            if on {
                let data = w(&autostart_command());
                RegSetKeyValueW(HKEY_CURRENT_USER, w(RUN_KEY).as_ptr(), w(RUN_VALUE).as_ptr(), REG_SZ,
                                data.as_ptr().cast(), (data.len() * 2) as u32);
            } else {
                RegDeleteKeyValueW(HKEY_CURRENT_USER, w(RUN_KEY).as_ptr(), w(RUN_VALUE).as_ptr());
            }
        }
    }

    /// False if another Classroom Sync is already running (bug d6). The mutex lives as long as
    /// the process.
    pub fn single_instance() -> bool {
        // SAFETY: a named mutex; its handle is deliberately never closed.
        unsafe {
            let h = CreateMutexW(std::ptr::null(), 0, w(r"Local\ClassroomSync").as_ptr());
            !(h.is_null() || GetLastError() == ERROR_ALREADY_EXISTS)
        }
    }

    /// Brings the already running window to the front.
    pub fn bring_forward(title: &str) {
        // SAFETY: plain window calls on a handle we just looked up.
        unsafe {
            let hwnd = FindWindowW(std::ptr::null(), w(title).as_ptr());
            if !hwnd.is_null() {
                if IsIconic(hwnd) != 0 {
                    ShowWindow(hwnd, SW_RESTORE);
                }
                SetForegroundWindow(hwnd);
            }
        }
    }

    /// Height of the desktop minus the taskbar, in logical pixels (asked before the window
    /// system makes the process DPI-aware, so Windows scales it for us).
    pub fn work_area_height() -> Option<f32> {
        let mut r = RECT { left: 0, top: 0, right: 0, bottom: 0 };
        // SAFETY: r is a valid RECT to fill.
        let ok = unsafe { SystemParametersInfoW(SPI_GETWORKAREA, 0, (&raw mut r).cast(), 0) };
        (ok != 0).then(|| (r.bottom - r.top) as f32)
    }
}

#[cfg(not(windows))]
mod imp {
    pub fn autostart_enabled() -> bool {
        false
    }
    pub fn set_autostart(_: bool) {}
    pub fn single_instance() -> bool {
        true // shortcut: no single-instance guard off Windows; add a lock file if it ever ships there
    }
    pub fn bring_forward(_: &str) {}
    pub fn work_area_height() -> Option<f32> {
        None
    }
}

pub use imp::*;
