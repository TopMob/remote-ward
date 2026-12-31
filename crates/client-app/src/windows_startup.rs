pub use crate::launch_options::Registration;
use crate::launch_options::{run_command, Launch};
use std::ffi::OsString;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::path::Path;
use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{
    ERROR_FILE_NOT_FOUND, ERROR_MORE_DATA, ERROR_UNSUPPORTED_TYPE, WIN32_ERROR,
};
use windows::Win32::System::Registry::{
    RegDeleteKeyValueW, RegGetValueW, RegSetKeyValueW, HKEY_CURRENT_USER, REG_SZ,
    RRF_RT_REG_BINARY, RRF_RT_REG_SZ,
};

const RUN_KEY: PCWSTR = w!("Software\\Microsoft\\Windows\\CurrentVersion\\Run");
const APPROVED_KEY: PCWSTR =
    w!("Software\\Microsoft\\Windows\\CurrentVersion\\Explorer\\StartupApproved\\Run");
const VALUE_NAME: PCWSTR = w!("Remote-Ward Launcher");

fn io(message: &str, code: WIN32_ERROR) -> String {
    format!(
        "{message}: {}",
        std::io::Error::from_raw_os_error(code.0 as i32)
    )
}

fn command_for_exe(exe: &Path) -> Result<Vec<u16>, String> {
    let dir = exe
        .parent()
        .ok_or_else(|| "Не найдена папка приложения".to_owned())?;
    let exe: Vec<_> = exe.as_os_str().encode_wide().collect();
    let dir: Vec<_> = dir.as_os_str().encode_wide().collect();
    run_command(&exe, &dir).map_err(str::to_owned)
}

fn command() -> Result<Vec<u16>, String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    command_for_exe(&exe)
}

pub fn approved_enabled(raw: &[u8]) -> bool {
    raw.first().is_none_or(|flag| flag & 1 == 0)
}

pub fn is_disabled_in_task_manager() -> bool {
    let mut data = [0u8; 32];
    let mut bytes = std::mem::size_of_val(&data) as u32;
    // SAFETY: `data` is a live writable stack buffer whose byte length is passed in `bytes`.
    let code = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            APPROVED_KEY,
            VALUE_NAME,
            RRF_RT_REG_BINARY,
            None,
            Some(data.as_mut_ptr().cast()),
            Some(&mut bytes),
        )
    };
    if code == WIN32_ERROR(0) {
        let len = (bytes as usize).min(data.len());
        !approved_enabled(&data[..len])
    } else {
        false
    }
}

