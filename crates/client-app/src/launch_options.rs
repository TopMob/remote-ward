use std::ffi::OsString;
use std::path::PathBuf;

pub const STARTUP_FLAG: &str = "--autostart";
pub const CONFIG_DIR_FLAG: &str = "--config-dir";
pub const NO_ELEVATE_FLAG: &str = "--no-elevate";
const MAX_RUN_COMMAND: usize = 259;

#[derive(Debug, PartialEq, Eq)]
pub struct ParsedLaunch {
    pub launch: Launch,
    pub no_elevate: bool,
}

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

pub fn parse_with_options(
    mut args: impl Iterator<Item = OsString>,
) -> Result<ParsedLaunch, &'static str> {
    let first = args.next();
    let (no_elevate, first) = match first {
        Some(flag) if flag == NO_ELEVATE_FLAG => (true, args.next()),
        other => (false, other),
    };
    let launch = parse(first.into_iter().chain(args))?;
    Ok(ParsedLaunch { launch, no_elevate })
}

pub fn build_elevated_args(args: &[OsString]) -> Result<Vec<u16>, &'static str> {
    use std::os::windows::ffi::OsStrExt;
    let mut out = Vec::new();
    out.extend(NO_ELEVATE_FLAG.encode_utf16());
    for arg in args {
        let encoded: Vec<u16> = arg.as_os_str().encode_wide().collect();
        out.push(b' ' as u16);
        quote_arg(&mut out, &encoded)?;
    }
    out.push(0);
    Ok(out)
}

fn quote_arg(command: &mut Vec<u16>, arg: &[u16]) -> Result<(), &'static str> {
    const QUOTE: u16 = b'"' as u16;
    const SLASH: u16 = b'\\' as u16;
    const SPACE: u16 = b' ' as u16;
    const TAB: u16 = b'\t' as u16;
    if arg.contains(&0) {
        return Err("Аргумент запуска содержит недопустимый символ");
    }
    let needs_quotes = arg.is_empty() || arg.iter().any(|c| matches!(*c, SPACE | TAB | QUOTE));
    if !needs_quotes {
        command.extend_from_slice(arg);
        return Ok(());
    }
    command.push(QUOTE);
    let mut backslashes = 0usize;
    for &ch in arg {
        if ch == SLASH {
            backslashes += 1;
        } else if ch == QUOTE {
            command.extend(std::iter::repeat_n(SLASH, backslashes * 2 + 1));
            command.push(QUOTE);
            backslashes = 0;
        } else {
            command.extend(std::iter::repeat_n(SLASH, backslashes));
            command.push(ch);
            backslashes = 0;
        }
    }
    command.extend(std::iter::repeat_n(SLASH, backslashes * 2));
    command.push(QUOTE);
    Ok(())
}

pub fn parse(mut args: impl Iterator<Item = OsString>) -> Result<Launch, &'static str> {
    let Some(first) = args.next() else {
        return Ok(Launch::Manual(None));
    };
    if first != STARTUP_FLAG {
        if first.to_string_lossy().starts_with('-') {
            return Err("Неизвестный параметр запуска");
        }
        if args.next().is_some() {
            return Err("Лишние параметры запуска");
        }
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
        assert!(parse(vec!["--unknown".into()].into_iter()).is_err());
        assert!(parse(vec!["192.168.1.4:48001".into(), "extra".into()].into_iter()).is_err());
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

    #[test]
    fn no_elevate_flag_is_stripped_before_parsing_launch() {
        assert_eq!(
            parse_with_options(vec![NO_ELEVATE_FLAG.into()].into_iter()),
            Ok(ParsedLaunch {
                launch: Launch::Manual(None),
                no_elevate: true,
            })
        );
        assert_eq!(
            parse_with_options(
                vec![NO_ELEVATE_FLAG.into(), "192.168.1.4:48001".into()].into_iter()
            ),
            Ok(ParsedLaunch {
                launch: Launch::Manual(Some("192.168.1.4:48001".into())),
                no_elevate: true,
            })
        );
        let root = r"C:\Settings Dir";
        assert_eq!(
            parse_with_options(
                vec![
                    NO_ELEVATE_FLAG.into(),
                    STARTUP_FLAG.into(),
                    CONFIG_DIR_FLAG.into(),
                    root.into(),
                ]
                .into_iter()
            ),
            Ok(ParsedLaunch {
                launch: Launch::Auto(root.into()),
                no_elevate: true,
            })
        );
        assert_eq!(
            parse_with_options(vec!["192.168.1.4:48001".into()].into_iter()),
            Ok(ParsedLaunch {
                launch: Launch::Manual(Some("192.168.1.4:48001".into())),
                no_elevate: false,
            })
        );
        assert!(
            parse_with_options(vec![NO_ELEVATE_FLAG.into(), STARTUP_FLAG.into()].into_iter())
                .is_err()
        );
    }

    #[test]
    fn elevated_args_quote_spaces_unicode_trailing_slashes_and_quotes() {
        let raw = vec![
            OsString::from(STARTUP_FLAG),
            OsString::from(CONFIG_DIR_FLAG),
            OsString::from(r"D:\"),
            OsString::from(r"C:\Мои настройки\with space\"),
            OsString::from(r#"a\"b"#),
            OsString::from(""),
        ];
        let encoded = build_elevated_args(&raw).unwrap();
        assert_eq!(encoded.last(), Some(&0));
        assert_eq!(
            String::from_utf16(&encoded[..encoded.len() - 1]).unwrap(),
            r#"--no-elevate --autostart --config-dir D:\ "C:\Мои настройки\with space\\" "a\\\"b" """#
        );
    }
}
