use std::ffi::OsString;
use std::path::PathBuf;

pub const STARTUP_FLAG: &str = "--autostart";
pub const CONFIG_DIR_FLAG: &str = "--config-dir";
const MAX_RUN_COMMAND: usize = 259;

#[derive(Debug, PartialEq, Eq)]
pub enum Launch {
    Manual(Option<OsString>),
    Auto(PathBuf),
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Registration {
    Missing,
    Current,
    Other,
}

impl Registration {
    pub fn assess(existing: Option<&[u16]>, expected: Option<&[u16]>) -> Self {
        match existing {
            None => Self::Missing,
            Some(value) if Some(value) == expected => Self::Current,
            Some(_) => Self::Other,
        }
    }

    pub fn needs_change(self, enable: bool) -> Result<bool, &'static str> {
        match (enable, self) {
            (_, Self::Other) => Err("В автозапуске уже есть запись другой копии Remote-Ward. Измените её в настройках Windows."),
            (true, Self::Current) | (false, Self::Missing) => Ok(false),
            _ => Ok(true),
        }
    }
}

pub fn parse(mut args: impl Iterator<Item = OsString>) -> Result<Launch, &'static str> {
    let Some(first) = args.next() else {
        return Ok(Launch::Manual(None));
    };
    if first != STARTUP_FLAG {
        return Ok(Launch::Manual(Some(first)));
    }
    let dir = match (args.next(), args.next(), args.next()) {
        (Some(flag), Some(dir), None) if flag == CONFIG_DIR_FLAG => PathBuf::from(dir),
        _ => return Err("Неверные параметры автозапуска"),
    };
    if dir.is_absolute() {
        Ok(Launch::Auto(dir))
    } else {
        Err("Для автозапуска нужен абсолютный путь к настройкам")
    }
}

pub fn run_command(exe: &[u16], config_dir: &[u16]) -> Result<Vec<u16>, &'static str> {
    let mut command = Vec::new();
    quote_path(&mut command, exe)?;
    command.extend(format!(" {STARTUP_FLAG} {CONFIG_DIR_FLAG} ").encode_utf16());
    quote_path(&mut command, config_dir)?;
    if command.len() > MAX_RUN_COMMAND {
        return Err("Путь к Remote-Ward слишком длинный для автозапуска Windows. Переместите программу в папку с более коротким путём.");
    }
    command.push(0);
    Ok(command)
}

fn quote_path(command: &mut Vec<u16>, path: &[u16]) -> Result<(), &'static str> {
    const QUOTE: u16 = b'"' as u16;
    const SLASH: u16 = b'\\' as u16;
    if path.is_empty() || path.iter().any(|c| matches!(*c, 0 | QUOTE)) {
        return Err("Путь к приложению или настройкам не подходит для автозапуска");
    }
    command.push(QUOTE);
    command.extend_from_slice(path);
    command.extend(path.iter().rev().take_while(|c| **c == SLASH).copied());
    command.push(QUOTE);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::MAIN_SEPARATOR;

    #[test]
    fn startup_flags_do_not_replace_the_manual_address() {
        assert_eq!(
            parse(vec!["192.168.1.4:48001".into()].into_iter()),
            Ok(Launch::Manual(Some("192.168.1.4:48001".into())))
        );
        let root = if MAIN_SEPARATOR == '\\' {
            r"C:\Settings"
        } else {
            "/settings"
        };
        assert_eq!(
            parse(vec![STARTUP_FLAG.into(), CONFIG_DIR_FLAG.into(), root.into()].into_iter()),
            Ok(Launch::Auto(root.into()))
        );
        assert!(parse(
            vec![
                STARTUP_FLAG.into(),
                CONFIG_DIR_FLAG.into(),
                "relative".into()
            ]
            .into_iter()
        )
        .is_err());
        assert!(parse(vec![STARTUP_FLAG.into()].into_iter()).is_err());
    }

    #[test]
    fn run_command_quotes_spaces_unicode_and_a_trailing_separator() {
        let exe: Vec<_> = r"C:\Мои программы\Remote Ward\client-app.exe"
            .encode_utf16()
            .collect();
        let dir: Vec<_> = r"D:\".encode_utf16().collect();
        let cmd = run_command(&exe, &dir).unwrap();
        assert_eq!(cmd.last(), Some(&0));
        assert_eq!(
            String::from_utf16(&cmd[..cmd.len() - 1]).unwrap(),
            r#""C:\Мои программы\Remote Ward\client-app.exe" --autostart --config-dir "D:\\""#
        );
    }

    #[test]
    fn only_the_exact_owned_entry_can_be_removed_or_changed() {
        let ours = [1, 2, 3, 0];
        for arbitrary in [[1, 2, 4, 0], [3, 2, 1, 0]] {
            let state = Registration::assess(Some(&arbitrary), Some(&ours));
            assert_eq!(state, Registration::Other);
            assert!(state.needs_change(false).is_err());
            assert!(state.needs_change(true).is_err());
        }
        assert_eq!(
            Registration::assess(Some(&ours), Some(&ours)).needs_change(false),
            Ok(true)
        );
        assert_eq!(
            Registration::assess(None, Some(&ours)).needs_change(true),
            Ok(true)
        );
        assert_eq!(
            Registration::assess(None, Some(&ours)).needs_change(false),
            Ok(false)
        );
    }

    #[test]
    fn malformed_or_oversized_paths_cannot_be_registered() {
        assert!(run_command(&[0], &[55]).is_err());
        assert!(run_command(&[55], &[b'"' as u16]).is_err());
        assert!(run_command(&[55; 260], &[55]).is_err());
    }
}