fn read() -> Result<Option<Vec<u16>>, String> {
    let mut data = [0u16; 260];
    let mut bytes = std::mem::size_of_val(&data) as u32;
    // SAFETY: `data` is a live writable UTF-16 buffer whose exact byte capacity is passed in `bytes`.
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

fn legacy_dir(exe: &Path, existing: &[u16]) -> Option<OsString> {
    let quoted = existing.strip_suffix(&[b'"' as u16, 0])?;
    let arg = quoted.rsplit(|c| *c == b'"' as u16).next()?;
    let slashes = arg.iter().rev().take_while(|c| **c == b'\\' as u16).count();
    let dir = &arg[..arg.len() - slashes / 2];
    let path = OsString::from_wide(dir);
    if !Path::new(&path).is_absolute() || exe.parent()?.as_os_str() == path {
        return None;
    }
    let exe: Vec<_> = exe.as_os_str().encode_wide().collect();
    (run_command(&exe, dir).ok()? == existing).then_some(path)
}

pub fn migrate_legacy(launch: &mut Launch) -> Result<(), String> {
    let Some(existing) = read()? else {
        return Ok(());
    };
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let Some(old_dir) = legacy_dir(&exe, &existing) else {
        return Ok(());
    };
    if matches!(launch, Launch::Auto(dir) if dir.as_os_str() != old_dir) {
        return Ok(());
    }
    let expected = command_for_exe(&exe)?;
    if read()?.as_ref() != Some(&existing) {
        return Ok(());
    }
    update(Some(&expected))?;
    if let Launch::Auto(dir) = launch {
        *dir = exe
            .parent()
            .ok_or("Не найдена папка приложения")?
            .to_owned();
    }
    Ok(())
}

pub fn set(enabled: bool) -> Result<(), String> {
    if !status()?.needs_change(enabled)? {
        return Ok(());
    }
    let command = enabled.then(command).transpose()?;
    update(command.as_deref())
}

fn update(value: Option<&[u16]>) -> Result<(), String> {
    let code = if let Some(command) = value {
        // SAFETY: `command` is null-terminated UTF-16 and lives for the duration of the call;
        // the byte count matches `command.len() * size_of::<u16>()`.
        unsafe {
            RegSetKeyValueW(
                HKEY_CURRENT_USER,
                RUN_KEY,
                VALUE_NAME,
                REG_SZ.0,
                Some(command.as_ptr().cast()),
                std::mem::size_of_val(command) as u32,
            )
        }
    } else {
        // SAFETY: static null-terminated key and value names with HKCU root handle.
        unsafe { RegDeleteKeyValueW(HKEY_CURRENT_USER, RUN_KEY, VALUE_NAME) }
    };
    if code != WIN32_ERROR(0) {
        return Err(io("Не удалось изменить автозапуск Windows", code));
    }
    match (value.is_some(), status()?) {
        (true, Registration::Current) | (false, Registration::Missing) => Ok(()),
        _ => Err("Не удалось подтвердить изменение автозапуска Windows".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_uses_exe_parent_regardless_of_cwd() {
        let exe = Path::new(r"C:\Apps\Remote-Ward\client-app.exe");
        let cmd = command_for_exe(exe).unwrap();
        let text = String::from_utf16(&cmd[..cmd.len() - 1]).unwrap();
        assert_eq!(
            text,
            r#""C:\Apps\Remote-Ward\client-app.exe" --autostart --config-dir "C:\Apps\Remote-Ward""#
        );
        assert_eq!(command_for_exe(exe).unwrap(), cmd);
    }

    #[test]
    fn legacy_entry_matches_only_the_same_exe_with_an_old_absolute_directory() {
        let exe = Path::new(r"E:\Мои проекты\remote-ward\target\release\client-app.exe");
        let wide: Vec<_> = exe.as_os_str().encode_wide().collect();
        let entry =
            |dir: &str| run_command(&wide, &dir.encode_utf16().collect::<Vec<_>>()).unwrap();
        for dir in [
            r"E:\Мои проекты\remote-ward",
            r"D:\",
            r"\\server\share\Ward",
        ] {
            let old = entry(dir);
            assert_eq!(legacy_dir(exe, &old), Some(OsString::from(dir)));
            assert!(legacy_dir(Path::new(r"D:\Ward\client-app.exe"), &old).is_none());
        }
        assert!(legacy_dir(exe, &command_for_exe(exe).unwrap()).is_none());
        assert!(legacy_dir(exe, &entry("relative")).is_none());
    }

    #[test]
    fn migration_rejects_modified_commands_and_malformed_quoting() {
        let exe = Path::new(r"C:\Ward\client-app.exe");
        for args in [
            r#"--autostart --config-dir "D:\old" --extra"#,
            r#"--no-elevate --autostart --config-dir "D:\old""#,
            r#"--autostart --config-dir "D:\old" --config-dir "D:\other""#,
            r#"--autostart --config-dir "D:\""#,
            r#"--autostart --config-dir "D:\old"#,
            r#"--autostart --config-dir D:\old"#,
        ] {
            let raw = format!("\"{}\" {args}\0", exe.display());
            assert!(legacy_dir(exe, &raw.encode_utf16().collect::<Vec<_>>()).is_none());
        }
        assert!(legacy_dir(exe, &[]).is_none());
    }

    #[test]
    fn approved_enabled_parses_startup_approved_flags() {
        assert!(approved_enabled(&[]));
        assert!(approved_enabled(&[0x02, 0, 0, 0]));
        assert!(!approved_enabled(&[0x03, 0, 0, 0]));
        assert!(!approved_enabled(&[0x01]));
    }
}
