use std::ffi::OsString;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::path::Path;
use windows::core::{w, Error, Result, PCWSTR, PWSTR};
use windows::Win32::Foundation::{
    CloseHandle, LocalFree, ERROR_CANCELLED, ERROR_INSUFFICIENT_BUFFER, HANDLE, HLOCAL, HWND,
};
use windows::Win32::Security::Authorization::ConvertSidToStringSidW;
use windows::Win32::Security::{
    GetTokenInformation, TokenElevation, TokenUser, TOKEN_ELEVATION, TOKEN_QUERY, TOKEN_USER,
};
use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
use windows::Win32::UI::Shell::{
    ShellExecuteExW, SEE_MASK_FLAG_NO_UI, SEE_MASK_NOASYNC, SHELLEXECUTEINFOW,
};
use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

struct OwnedHandle(HANDLE);

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        // SAFETY: OwnedHandle exclusively owns the handle returned by OpenProcessToken.
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

fn open_process_token() -> Result<OwnedHandle> {
    let mut token = HANDLE::default();
    // SAFETY: GetCurrentProcess returns the current process pseudo-handle; token is initialized on success.
    unsafe {
        OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token)?;
    }
    Ok(OwnedHandle(token))
}

pub fn is_elevated() -> bool {
    let Ok(token) = open_process_token() else {
        return false;
    };
    let mut elevation = TOKEN_ELEVATION::default();
    let mut returned = 0u32;
    // SAFETY: `token` is open with TOKEN_QUERY and `elevation` matches `size_of::<TOKEN_ELEVATION>()`.
    let res = unsafe {
        GetTokenInformation(
            token.0,
            TokenElevation,
            Some((&raw mut elevation).cast()),
            size_of::<TOKEN_ELEVATION>() as u32,
            &mut returned,
        )
    };
    res.is_ok() && elevation.TokenIsElevated != 0
}

pub fn current_user_sid() -> Result<String> {
    let token = open_process_token()?;
    let mut required = 0u32;
    // SAFETY: Querying the required buffer size with a null output pointer.
    let size_res = unsafe { GetTokenInformation(token.0, TokenUser, None, 0, &mut required) };
    if let Err(err) = size_res {
        if err.code() != ERROR_INSUFFICIENT_BUFFER.to_hresult() {
            return Err(err);
        }
    }
    if required == 0 {
        return Err(Error::from_win32());
    }
    let mut buffer = vec![0u64; (required as usize).div_ceil(size_of::<u64>())];
    let mut returned = 0u32;
    // SAFETY: `buffer` is u64-aligned (sufficient for TOKEN_USER) and at least `required` bytes long.
    unsafe {
        GetTokenInformation(
            token.0,
            TokenUser,
            Some(buffer.as_mut_ptr().cast()),
            (buffer.len() * size_of::<u64>()) as u32,
            &mut returned,
        )?;
        let token_user = &*buffer.as_ptr().cast::<TOKEN_USER>();
        let mut sid_ptr = PWSTR::null();
        ConvertSidToStringSidW(token_user.User.Sid, &mut sid_ptr)?;
        let mut len = 0usize;
        while *sid_ptr.0.add(len) != 0 {
            len += 1;
        }
        let sid = OsString::from_wide(std::slice::from_raw_parts(sid_ptr.0, len))
            .to_string_lossy()
            .into_owned();
        let _ = LocalFree(HLOCAL(sid_ptr.0.cast()));
        Ok(sid)
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum RelaunchError {
    Cancelled,
    Failed(String),
}

pub fn relaunch_elevated(
    args: &[OsString],
    cwd: Option<&Path>,
) -> std::result::Result<(), RelaunchError> {
    let exe = std::env::current_exe().map_err(|e| RelaunchError::Failed(e.to_string()))?;
    let exe_w: Vec<u16> = exe.as_os_str().encode_wide().chain([0]).collect();
    if exe_w[..exe_w.len() - 1].contains(&0) {
        return Err(RelaunchError::Failed(
            "Путь к приложению содержит недопустимый символ".into(),
        ));
    }
    let params_w = crate::launch_options::build_elevated_args(args)
        .map_err(|msg| RelaunchError::Failed(msg.into()))?;
    let cwd_w = match cwd {
        Some(dir) => {
            let encoded: Vec<u16> = dir.as_os_str().encode_wide().chain([0]).collect();
            if encoded[..encoded.len() - 1].contains(&0) {
                return Err(RelaunchError::Failed(
                    "Рабочая папка содержит недопустимый символ".into(),
                ));
            }
            Some(encoded)
        }
        None => None,
    };

    let mut info = SHELLEXECUTEINFOW {
        cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOASYNC | SEE_MASK_FLAG_NO_UI,
        hwnd: HWND::default(),
        lpVerb: w!("runas"),
        lpFile: PCWSTR(exe_w.as_ptr()),
        lpParameters: PCWSTR(params_w.as_ptr()),
        lpDirectory: cwd_w
            .as_ref()
            .map_or(PCWSTR::null(), |dir| PCWSTR(dir.as_ptr())),
        nShow: SW_SHOWNORMAL.0,
        ..Default::default()
    };

    // SAFETY: All UTF-16 buffers outlive the synchronous ShellExecuteExW call (SEE_MASK_NOASYNC).
    unsafe { ShellExecuteExW(&mut info) }.map_err(|err| {
        if err.code() == ERROR_CANCELLED.to_hresult() {
            RelaunchError::Cancelled
        } else {
            RelaunchError::Failed(err.to_string())
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn current_user_sid_returns_valid_sid_and_elevation_query_succeeds() {
        let sid = current_user_sid().expect("TokenUser query must succeed");
        assert!(sid.starts_with("S-1-"), "unexpected SID: {sid}");
        let _ = is_elevated();
    }
}
