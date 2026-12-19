use crate::launch_options::run_command;
pub use crate::launch_options::Registration;
use std::os::windows::ffi::OsStrExt;
use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{
    ERROR_FILE_NOT_FOUND, ERROR_MORE_DATA, ERROR_UNSUPPORTED_TYPE, WIN32_ERROR,
};
use windows::Win32::System::Registry::{
    RegDeleteKeyValueW, RegGetValueW, RegSetKeyValueW, HKEY_CURRENT_USER, REG_SZ, RRF_RT_REG_SZ,
};

const RUN_KEY: PCWSTR = w!("Software\\Microsoft\\Windows\\CurrentVersion\\Run");
const VALUE_NAME: PCWSTR = w!("Remote-Ward Launcher");

fn io(message: &str, code: WIN32_ERROR) -> String {
    format!(
        "{message}: {}",
        std::io::Error::from_raw_os_error(code.0 as i32)
    )
}

fn command() -> Result<Vec<u16>, String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let dir = std::env::current_dir().map_err(|e| e.to_string())?;
    let exe: Vec<_> = exe.as_os_str().encode_wide().collect();
    let dir: Vec<_> = dir.as_os_str().encode_wide().collect();
    run_command(&exe, &dir).map_err(str::to_owned)
}

fn read() -> Result<Option<Vec<u16>>, String> {
    let mut data = [0u16; 260];
    let mut bytes = std::mem::size_of_val(&data) as u32;
    let code = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            RUN_KEY,
            VALUE_NAME,
            RRF_RT_REG_SZ,
            None,
            Some(data.as_mut_ptr().cast()),
            Some(&mut bytes),
        )
    };
    match code {
        ERROR_FILE_NOT_FOUND => Ok(None),
        ERROR_MORE_DATA | ERROR_UNSUPPORTED_TYPE => Ok(Some(Vec::new())),
        WIN32_ERROR(0)
            if bytes as usize <= std::mem::size_of_val(&data) && bytes.is_multiple_of(2) =>
        {
            Ok(Some(data[..(bytes as usize / 2)].to_vec()))
        }
        WIN32_ERROR(0) => Ok(Some(Vec::new())),
        _ => Err(io("Не удалось прочитать автозапуск Windows", code)),
    }
}

pub fn status() -> Result<Registration, String> {
    let existing = read()?;
    let expected = command().ok();
    Ok(Registration::assess(
        existing.as_deref(),
        expected.as_deref(),
    ))
}

pub fn set(enabled: bool) -> Result<(), String> {
    if !status()?.needs_change(enabled)? {
        return Ok(());
    }
    let code = if enabled {
        let command = command()?;
        unsafe {
            RegSetKeyValueW(
                HKEY_CURRENT_USER,
                RUN_KEY,
                VALUE_NAME,
                REG_SZ.0,
                Some(command.as_ptr().cast()),
                (command.len() * 2) as u32,
            )
        }
    } else {
        unsafe { RegDeleteKeyValueW(HKEY_CURRENT_USER, RUN_KEY, VALUE_NAME) }
    };
    if code != WIN32_ERROR(0) {
        return Err(io("Не удалось изменить автозапуск Windows", code));
    }
    match (enabled, status()?) {
        (true, Registration::Current) | (false, Registration::Missing) => Ok(()),
        _ => Err("Не удалось подтвердить изменение автозапуска Windows".into()),
    }
}
