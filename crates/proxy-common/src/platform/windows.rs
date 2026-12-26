use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::time::Duration;
use windows_sys::Win32::{
    Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE},
    System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, Process32First, Process32Next, PROCESSENTRY32, TH32CS_SNAPPROCESS,
    },
    System::Threading::{
        GetCurrentProcessId, OpenProcess, WaitForSingleObject, PROCESS_SYNCHRONIZE,
    },
};

struct ScopedSnapshot(HANDLE);

impl Drop for ScopedSnapshot {
    fn drop(&mut self) {
        if self.0 != INVALID_HANDLE_VALUE {
            unsafe { CloseHandle(self.0) };
        }
    }
}

fn parent_pid() -> u32 {
    unsafe {
        let pid = GetCurrentProcessId();
        let snap_handle = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);

        if snap_handle == INVALID_HANDLE_VALUE {
            return 0;
        }

        let _snap = ScopedSnapshot(snap_handle);

        let mut entry: PROCESSENTRY32 = std::mem::zeroed();
        entry.dwSize = std::mem::size_of::<PROCESSENTRY32>() as u32;

        if Process32First(snap_handle, &mut entry) != 0 {
            loop {
                if entry.th32ProcessID == pid {
                    return entry.th32ParentProcessID;
                }
                if Process32Next(snap_handle, &mut entry) == 0 {
                    break;
                }
            }
        }

        0
    }
}

pub fn monitor_parent() -> impl std::future::Future<Output = ()> {
    let handle = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, parent_pid()) };
    let parent = (!handle.is_null()).then(|| unsafe { OwnedHandle::from_raw_handle(handle) });
    async move {
        let Some(parent) = parent else {
            return std::future::pending().await;
        };
        while unsafe { WaitForSingleObject(parent.as_raw_handle(), 0) } != 0 {
            tokio::time::sleep(Duration::from_secs(5)).await;
        }
    }
}
