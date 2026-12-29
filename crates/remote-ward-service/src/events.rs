use crate::Handle;
use anyhow::{ensure, Result};
use windows::{
    core::HSTRING,
    Win32::{
        Foundation::*,
        Security::{Authorization::*, *},
        System::Threading::*,
    },
};

fn name(id: u32, nonce: u128, kind: &str) -> HSTRING {
    HSTRING::from(format!("Global\\RemoteWard.{id}.{nonce:032x}.{kind}"))
}

fn create(name: HSTRING, owner: &str, rights: SYNCHRONIZATION_ACCESS_RIGHTS) -> Result<Handle> {
    let descriptor = HSTRING::from(format!(
        "O:SYD:P(A;;GA;;;SY)(A;;0x{:08x};;;{owner})",
        (rights | SYNCHRONIZATION_READ_CONTROL).0
    ));
    let mut sd = PSECURITY_DESCRIPTOR::default();
    // SAFETY: the descriptor lives through CreateEventW. Handles are not
    // inherited. Existing objects are rejected even if the caller has access.
    unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            &descriptor,
            SDDL_REVISION_1,
            &mut sd,
            None,
        )?;
        let attrs = SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: sd.0,
            bInheritHandle: false.into(),
        };
        SetLastError(ERROR_SUCCESS);
        let result = CreateEventW(Some(&attrs), true, false, &name);
        let exists = GetLastError() == ERROR_ALREADY_EXISTS;
        let _ = LocalFree(HLOCAL(sd.0));
        let handle = Handle::take(result?);
        ensure!(!exists);
        Ok(handle)
    }
}

fn open(name: HSTRING, rights: SYNCHRONIZATION_ACCESS_RIGHTS) -> Result<Handle> {
    let mut owner = PSID::default();
    let mut sd = PSECURITY_DESCRIPTOR::default();
    // SAFETY: GetSecurityInfo returns an owner pointer inside its descriptor.
    // Test it before releasing the descriptor. Only accept SYSTEM-owned events.
    unsafe {
        let handle = Handle::take(OpenEventW(
            rights | SYNCHRONIZATION_READ_CONTROL,
            false,
            &name,
        )?);
        GetSecurityInfo(
            handle.raw(),
            SE_KERNEL_OBJECT,
            OWNER_SECURITY_INFORMATION,
            Some(&mut owner),
            None,
            None,
            None,
            Some(&mut sd),
        )
        .ok()?;
        let valid = !owner.0.is_null() && IsWellKnownSid(owner, WinLocalSystemSid).as_bool();
        let _ = LocalFree(HLOCAL(sd.0));
        ensure!(valid);
        Ok(handle)
    }
}

pub struct BrokerEvents {
    pub nonce: u128,
    stop: Handle,
    ready: Handle,
}

impl BrokerEvents {
    pub fn new(id: u32, owner: &str) -> Result<Self> {
        let mut bytes = [0; 16];
        getrandom::getrandom(&mut bytes).map_err(|_| anyhow::anyhow!("random"))?;
        let nonce = u128::from_le_bytes(bytes);
        Ok(Self {
            nonce,
            stop: create(name(id, nonce, "stop"), owner, SYNCHRONIZATION_SYNCHRONIZE)?,
            ready: create(name(id, nonce, "ready"), owner, EVENT_MODIFY_STATE)?,
        })
    }

    pub fn ready(&self) -> bool {
        // SAFETY: the event stays open through the nonblocking wait.
        unsafe { WaitForSingleObject(self.ready.raw(), 0) == WAIT_OBJECT_0 }
    }

    pub fn stop(&self) -> Result<()> {
        // SAFETY: this is the broker's own stop event.
        unsafe {
            SetEvent(self.stop.raw())?;
        }
        Ok(())
    }
}

pub struct WorkerEvents {
    stop: Handle,
    ready: Handle,
}

impl WorkerEvents {
    pub fn attach(id: u32, nonce: u128) -> Result<Self> {
        crate::session::current(id)?;
        Ok(Self {
            stop: open(name(id, nonce, "stop"), SYNCHRONIZATION_SYNCHRONIZE)?,
            ready: open(name(id, nonce, "ready"), EVENT_MODIFY_STATE)?,
        })
    }

    pub fn stopping(&self) -> bool {
        // SAFETY: the handle remains valid. Wait errors also revoke access.
        unsafe { WaitForSingleObject(self.stop.raw(), 0) != WAIT_TIMEOUT }
    }

    pub fn signal_ready(&self) -> Result<()> {
        // SAFETY: the worker holds EVENT_MODIFY_STATE on this event.
        unsafe {
            SetEvent(self.ready.raw())?;
        }
        Ok(())
    }
}

#[test]
fn service_rejects_an_ordinary_local_event() {
    let name = HSTRING::from(format!("Local\\RemoteWard.Test.{}", std::process::id()));
    // SAFETY: this test uses a new process-local name and owns both handles.
    unsafe {
        let _event = Handle::take(CreateEventW(None, true, false, &name).unwrap());
        let mut token = HANDLE::default();
        OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token).unwrap();
        let token = Handle::take(token);
        if crate::session::user_sid(&token).unwrap() != "S-1-5-18" {
            assert!(open(name, SYNCHRONIZATION_SYNCHRONIZE).is_err());
        }
    }
}

#[test]
fn events_are_scoped_to_session_launch_and_direction() {
    let stop = name(1, 2, "stop");
    assert_ne!(stop, name(2, 2, "stop"));
    assert_ne!(stop, name(1, 3, "stop"));
    assert_ne!(stop, name(1, 2, "ready"));
    assert!(WorkerEvents::attach(0, 0).is_err());
}
