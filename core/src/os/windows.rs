//! `ferrix stop` / `ferrix reload` on Windows, which has no signals: the server owns two
//! named events and the command line sets them.

use std::io;
use std::time::Duration;

use tokio::sync::mpsc::{unbounded_channel, UnboundedReceiver};
use windows_sys::core::w;
use windows_sys::Win32::Foundation::{
    CloseHandle, GetLastError, LocalFree, SetHandleInformation, ERROR_ACCESS_DENIED,
    ERROR_ALREADY_EXISTS, HANDLE, HANDLE_FLAG_INHERIT, INVALID_HANDLE_VALUE, WAIT_OBJECT_0,
};
use windows_sys::Win32::Security::Authorization::{
    ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use windows_sys::Win32::Security::SECURITY_ATTRIBUTES;
use windows_sys::Win32::System::Console::{
    GetStdHandle, STD_ERROR_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE,
};
use windows_sys::Win32::System::Threading::{
    CreateEventW, OpenEventW, OpenProcess, SetEvent, TerminateProcess, WaitForMultipleObjects,
    WaitForSingleObject, EVENT_MODIFY_STATE, INFINITE, PROCESS_SYNCHRONIZE, PROCESS_TERMINATE,
    SYNCHRONIZATION_SYNCHRONIZE,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Signal {
    Stop,
    Reload,
}

struct Handle(HANDLE);

unsafe impl Send for Handle {}

impl Handle {
    fn new(h: HANDLE) -> io::Result<Self> {
        if h.is_null() {
            Err(io::Error::last_os_error())
        } else {
            Ok(Self(h))
        }
    }
}

impl Drop for Handle {
    fn drop(&mut self) {
        unsafe { CloseHandle(self.0) };
    }
}

fn event_name(pid: u32, signal: Signal) -> Vec<u16> {
    let what = match signal {
        Signal::Stop => "stop",
        Signal::Reload => "reload",
    };
    format!("Global\\ferrix-{pid}-{what}")
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect()
}

/// Only SYSTEM, administrators and the account running the server may signal it.
fn create_event(name: &[u16]) -> io::Result<Handle> {
    unsafe {
        let mut descriptor = std::ptr::null_mut();
        if ConvertStringSecurityDescriptorToSecurityDescriptorW(
            w!("D:(A;;GA;;;SY)(A;;GA;;;BA)(A;;GA;;;OW)"),
            SDDL_REVISION_1,
            &mut descriptor,
            std::ptr::null_mut(),
        ) == 0
        {
            return Err(io::Error::last_os_error());
        }
        let attributes = SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: descriptor,
            bInheritHandle: 0,
        };
        let h = CreateEventW(&attributes, 0, 0, name.as_ptr());
        let code = GetLastError();
        LocalFree(descriptor);
        if h.is_null() {
            return Err(io::Error::from_raw_os_error(code as i32));
        }
        let h = Handle(h);
        if code == ERROR_ALREADY_EXISTS {
            return Err(io::Error::from_raw_os_error(code as i32));
        }
        Ok(h)
    }
}

/// Signals sent to this process. While the receiver's events exist, `is_running` is true.
pub fn listen() -> io::Result<UnboundedReceiver<Signal>> {
    let pid = std::process::id();
    let stop = create_event(&event_name(pid, Signal::Stop))?;
    let reload = create_event(&event_name(pid, Signal::Reload))?;
    let (tx, rx) = unbounded_channel();
    std::thread::Builder::new()
        .name("ferrix-control".into())
        .spawn(move || {
            let events = (stop, reload);
            let handles = [events.0 .0, events.1 .0];
            loop {
                let hit = unsafe { WaitForMultipleObjects(2, handles.as_ptr(), 0, INFINITE) };
                let signal = match hit.wrapping_sub(WAIT_OBJECT_0) {
                    0 => Signal::Stop,
                    1 => Signal::Reload,
                    _ => return,
                };
                if tx.send(signal).is_err() {
                    return;
                }
            }
        })?;
    Ok(rx)
}

pub fn is_running(pid: u32) -> bool {
    let name = event_name(pid, Signal::Stop);
    match Handle::new(unsafe { OpenEventW(SYNCHRONIZATION_SYNCHRONIZE, 0, name.as_ptr()) }) {
        Ok(_) => true,
        Err(e) => e.raw_os_error() == Some(ERROR_ACCESS_DENIED as i32),
    }
}

pub fn signal(pid: u32, signal: Signal) -> io::Result<()> {
    let name = event_name(pid, signal);
    let event = Handle::new(unsafe { OpenEventW(EVENT_MODIFY_STATE, 0, name.as_ptr()) })?;
    if unsafe { SetEvent(event.0) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

pub struct Process(Handle);

impl Process {
    pub fn open(pid: u32) -> io::Result<Self> {
        Handle::new(unsafe { OpenProcess(PROCESS_SYNCHRONIZE | PROCESS_TERMINATE, 0, pid) })
            .map(Self)
    }

    /// True when the process ended within `timeout`.
    pub fn wait(&self, timeout: Duration) -> bool {
        let ms = timeout.as_millis().min(u128::from(INFINITE - 1)) as u32;
        unsafe { WaitForSingleObject(self.0 .0, ms) == WAIT_OBJECT_0 }
    }

    pub fn terminate(&self) -> io::Result<()> {
        if unsafe { TerminateProcess(self.0 .0, 1) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}

/// Keeps a background server from holding this command's console or pipes open.
pub fn keep_stdio_private() {
    for id in [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
        unsafe {
            let h = GetStdHandle(id);
            if !h.is_null() && h != INVALID_HANDLE_VALUE {
                SetHandleInformation(h, HANDLE_FLAG_INHERIT, 0);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn signals_reach_the_listener() {
        let pid = std::process::id();
        assert!(!is_running(pid));
        assert!(signal(pid, Signal::Stop).is_err());
        let mut rx = listen().unwrap();
        assert!(is_running(pid));
        assert!(listen().is_err(), "the names are taken");
        signal(pid, Signal::Reload).unwrap();
        assert_eq!(rx.recv().await, Some(Signal::Reload));
        signal(pid, Signal::Stop).unwrap();
        assert_eq!(rx.recv().await, Some(Signal::Stop));
    }

    #[test]
    fn a_child_process_can_be_waited_for_and_ended() {
        let mut child = std::process::Command::new("ping")
            .args(["-n", "30", "127.0.0.1"])
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let p = Process::open(child.id()).unwrap();
        assert!(!p.wait(Duration::from_millis(50)));
        p.terminate().unwrap();
        assert!(p.wait(Duration::from_secs(5)));
        let _ = child.wait();
    }
}
