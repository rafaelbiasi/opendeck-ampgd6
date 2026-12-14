//! Exit the plugin when the OpenDeck host process disappears.
//!
//! OpenDeck starts every plugin as a child process. When the host is killed
//! abruptly (crash, forced restart, updater) the plugin can keep running even
//! though its socket is gone, and it keeps the HID device open. A fresh
//! OpenDeck instance then fails to claim the device and the UI shows
//! "No devices detected" until the plugin processes are killed by hand.
//!
//! Waiting on the parent process handle is a kernel-level liveness check, so it
//! works even when the plugin is busy or stuck shutting down.

use std::path::PathBuf;

#[cfg(target_os = "windows")]
pub fn spawn() {
    use windows_sys::Win32::Foundation::{CloseHandle, ERROR_INVALID_PARAMETER, GetLastError};
    use windows_sys::Win32::System::Threading::{
        INFINITE, OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject,
    };

    std::thread::spawn(|| {
        let Some(parent) = parent_pid() else {
            log::warn!("Could not determine the OpenDeck process, skipping parent watchdog");
            return;
        };

        let handle = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, parent) };
        if handle.is_null() {
            let error = unsafe { GetLastError() };
            // ERROR_INVALID_PARAMETER means the process no longer exists. Anything
            // else (e.g. access denied) says nothing about whether it is alive.
            if error == ERROR_INVALID_PARAMETER {
                log::warn!("OpenDeck process is already gone, exiting");
                std::process::exit(0);
            }
            log::warn!("Could not open the OpenDeck process (error {error}), skipping watchdog");
            return;
        }

        unsafe {
            WaitForSingleObject(handle, INFINITE);
            CloseHandle(handle);
        }

        log::info!("OpenDeck process {parent} exited, shutting down plugin");
        std::process::exit(0);
    });
}

#[cfg(target_os = "windows")]
fn parent_pid() -> Option<u32> {
    use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW,
        TH32CS_SNAPPROCESS,
    };

    let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
    if snapshot == INVALID_HANDLE_VALUE {
        return None;
    }

    let mut entry: PROCESSENTRY32W = unsafe { std::mem::zeroed() };
    entry.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;

    let current = std::process::id();
    let mut result = None;

    if unsafe { Process32FirstW(snapshot, &mut entry) } != 0 {
        loop {
            if entry.th32ProcessID == current {
                result = Some(entry.th32ParentProcessID);
                break;
            }
            if unsafe { Process32NextW(snapshot, &mut entry) } == 0 {
                break;
            }
        }
    }

    unsafe { CloseHandle(snapshot) };
    result
}

#[cfg(not(target_os = "windows"))]
pub fn spawn() {}

/// The OpenDeck executable
#[cfg(target_os = "windows")]
pub fn parent_exe() -> Option<PathBuf> {
    use std::os::windows::ffi::OsStringExt;
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{
        OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
    };

    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, parent_pid()?) };
    if handle.is_null() {
        return None;
    }

    let mut path = [0u16; 1024];
    let mut len = path.len() as u32;
    let found = unsafe { QueryFullProcessImageNameW(handle, 0, path.as_mut_ptr(), &mut len) } != 0;
    unsafe { CloseHandle(handle) };

    found.then(|| std::ffi::OsString::from_wide(&path[..len as usize]).into())
}

/// The OpenDeck executable
#[cfg(target_os = "linux")]
pub fn parent_exe() -> Option<PathBuf> {
    std::fs::read_link(format!("/proc/{}/exe", std::os::unix::process::parent_id())).ok()
}

/// The OpenDeck executable
#[cfg(target_os = "macos")]
pub fn parent_exe() -> Option<PathBuf> {
    let output = std::process::Command::new("ps")
        .args(["-o", "comm=", "-p"])
        .arg(std::os::unix::process::parent_id().to_string())
        .output()
        .ok()?;
    let path = String::from_utf8(output.stdout).ok()?;
    let path = path.trim();
    (!path.is_empty()).then(|| path.into())
}
