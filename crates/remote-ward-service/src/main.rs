mod broker;
mod child;

use std::{ffi::c_void, sync::atomic::Ordering};
use windows::{
    core::{w, PWSTR},
    Win32::{
        Foundation::*,
        System::{RemoteDesktop::WTSSESSION_NOTIFICATION, Services::*},
        UI::WindowsAndMessaging::{
            WTS_CONSOLE_DISCONNECT, WTS_REMOTE_DISCONNECT, WTS_SESSION_LOCK, WTS_SESSION_LOGOFF,
        },
    },
};

unsafe extern "system" fn control(code: u32, event: u32, data: *mut c_void, _: *mut c_void) -> u32 {
    match code {
        SERVICE_CONTROL_STOP | SERVICE_CONTROL_SHUTDOWN => {
            broker::STOP.store(true, Ordering::Release)
        }
        SERVICE_CONTROL_SESSIONCHANGE => {
            if matches!(
                event,
                WTS_SESSION_LOCK
                    | WTS_SESSION_LOGOFF
                    | WTS_CONSOLE_DISCONNECT
                    | WTS_REMOTE_DISCONNECT
            ) && !data.is_null()
            {
                // SAFETY: SCM supplies a WTSSESSION_NOTIFICATION for the duration of this callback.
                let id = unsafe { (*data.cast::<WTSSESSION_NOTIFICATION>()).dwSessionId };
                broker::REVOKED.store(id, Ordering::Release);
            }
        }
        SERVICE_CONTROL_INTERROGATE => {}
        _ => return ERROR_CALL_NOT_IMPLEMENTED.0,
    }
    ERROR_SUCCESS.0
}

unsafe extern "system" fn service_main(_: u32, _: *mut PWSTR) {
    // SAFETY: service callbacks have static lifetime. No pointer to local
    // broker state escapes to the control handler.
    let Ok(handle) =
        (unsafe { RegisterServiceCtrlHandlerExW(w!("RemoteWard"), Some(control), None) })
    else {
        return;
    };
    let report = |state, code| {
        let pending = matches!(state, SERVICE_START_PENDING | SERVICE_STOP_PENDING);
        let status = SERVICE_STATUS {
            dwServiceType: SERVICE_WIN32_OWN_PROCESS,
            dwCurrentState: state,
            dwControlsAccepted: if state == SERVICE_RUNNING {
                SERVICE_ACCEPT_STOP | SERVICE_ACCEPT_SHUTDOWN | SERVICE_ACCEPT_SESSIONCHANGE
            } else {
                0
            },
            dwWin32ExitCode: code,
            dwCheckPoint: u32::from(pending),
            dwWaitHint: if pending { 15000 } else { 0 },
            ..Default::default()
        };
        // SAFETY: SCM reads the status synchronously, with one final STOPPED report.
        unsafe { SetServiceStatus(handle, &status) }
    };
    let _ = report(SERVICE_START_PENDING, 0);
    let Ok(mut broker) = broker::Broker::new() else {
        let _ = report(SERVICE_STOPPED, ERROR_INVALID_DATA.0);
        return;
    };
    if report(SERVICE_RUNNING, 0).is_ok() {
        broker.run();
    }
    let _ = report(SERVICE_STOP_PENDING, 0);
    broker.stop();
    let _ = report(SERVICE_STOPPED, 0);
}

fn main() -> windows::core::Result<()> {
    let mut name: Vec<u16> = "RemoteWard\0".encode_utf16().collect();
    let table = [
        SERVICE_TABLE_ENTRYW {
            lpServiceName: PWSTR(name.as_mut_ptr()),
            lpServiceProc: Some(service_main),
        },
        SERVICE_TABLE_ENTRYW::default(),
    ];
    // SAFETY: the terminated table and service name remain live until dispatcher exit.
    unsafe { StartServiceCtrlDispatcherW(table.as_ptr()) }
}
