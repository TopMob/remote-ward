use host_server::transfer::{Handle, Phase, View};
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use windows::Win32::{System::Com::*, UI::Shell::*};

fn choose(folder: bool, receiving: bool) -> windows::core::Result<PathBuf> {
    // SAFETY: the picker owns its STA thread. Release COM objects and the shell string before uninitializing.
    unsafe {
        CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok()?;
        let result = (|| {
            let dialog: IFileOpenDialog =
                CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER)?;
            let mut options = dialog.GetOptions()?
                | FOS_FORCEFILESYSTEM
                | FOS_DONTADDTORECENT
                | FOS_NODEREFERENCELINKS;
            if folder {
                options |= FOS_PICKFOLDERS;
            }
            dialog.SetOptions(options)?;
            dialog.SetTitle(if receiving {
                windows::core::w!("Выберите папку для сохранения")
            } else {
                windows::core::w!("Выберите для отправки")
            })?;
            dialog.SetOkButtonLabel(if receiving {
                windows::core::w!("Принять")
            } else {
                windows::core::w!("Отправить")
            })?;
            dialog.Show(None)?;
            let value = dialog.GetResult()?.GetDisplayName(SIGDN_FILESYSPATH)?;
            let path = value.to_string();
            CoTaskMemFree(Some(value.0.cast()));
            Ok(PathBuf::from(path?))
        })();
        CoUninitialize();
        result
    }
}

fn pick(peer: &Handle, folder: bool, accept: Option<u64>) {
    if peer.dialog.swap(true, Ordering::AcqRel) {
        return;
    }
    let worker = peer.clone();
    if std::thread::Builder::new()
        .name("file-picker".into())
        .spawn(move || {
            if let Ok(path) = choose(folder, accept.is_some()) {
                match accept {
                    Some(id) => worker.accept(id, path),
                    None => worker.send(path),
                }
            }
            worker.dialog.store(false, Ordering::Release);
        })
        .is_err()
    {
        peer.dialog.store(false, Ordering::Release);
    }
}

fn size(n: u64) -> String {
    if n < 1024 {
        format!("{n} Б")
    } else if n < 1 << 20 {
        format!("{:.1} КиБ", n as f64 / 1024.)
    } else if n < 1 << 30 {
        format!("{:.1} МиБ", n as f64 / 1048576.)
    } else {
        format!("{:.2} ГиБ", n as f64 / 1073741824.)
    }
}

fn status(ui: &mut egui::Ui, v: &View) {
    use Phase::*;
    ui.label(match v.phase {
        Connecting => "Проверяем разрешение второго ПК…",
        Disabled => "Передача выключена на втором ПК.",
        Ready => "Выберите файл или папку либо перетащите сюда один объект.",
        Scanning => "Проверяем файлы…",
        Offering => "Ждём подтверждения получателя…",
        Waiting => "Входящая передача. Выберите папку для сохранения.",
        Sending if v.stalled => "Ждём свободной полосы для передачи.",
        Sending => "Отправка",
        Receiving => "Получение",
        Complete => "Передача завершена",
        Refused => "Получатель отказался",
        Cancelled => "Передача отменена",
        Timeout => "Время ожидания истекло",
        Collision => "Имя занято. Выберите другую папку при повторной отправке.",
        NoSpace => "Недостаточно места на диске",
        Failed => "Ошибка передачи. Проверьте имена, доступ и размер файлов.",
        Disconnected => "Соединение закрыто",
    });
    if !v.name.is_empty() {
        ui.add(egui::Label::new(&v.name).wrap());
        if v.directory {
            ui.label(format!("Папка · записей {}", v.entries));
        }
        if matches!(v.phase, Sending | Receiving) {
            ui.label(format!(
                "{} из {} · {}/с",
                size(v.done),
                size(v.total),
                size(v.speed)
            ));
            ui.add(
                egui::ProgressBar::new(v.done as f32 / v.total.max(1) as f32)
                    .desired_width(ui.available_width())
                    .show_percentage(),
            );
        } else {
            ui.label(size(v.total));
        }
    }
}

pub(super) fn draw(ui: &mut egui::Ui, peer: &Handle) {
    let v = peer.view();
    ui.strong("Файлы и папки");
    status(ui, &v);
    ui.horizontal_wrapped(|ui| {
        if peer.dialog.load(Ordering::Acquire) {
            ui.label("Открыт выбор пути…");
        } else if v.phase.available() {
            if ui.button("Отправить файл").clicked() {
                pick(peer, false, None);
            }
            if ui.button("Отправить папку").clicked() {
                pick(peer, true, None);
            }
        } else if v.phase == Phase::Waiting {
            if ui.button("Сохранить в…").clicked() {
                pick(peer, true, Some(v.id));
            }
            if ui.button("Отказать").clicked() {
                peer.cancel(v.id);
            }
        } else if matches!(
            v.phase,
            Phase::Scanning | Phase::Sending | Phase::Receiving | Phase::Offering
        ) && ui.button("Отменить").clicked()
        {
            peer.cancel(v.id);
        }
    });
}

#[test]
fn transfer_status_wraps_at_narrow_widths() {
    let ctx = egui::Context::default();
    super::LauncherUI::setup_theme(&ctx);
    for dpi in [1., 1.5, 2.] {
        ctx.set_pixels_per_point(dpi);
        for phase in [
            Phase::Waiting,
            Phase::Sending,
            Phase::Receiving,
            Phase::Collision,
            Phase::Failed,
        ] {
            let _ = ctx.run(Default::default(), |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    ui.scope(|ui| {
                        ui.set_width(170.);
                        status(
                            ui,
                            &View {
                                phase,
                                name: "Я".repeat(255),
                                done: 1 << 32,
                                total: 1 << 36,
                                speed: 1 << 20,
                                stalled: true,
                                ..Default::default()
                            },
                        );
                        assert!(
                            ui.min_rect().width() <= 171.,
                            "{phase:?} {dpi} {:?}",
                            ui.min_rect()
                        );
                    });
                });
            });
        }
    }
}
