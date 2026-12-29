//! The browser processes that run on one of OUR profiles, found by who holds `<profile>\lockfile`
//! open (Chromium keeps it open for as long as it runs). The user's normal browser never holds
//! that file, so it can't be found, or closed, by mistake.
//!
//! shortcut: Windows only; elsewhere nothing is found (Chromium clears a stale SingletonLock
//! itself). Add /proc or lsof if the app ever ships there.

#[cfg(windows)]
mod imp {
    use crate::{WIN_APP_PATHS, file};
    use classroom_core::trace;
    use std::collections::HashMap;
    use std::os::windows::ffi::OsStrExt;
    use std::path::Path;
    use std::time::{Duration, Instant};
    use windows_sys::Win32::Foundation::{CloseHandle, HWND, INVALID_HANDLE_VALUE, LPARAM};
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
    };
    use windows_sys::Win32::System::RestartManager::{
        RM_PROCESS_INFO, RmEndSession, RmGetList, RmRegisterResources, RmStartSession,
    };
    use windows_sys::Win32::System::Threading::{OpenProcess, PROCESS_TERMINATE, TerminateProcess};
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        EnumWindows, GetWindowThreadProcessId, IsWindowVisible, PostMessageW, WM_CLOSE,
    };

    /// Processes that have the file open (Windows' Restart Manager; it only looks).
    fn users(path: &Path) -> Vec<u32> {
        if !path.exists() {
            return vec![];
        }
        let path: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
        let mut out = vec![RM_PROCESS_INFO::default(); 8];
        let (mut session, mut key, mut needed, mut n, mut why) = (0u32, [0u16; 33], 0u32, out.len() as u32, 0u32);
        // SAFETY: every pointer is to a live local of the size the call expects; the session is ended.
        unsafe {
            if RmStartSession(&mut session, 0, key.as_mut_ptr()) != 0 {
                return vec![];
            }
            let ok = RmRegisterResources(session, 1, &path.as_ptr(), 0, std::ptr::null(), 0, std::ptr::null()) == 0
                && RmGetList(session, &mut needed, &mut n, out.as_mut_ptr(), &mut why) == 0;
            RmEndSession(session);
            out.truncate(if ok { n as usize } else { 0 });
        }
        out.iter().map(|p| p.Process.dwProcessId).collect()
    }

    /// pid → (parent pid, exe name in lower case)
    fn processes() -> HashMap<u32, (u32, String)> {
        let mut out = HashMap::new();
        // SAFETY: e.dwSize is set as required; the snapshot handle is closed.
        unsafe {
            let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
            if snap == INVALID_HANDLE_VALUE {
                return out;
            }
            let mut e = PROCESSENTRY32W { dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32, ..Default::default() };
            let mut more = Process32FirstW(snap, &mut e);
            while more != 0 {
                let len = e.szExeFile.iter().position(|c| *c == 0).unwrap_or(e.szExeFile.len());
                let name = String::from_utf16_lossy(&e.szExeFile[..len]).to_lowercase();
                out.insert(e.th32ProcessID, (e.th32ParentProcessID, name));
                more = Process32NextW(snap, &mut e);
            }
            CloseHandle(snap);
        }
        out
    }

    /// Browsers running on `profile`. Not those of another running Classroom Sync (the app and the
    /// command line can both run), nor, unless `mine`, those this process started.
    pub fn browsers(profile: &Path, exe: &str, mine: bool) -> Vec<u32> {
        let users = users(&profile.join("lockfile"));
        if users.is_empty() {
            return users;
        }
        let all = processes();
        let me = std::process::id();
        users
            .into_iter()
            .filter(|pid| {
                let Some((parent, name)) = all.get(pid) else { return false };
                let browser = WIN_APP_PATHS.contains(&name.as_str()) || *name == file(exe); // e.g. not a virus scanner
                let started_by_us = *parent == me
                    || all.get(parent).is_some_and(|(_, n)| n.starts_with("classroomsync") || n.starts_with("classroom-sync"));
                browser && (!started_by_us || (mine && *parent == me))
            })
            .collect()
    }

    fn windows(pids: &[u32]) -> Vec<HWND> {
        struct Find<'a>(&'a [u32], Vec<HWND>);
        unsafe extern "system" fn each(w: HWND, p: LPARAM) -> i32 {
            // SAFETY: p is the &mut Find below, alive during EnumWindows.
            unsafe {
                let f = &mut *(p as *mut Find);
                let mut pid = 0;
                GetWindowThreadProcessId(w, &mut pid);
                if f.0.contains(&pid) && IsWindowVisible(w) != 0 {
                    f.1.push(w);
                }
            }
            1
        }
        let mut f = Find(pids, vec![]);
        // SAFETY: `each` only uses f while this call runs.
        unsafe { EnumWindows(Some(each), (&raw mut f) as LPARAM) };
        f.1
    }

    pub fn has_window(pids: &[u32]) -> bool {
        !pids.is_empty() && !windows(pids).is_empty()
    }

    /// Closes the browsers on `profile`: first as if the user closed the window (that saves the
    /// cookies), then by force.
    pub fn close(profile: &Path, exe: &str, mine: bool) {
        let gone = || {
            let end = Instant::now() + Duration::from_secs(3);
            while Instant::now() < end {
                if browsers(profile, exe, mine).is_empty() {
                    return true;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            false
        };
        let pids = browsers(profile, exe, mine);
        if pids.is_empty() {
            return;
        }
        trace(&format!("Closing the browser on our profile {} (pid {pids:?})", profile.display()));
        let open = windows(&pids);
        for w in &open {
            // SAFETY: posting to a window that is gone just fails.
            unsafe { PostMessageW(*w, WM_CLOSE, 0, 0) };
        }
        if !open.is_empty() && gone() {
            return;
        }
        for pid in browsers(profile, exe, mine) {
            // SAFETY: the handle is ours and closed again.
            unsafe {
                let h = OpenProcess(PROCESS_TERMINATE, 0, pid);
                if !h.is_null() {
                    TerminateProcess(h, 1);
                    CloseHandle(h);
                }
            }
        }
        gone();
    }
}

#[cfg(not(windows))]
mod imp {
    use std::path::Path;
    pub fn browsers(_: &Path, _: &str, _: bool) -> Vec<u32> {
        vec![]
    }
    pub fn has_window(_: &[u32]) -> bool {
        false
    }
    pub fn close(_: &Path, _: &str, _: bool) {}
}

pub use imp::*;
