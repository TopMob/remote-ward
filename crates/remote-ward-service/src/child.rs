use anyhow::{ensure, Result};
use remote_ward_service::*;
use std::{
    path::Path,
    time::{Duration, Instant},
};
use windows::{
    core::{HSTRING, PWSTR},
    Win32::{
        Foundation::*,
        System::{Environment::*, JobObjects::*, Threading::*},
    },
};

pub struct Child {
    pub id: u32,
    pub started: Instant,
    pub events: BrokerEvents,
    process: Handle,
    _job: Handle,
}

impl Child {
    pub fn spawn(dir: &Path, id: u32, sid: &str, token: Handle) -> Result<Self> {
        let events = BrokerEvents::new(id, sid)?;
        let exe = HSTRING::from(dir.join("host-server.exe").as_os_str());
        let cwd = HSTRING::from(dir.as_os_str());
        let mut command: Vec<u16> = format!("\"{exe}\" {WORKER_FLAG} {id} {}\0", events.nonce)
            .encode_utf16()
            .collect();
        let mut desktop: Vec<u16> = "winsta0\\default\0".encode_utf16().collect();
        let startup = STARTUPINFOW {
            cb: size_of::<STARTUPINFOW>() as u32,
            lpDesktop: PWSTR(desktop.as_mut_ptr()),
            ..Default::default()
        };
        let mut info = PROCESS_INFORMATION::default();
        let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        let mut environment = std::ptr::null_mut();
        // SAFETY: all buffers and the primary token outlive CreateProcessAsUserW.
        // No service handles are inherited. Keep the primary thread suspended
        // until the job owns the process and close every returned handle.
        unsafe {
            let job = Handle::take(CreateJobObjectW(None, None)?);
            SetInformationJobObject(
                job.raw(),
                JobObjectExtendedLimitInformation,
                std::ptr::addr_of!(limits).cast(),
                size_of_val(&limits) as u32,
            )?;
            CreateEnvironmentBlock(&mut environment, token.raw(), false)?;
            let result = CreateProcessAsUserW(
                token.raw(),
                &exe,
                PWSTR(command.as_mut_ptr()),
                None,
                None,
                false,
                CREATE_SUSPENDED | CREATE_NO_WINDOW | CREATE_UNICODE_ENVIRONMENT,
                Some(environment),
                &cwd,
                &startup,
                &mut info,
            );
            let _ = DestroyEnvironmentBlock(environment);
            result?;
            let process = Handle::take(info.hProcess);
            let thread = Handle::take(info.hThread);
            if let Err(e) = AssignProcessToJobObject(job.raw(), process.raw()) {
                let _ = TerminateProcess(process.raw(), EXIT_HOST);
                return Err(e.into());
            }
            ensure!(session::console() == Some(id) && session::unlocked(id)?);
            ensure!(ResumeThread(thread.raw()) == 1);
            Ok(Self {
                id,
                started: Instant::now(),
                events,
                process,
                _job: job,
            })
        }
    }

    pub fn exit(&self, wait: Duration) -> Option<&'static str> {
        let mut code = 0;
        // SAFETY: the process remains owned while waiting and reading its exit code.
        unsafe {
            match WaitForSingleObject(self.process.raw(), wait.as_millis() as u32) {
                WAIT_TIMEOUT => return None,
                WAIT_OBJECT_0 if GetExitCodeProcess(self.process.raw(), &mut code).is_ok() => {}
                _ => return Some("failed"),
            }
        }
        Some(match code {
            0 => "stopped",
            EXIT_BUSY => "busy",
            EXIT_ACCESS => "access",
            EXIT_DESKTOP => "desktop",
            EXIT_RESTORE => "restore",
            _ => "failed",
        })
    }

    pub fn stop(self) -> &'static str {
        let _ = self.events.stop();
        self.exit(Duration::from_secs(10)).unwrap_or("timeout")
    }
}
