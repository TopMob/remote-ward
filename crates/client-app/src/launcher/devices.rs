use super::theme;
use std::{
    fs::{File, OpenOptions},
    io::Read,
    os::windows::{ffi::OsStringExt, fs::OpenOptionsExt, process::CommandExt},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::mpsc::{self, Receiver, TryRecvError},
    time::{Duration, Instant},
};
use windows::{
    core::{w, HSTRING},
    Win32::{
        Foundation::*,
        System::{Com::*, SystemInformation::GetSystemDirectoryW, Threading::*},
        UI::{Shell::*, WindowsAndMessaging::SW_HIDE},
    },
};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Device {
    Display,
    Cable,
}

impl Device {
    fn name(self) -> &'static str {
        match self {
            Self::Display => "SudoVDA",
            Self::Cable => "VB-CABLE",
        }
    }
    fn script(self) -> (&'static str, &'static str) {
        match self {
            Self::Display => (
                "setup_sudovda.ps1",
                include_str!("../../../../scripts/setup_sudovda.ps1"),
            ),
            Self::Cable => (
                "setup_vbcable.ps1",
                include_str!("../../../../scripts/setup_vbcable.ps1"),
            ),
        }
    }
}

const FILES: &str =
    "Скрипты установки отсутствуют или изменены. Восстановите папку scripts из этой сборки.";
const FAILED: &str = "Не удалось выполнить скрипт. Проверьте разрешения PowerShell.";
type Outcome = Result<u32, &'static str>;

pub(super) fn system_dir() -> Result<PathBuf, &'static str> {
    let mut buffer = [0; 512];
    // SAFETY: Windows receives the exact length of the writable UTF-16 buffer.
    let n = unsafe { GetSystemDirectoryW(Some(&mut buffer)) } as usize;
    if n == 0 || n >= buffer.len() {
        return Err("Не найден системный каталог Windows");
    }
    Ok(std::ffi::OsString::from_wide(&buffer[..n]).into())
}

fn script_dir(exe: &Path) -> Option<PathBuf> {
    let dir = exe.parent()?;
    let package = dir.join("scripts");
    if package.is_dir() {
        return Some(package);
    }
    let target = dir
        .ancestors()
        .take(3)
        .find(|p| p.file_name().is_some_and(|s| s == "target"))?;
    Some(target.parent()?.join("scripts"))
}

fn verified(path: &Path, original: &str) -> Result<File, &'static str> {
    let mut file = OpenOptions::new()
        .read(true)
        .share_mode(1)
        .open(path)
        .map_err(|_| FILES)?;
    let mut bytes = String::new();
    (&mut file)
        .take(64 * 1024)
        .read_to_string(&mut bytes)
        .map_err(|_| FILES)?;
    if bytes.replace("\r\n", "\n") != original.replace("\r\n", "\n") {
        return Err(FILES);
    }
    Ok(file)
}

fn elevation_error(code: windows::core::HRESULT) -> &'static str {
    if code == ERROR_CANCELLED.to_hresult() {
        "Запрос прав администратора отменён"
    } else {
        "Windows не разрешила запустить установщик"
    }
}

fn install(shell: &Path, script: &Path, cwd: &Path) -> Outcome {
    let path = script.to_str().ok_or(FILES)?;
    let params = HSTRING::from(format!(
        r#"-NoProfile -NonInteractive -File "{path}" -Launcher -AutoInstall"#
    ));
    let exe = HSTRING::from(shell.as_os_str());
    let cwd = HSTRING::from(cwd.as_os_str());
    let mut info = SHELLEXECUTEINFOW {
        cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOCLOSEPROCESS | SEE_MASK_NOASYNC | SEE_MASK_FLAG_NO_UI,
        lpVerb: w!("runas"),
        lpFile: windows::core::PCWSTR(exe.as_ptr()),
        lpParameters: windows::core::PCWSTR(params.as_ptr()),
        lpDirectory: windows::core::PCWSTR(cwd.as_ptr()),
        nShow: SW_HIDE.0,
        ..Default::default()
    };
    // SAFETY: this dedicated thread owns its COM apartment. All strings outlive
    // the synchronous call and the returned process handle is closed once.
    unsafe {
        CoInitializeEx(None, COINIT_APARTMENTTHREADED)
            .ok()
            .map_err(|_| FAILED)?;
        let result = ShellExecuteExW(&mut info);
        CoUninitialize();
        result.map_err(|e| elevation_error(e.code()))?;
        let process = info.hProcess;
        if process.is_invalid() {
            return Err(FAILED);
        }
        let mut code = 0;
        let done = WaitForSingleObject(process, INFINITE) == WAIT_OBJECT_0
            && GetExitCodeProcess(process, &mut code).is_ok();
        let _ = CloseHandle(process);
        done.then_some(code).ok_or(FAILED)
    }
}

