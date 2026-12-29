mod events;
pub mod session;
mod status;

pub use events::{BrokerEvents, WorkerEvents};
pub use status::{service_status, ServiceStatus};

use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use windows::Win32::Foundation::HANDLE;

pub const WORKER_FLAG: &str = "--service-worker";
pub const EXIT_ACCESS: u32 = 21;
pub const EXIT_BUSY: u32 = 22;
pub const EXIT_HOST: u32 = 23;
pub const EXIT_RESTORE: u32 = 24;
pub const EXIT_DESKTOP: u32 = 25;

pub fn installation() -> std::io::Result<std::path::PathBuf> {
    Ok(std::env::current_exe()?
        .parent()
        .ok_or(std::io::ErrorKind::InvalidInput)?
        .to_owned())
}

pub struct Handle(OwnedHandle);

impl Handle {
    /// # Safety
    /// The caller transfers a valid, uniquely owned CloseHandle-compatible handle.
    pub unsafe fn take(handle: HANDLE) -> Self {
        Self(unsafe { OwnedHandle::from_raw_handle(handle.0) })
    }

    pub fn raw(&self) -> HANDLE {
        HANDLE(self.0.as_raw_handle())
    }
}