fn run(device: Device, elevated: bool) -> Outcome {
    let cwd = system_dir()?;
    let shell = cwd.join(r"WindowsPowerShell\v1.0\powershell.exe");
    let dir = script_dir(&std::env::current_exe().map_err(|_| FILES)?).ok_or(FILES)?;
    let (name, expected) = device.script();
    let script = dir.join(name);
    let _setup = verified(&script, expected)?;
    let _stage = verified(
        &dir.join("driver-stage.ps1"),
        include_str!("../../../../scripts/driver-stage.ps1"),
    )?;
    if elevated {
        return install(&shell, &script, &cwd);
    }
    let mut child = Command::new(shell)
        .current_dir(cwd)
        .args(["-NoProfile", "-NonInteractive", "-File"])
        .arg(script)
        .arg("-Launcher")
        .creation_flags(CREATE_NO_WINDOW.0)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|_| FAILED)?;
    let start = Instant::now();
    loop {
        if let Ok(Some(exit)) = child.try_wait() {
            return exit.code().map(|n| n as u32).ok_or(FAILED);
        }
        if start.elapsed() >= Duration::from_secs(25) {
            let _ = child.kill();
            let _ = child.wait();
            return Err("Windows не ответила за 25 секунд");
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn message(result: Outcome) -> &'static str {
    match result {
        Ok(0) => "Устройство активно",
        Ok(10) => "Не обнаружено",
        Ok(11) => "Не активно. Проверьте Диспетчер устройств или перезагрузите ПК.",
        Ok(12) => "Отклонены подпись, сертификат или контрольная сумма пакета",
        Ok(13) => "Не удалось загрузить пакет. Проверьте сеть.",
        Ok(14) => "Для распаковки SudoVDA нужен 7-Zip",
        Ok(15) => "Нужны права администратора",
        Ok(16) => "Ошибка Windows при проверке или установке устройства",
        Ok(_) => FAILED,
        Err(reason) => reason,
    }
}

struct Report {
    status: [Outcome; 2],
    note: Option<String>,
}

#[derive(Default)]
pub(crate) struct Devices {
    job: Option<Receiver<Report>>,
    confirm: Option<Device>,
    installing: bool,
    report: Option<Report>,
    error: bool,
}

impl Devices {
    pub(crate) fn installing(&self) -> bool {
        self.installing && self.job.is_some()
    }

    fn start(&mut self, device: Option<Device>) {
        self.confirm = None;
        self.installing = device.is_some();
        let (tx, rx) = mpsc::sync_channel(1);
        self.error = std::thread::Builder::new()
            .name("devices".into())
            .spawn(move || {
                let result = device.map(|d| (d, run(d, true)));
                let status = [Device::Display, Device::Cable].map(|d| run(d, false));
                let note = result.map(|(d, outcome)| {
                    let reason = match outcome {
                        Ok(0) => {
                            "Установщик завершил работу. Результат повторной проверки показан выше."
                        }
                        _ => message(outcome),
                    };
                    format!("{} · {reason}", d.name())
                });
                let _ = tx.send(Report { status, note });
            })
            .is_err();
        self.job = (!self.error).then_some(rx);
    }

    pub(crate) fn poll(&mut self) {
        if let Some(rx) = &self.job {
            match rx.try_recv() {
                Ok(report) => self.report = Some(report),
                Err(TryRecvError::Empty) => return,
                Err(_) => self.error = true,
            }
            self.job = None;
        }
    }

    pub(super) fn draw(&mut self, ui: &mut egui::Ui, allowed: bool) {
        theme::card(theme::CARD_PADDING).show(ui, |ui| self.controls(ui, allowed));
    }

    fn controls(&mut self, ui: &mut egui::Ui, allowed: bool) {
        ui.set_width(ui.available_width());
        ui.label(theme::section_title("Устройства этого ПК"));
        let busy = self.job.is_some();
        for (i, d) in [Device::Display, Device::Cable].into_iter().enumerate() {
            let result = self.report.as_ref().map(|r| r.status[i]);
            ui.horizontal_wrapped(|ui| {
                ui.strong(d.name());
                ui.label(result.map_or("Нет данных", message));
                if matches!(result, Some(Ok(10 | 11)))
                    && ui
                        .add_enabled(allowed && !busy, egui::Button::new("Установить…"))
                        .clicked()
                {
                    self.confirm = Some(d);
                }
            });
        }
        if self.error {
            ui.label(FAILED);
        }
        if busy {
            ui.spinner();
            ui.label(if self.installing {
                "Установка и повторная проверка…"
            } else {
                "Проверка устройств…"
            });
            ui.ctx().request_repaint_after(Duration::from_millis(200));
            return;
        }
        if let Some(note) = self.report.as_ref().and_then(|r| r.note.as_deref()) {
            ui.label(note);
        }
        if !allowed {
            self.confirm = None;
            ui.label(theme::dim(
                "Перед установкой остановите хост или службу и завершите подключение.",
            ));
        }
        if let Some(d) = self.confirm {
            ui.label(format!("Установить {} на этом ПК? Установщику нужны права администратора. Возможны загрузка пакета и перезагрузка. Остановите отдельный хост перед установкой.",d.name()));
            ui.horizontal_wrapped(|ui| {
                if ui.button("Подтвердить установку").clicked() {
                    self.start(Some(d));
                }
                if ui.button("Отмена").clicked() {
                    self.confirm = None;
                }
            });
        } else if ui.button("Проверить устройства").clicked() {
            self.start(None);
        }
    }
}

#[test]
fn driver_results_keep_cancellation_and_trust_failures_distinct() {
    assert!(elevation_error(ERROR_CANCELLED.to_hresult()).contains("отменён"));
    assert!(message(Ok(12)).contains("подпись"));
    assert!(message(Ok(13)).contains("загрузить"));
    assert_ne!(message(Ok(10)), message(Ok(0)));
    for d in [Device::Display, Device::Cable] {
        let (path, text) = d.script();
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../scripts");
        assert!(verified(&dir.join(path), text).is_ok());
        assert!(verified(&dir.join(path), "changed").is_err());
    }
}
