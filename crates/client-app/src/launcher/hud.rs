use super::*;
impl LauncherUI {
    pub(crate) fn draw_stream_notice(ctx: &egui::Context, notice: &str) -> LauncherAction {
        let mut action = LauncherAction::None;
        let painter = ctx.layer_painter(egui::LayerId::background());
        painter.rect_filled(ctx.screen_rect(), 0.0, Color32::from_black_alpha(140));
        egui::Area::new(egui::Id::new("stream_notice"))
            .anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO)
            .show(ctx, |ui| {
                ui.set_max_width((ctx.screen_rect().width() - 24.).clamp(120., 480.));
                theme::banner(theme::ACCENT).show(ui, |ui| {
                    ui.add(egui::Label::new(RichText::new(notice).size(16.0).strong()).wrap());
                    ui.add_space(8.0);
                    ui.horizontal_wrapped(|ui| {
                        if ui.button("Переподключиться").clicked() {
                            action = LauncherAction::Retry;
                        }
                        if ui.button("В лаунчер").clicked() {
                            action = LauncherAction::Disconnect;
                        }
                    });
                });
            });
        action
    }
}

use crate::audio_player::Sound;
use egui::{vec2, Align2, Button, FontId, Pos2, Rect, Ui};
use host_server::clipboard::{Progress, Status};
use std::collections::VecDeque;
use std::sync::atomic::Ordering::{Acquire, Relaxed, Release};
use std::time::Duration;

#[derive(Default, Clone)]
pub(crate) struct HostDetails {
    pub monitors: Vec<(u32, u32)>,
    pub cable: Option<String>,
    pub video_kbps: u32,
    pub fps: u32,
    pub updated: Option<Instant>,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Panel {
    Screen,
    Sound,
    Clipboard,
    Stats,
    Session,
}

#[derive(Default)]
pub(crate) struct Hud {
    panel: Option<Panel>,
    pub sound: Arc<Sound>,
    pub clipboard: Option<Arc<Progress>>,
    pub transfer: Option<host_server::transfer::Handle>,
    pub details: HostDetails,
    pub monitor: u32,
    pub gpu: bool,
    pub startup: Option<String>,
    pub recovery: Option<(&'static str, &'static str)>,
    last_probe: Option<Instant>,
    last_devices: Option<Instant>,
    last_sample: Option<Instant>,
    last_monitor_switch: Option<Instant>,
    video_stale: bool,
    history: VecDeque<(Instant, f32, u32)>,
    metrics: [String; 4],
    stats: [String; 6],
    level: f32,
    #[cfg(test)]
    buttons: Vec<Rect>,
}

impl Hud {
    pub(crate) fn open_files(&mut self) {
        self.panel = Some(Panel::Clipboard);
    }

    pub fn close_panel(&mut self) -> bool {
        self.sound.meter.store(false, Release);
        self.panel.take().is_some()
    }
    pub fn probe(&mut self) -> Option<bool> {
        if self
            .last_probe
            .is_some_and(|t| t.elapsed() < Duration::from_secs(2))
        {
            return None;
        }
        self.last_probe = Some(Instant::now());
        Some(self.panel == Some(Panel::Screen))
    }

    pub fn sample(&mut self, rtt: f32, fps: u32, decode: f64, mbps: f32, net: NetworkSample) {
        if self
            .last_sample
            .is_some_and(|at| at.elapsed() < Duration::from_millis(200))
        {
            return;
        }
        let now = Instant::now();
        self.last_sample = Some(now);
        let receiver_stale = net
            .received_at
            .is_some_and(|at| at.elapsed() >= Duration::from_secs(2));
        self.video_stale =
            self.recovery.is_some() || (fps == 0 && net.video_kbps == 0 && receiver_stale);
        let decode_missing = self.video_stale
            || (fps == 0 && net.decoded == 0 && !(decode.is_finite() && decode > 0.0));
        let (w, h) = net.dimensions;
        self.metrics = [
            format!("{fps} FPS"),
            format!("RTT {rtt:.1} мс"),
            format!("{w}×{h}"),
            if mbps < 1.0 {
                format!("{:.0} кбит/с", mbps * 1000.)
            } else {
                format!("{mbps:.1} Мбит/с")
            },
        ];
        self.history
            .retain(|(at, _, _)| now.duration_since(*at) < Duration::from_secs(30));
        if self
            .history
            .back()
            .is_none_or(|(at, _, _)| now.duration_since(*at) >= Duration::from_millis(950))
        {
            self.history.push_back((now, rtt, fps));
        }
        if self.panel == Some(Panel::Stats) {
            let path = if self.gpu { "D3D11" } else { "CPU" };
            let codec = match net.codec {
                Some(core_protocol::VideoCodec::HEVC) => "HEVC",
                Some(_) => "H.264",
                None => "—",
            };
            let display_net = if self.video_stale {
                NetworkSample {
                    render_us: 0,
                    ..net
                }
            } else {
                net
            };
            let decode_text = if decode_missing {
                "—".into()
            } else {
                format!("{decode:.2} мс")
            };
            self.stats = [
                format!("Принято UDP   видео {} кбит/с   ·   звук {} кбит/с   ·   аудиопакетов {}", net.video_kbps, net.audio_kbps, net.audio_packets),
                format!("Кадры   собрано {}   ·   декодировано {}   ·   показано {}   ·   вытеснено {}", net.assembled, net.decoded, net.presented, net.evicted),
                display_net.timings(),
                net.summary(),
                format!(
                    "{codec}  ·  {path}  ·  Декодирование {decode_text}  ·  Запрошено через NACK {}",
                    net.nacks
                ),
                if net.audio_packets == 0 {
                    "Аудиопакеты не поступали".into()
                } else {
                    format!("Наибольший интервал между аудиопакетами   {} мс", net.audio_gap_ms)
                },
            ];
        }
        let peak = self.sound.peak.swap(0, Relaxed);
        self.level = (peak as f32 / 32768.).max(self.level * 0.55);
    }

    pub fn draw(
        &mut self,
        ctx: &egui::Context,
        privacy: &PrivacyDisplayState,
        mic: &MicState,
        mouse: &mut bool,
    ) -> LauncherAction {
        let mut action = LauncherAction::None;
        let popup_was_open = ctx.memory(|m| m.any_popup_open());
        let screen = ctx.screen_rect();
        let width = (screen.width() - 48.).clamp(170., 654.);
        let cols = if width >= 600. {
            6
        } else if width >= 295. {
            3
        } else {
            2
        };
        self.sound
            .meter
            .store(self.panel == Some(Panel::Sound), Release);
        let enabled = self.sound.enabled.load(Acquire);
        let clip = self.clipboard.as_ref().map(|p| p.status());
        let (mic_label, mic_color) = match mic {
            MicState::On => ("Микр. вкл", theme::SUCCESS),
            MicState::Off => ("Микр. выкл", theme::TEXT_DIM),
            MicState::Switching => ("Микр. …", theme::WARNING),
            MicState::Waiting(_) => ("Микр. ждёт", theme::WARNING),
            MicState::Error(_) => ("Микр. сбой", theme::DANGER),
        };
        let buttons = [
            (
                "Экран",
                Some(Panel::Screen),
                if privacy.physical() {
                    theme::TEXT
                } else {
                    theme::WARNING
                },
            ),
            (
                if enabled {
                    "Звук вкл"
                } else {
                    "Звук выкл"
                },
                Some(Panel::Sound),
                if enabled {
                    theme::TEXT
                } else {
                    theme::TEXT_DIM
                },
            ),
            (mic_label, None, mic_color),
            (
                match self.transfer.as_ref().map(|t| t.view().phase) {
                    Some(host_server::transfer::Phase::Waiting) => "Файлы •",
                    Some(_) => "Файлы",
                    None => "Буфер",
                },
                Some(Panel::Clipboard),
                match clip {
                    Some(s) if s.busy() => theme::SUCCESS,
                    Some(Status::Failed | Status::Skipped) => theme::WARNING,
                    _ => theme::TEXT,
                },
            ),
            ("Статистика", Some(Panel::Stats), theme::TEXT),
            ("Сеанс", Some(Panel::Session), theme::TEXT),
        ];
        #[cfg(test)]
        self.buttons.clear();
        let draw_contents = |ui: &mut Ui| {
            ui.set_width(width);
            ui.set_max_height((screen.height() - 48.).max(100.));
            ui.spacing_mut().item_spacing = vec2(6., 6.);
            ui.spacing_mut().button_padding = vec2(4., 4.);
            let (row, _) = ui.allocate_exact_size(vec2(width, 34.), egui::Sense::hover());
            let y = row.center().y;
            let status_color = if self.recovery.is_some() {
                theme::DANGER
            } else if self.video_stale {
                theme::WARNING
            } else {
                theme::SUCCESS
            };
            ui.painter()
                .circle_filled(Pos2::new(row.left() + 5., y), 4., status_color);
            for (i, (x, space)) in [(17., 70.), (93., 105.), (209., 95.), (316., 123.)]
                .into_iter()
                .enumerate()
            {
                if x + space <= width - 100. {
                    let cell = Rect::from_min_size(
                        egui::pos2(row.left() + x, row.top()),
                        vec2(space, 34.),
                    );
                    ui.painter().with_clip_rect(cell).text(
                        cell.left_center(),
                        Align2::LEFT_CENTER,
                        &self.metrics[i],
                        FontId::monospace(13.),
                        if i == 0 {
                            status_color
                        } else {
                            theme::TEXT_DIM
                        },
                    );
                }
            }
            let hide = ui.put(
                Rect::from_min_size(row.right_top() - vec2(98., 0.), vec2(98., 34.)),
                Button::new(RichText::new("Скрыть · Esc").size(13.)).frame(false),
            );
            #[cfg(test)]
            self.buttons.push(hide.rect);
            if hide.clicked() {
                action = LauncherAction::HideHud;
            }
            let cell = (width - 6. * (cols - 1) as f32) / cols as f32;
            for row in buttons.chunks(cols) {
                ui.horizontal(|ui| {
                    for &(label, panel, color) in row {
                        let active = panel.is_some() && self.panel == panel;

                        let button = Button::new(RichText::new(label).size(13.).color(color))
                            .truncate()
                            .stroke(if active {
                                Stroke::new(1.0_f32, theme::ACCENT)
                            } else {
                                Stroke::NONE
                            });
                        let response = ui.add_sized([cell, 34.], button);
                        #[cfg(test)]
                        self.buttons.push(response.rect);
                        if response.clicked() {
                            if panel.is_none() {
                                if *mic != MicState::Switching {
                                    action = LauncherAction::ToggleMic;
                                }
                            } else {
                                self.close_panel();
                                if !active {
                                    self.panel = panel;
                                }
                            }
                        }
                        if panel.is_none() {
                            response.on_hover_text(
                                "Включить или выключить микрофон. Выбор устройства в меню «Звук».",
                            );
                        }
                    }
                });
            }
            if let Some(panel) = self.panel {
                ui.separator();
                let notices = matches!(mic, MicState::Error(_) | MicState::Waiting(_)) as u8
                    + matches!(privacy, PrivacyDisplayState::Error(..)) as u8;
                let available =
                    (screen.bottom() - ui.cursor().top() - 30. - f32::from(notices) * 26.).max(56.);
                egui::ScrollArea::vertical()
                    .id_salt(("hud-panel", panel as u8))
                    .max_height(available)
                    .auto_shrink([false, true])
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.spacing_mut().item_spacing = vec2(8., 8.);
                        ui.spacing_mut().button_padding = vec2(10., 6.);
                        match panel {
                            Panel::Screen => self.screen(ui, privacy, &mut action),
                            Panel::Sound => self.audio(ui, enabled, mic, &mut action),
                            Panel::Clipboard => self.clip(ui, clip),
                            Panel::Stats => self.diagnostics(ui),
                            Panel::Session => {
                                ui.checkbox(mouse, "Игровая мышь (Raw Input)")
                                    .on_hover_text(
                                    "Применится после закрытия меню. Для рабочего стола отключите.",
                                );
                                ui.horizontal_wrapped(|ui| {
                                    if ui.button("Переподключиться").clicked() {
                                        action = LauncherAction::Retry;
                                    }
                                    if ui
                                        .add(Button::new(
                                            RichText::new("Отключиться").color(theme::DANGER),
                                        ))
                                        .clicked()
                                    {
                                        action = LauncherAction::Disconnect;
                                    }
                                });
                            }
                        }
                    });
            }
            if let MicState::Error(msg) | MicState::Waiting(msg) = mic {
                ui.add(
                    egui::Label::new(RichText::new(msg).color(theme::WARNING).size(13.)).truncate(),
                )
                .on_hover_text(msg);
            }
            if let PrivacyDisplayState::Error(msg, _) = privacy {
                ui.add(
                    egui::Label::new(RichText::new(msg).color(theme::WARNING).size(13.)).truncate(),
                )
                .on_hover_text(msg);
            }
        };
        let area = egui::Area::new(egui::Id::new("in_stream_hud"))
            .fixed_pos([12., 12.])
            .movable(false)
            .constrain(false)
            .show(ctx, |ui| {
                ui.set_width(width + 24.);
                ui.set_max_height((screen.height() - 24.).max(124.));
                egui::Frame::none()
                    .fill(theme::with_alpha(theme::BG, 245))
                    .rounding(theme::rounding(14.))
                    .inner_margin(12.)
                    .show(ui, draw_contents);
            });
        if area.response.clicked_elsewhere()
            && !popup_was_open
            && !ctx.memory(|m| m.any_popup_open())
        {
            self.close_panel();
        }
        action
    }

    fn screen(&mut self, ui: &mut Ui, privacy: &PrivacyDisplayState, action: &mut LauncherAction) {
        let physical = privacy.physical();
        let can_switch = self
            .last_monitor_switch
            .is_none_or(|t| t.elapsed() >= Duration::from_millis(500));
        if physical {
            ui.add_enabled_ui(can_switch, |ui| {
                ui.horizontal_wrapped(|ui| {
                    for (i, (w, h)) in self.details.monitors.iter().enumerate() {
                        if ui
                            .selectable_label(
                                i as u32 == self.monitor,
                                format!("Экран {}  ·  {w}×{h}", i + 1),
                            )
                            .clicked()
                        {
                            self.last_monitor_switch = Some(Instant::now());
                            *action = LauncherAction::SelectMonitor(i as u32);
                        }
                    }
                    if self.details.monitors.is_empty() && ui.button("Следующий монитор").clicked()
                    {
                        self.last_monitor_switch = Some(Instant::now());
                        *action = LauncherAction::SwitchMonitor;
                    }
                });
            });
        }
        let title = if matches!(privacy, PrivacyDisplayState::Switching) {
            "Переключение…"
        } else if physical {
            "Погасить мониторы хоста"
        } else {
            "Восстановить мониторы хоста"
        };
        if ui
            .add_enabled(
                !matches!(privacy, PrivacyDisplayState::Switching),
                Button::new(title),
            )
            .clicked()
        {
            *action = LauncherAction::TogglePrivacyDisplay;
        }
        ui.label(theme::dim(if physical {
            "При отключении физических экранов сеанс перейдёт на виртуальный монитор."
        } else if matches!(
            privacy,
            PrivacyDisplayState::Error(_, None) | PrivacyDisplayState::Switching
        ) {
            "Ожидаем подтверждения хоста."
        } else {
            "Активен виртуальный экран. Физические мониторы хоста отключены."
        }));
    }

    fn audio(&mut self, ui: &mut Ui, enabled: bool, mic: &MicState, action: &mut LauncherAction) {
        let sound = &self.sound;
        if self
            .last_devices
            .is_none_or(|at| at.elapsed() > Duration::from_secs(3))
            && !sound.refreshing.swap(true, Acquire)
        {
            self.last_devices = Some(Instant::now());
            let state = sound.clone();
            if std::thread::Builder::new()
                .name("hud-devices".into())
                .spawn(move || {
                    if let Ok(devices) = host_server::audio_capture::Devices::enumerate() {
                        *state.devices.lock() = devices;
                    }
                    state.refreshing.store(false, Release);
                })
                .is_err()
            {
                sound.refreshing.store(false, Release);
            }
        }
        audio_row(ui, |ui| {
            if ui
                .button(if enabled {
                    "Выключить звук"
                } else {
                    "Включить звук"
                })
                .clicked()
            {
                *action = LauncherAction::ToggleSound;
            }
            let mut volume = sound.volume.load(Relaxed);
            if ui
                .add(egui::Slider::new(&mut volume, 0..=100).suffix(" %"))
                .changed()
            {
                sound.volume.store(volume, Relaxed);
            }
            ui.label(theme::dim("Стерео · 48 кГц"));
        });
        if !sound.confirmed.load(Acquire) {
            ui.colored_label(theme::WARNING, "Нет подтверждения хоста");
        } else if enabled && !sound.ready.load(Acquire) {
            ui.colored_label(theme::WARNING, "Ожидание устройства вывода");
        }
        let (outputs, inputs) = {
            let devices = sound.devices.lock();
            (devices.outputs.clone(), devices.inputs.clone())
        };
        device_menu(ui, "Выход", &outputs, &sound.output);
        ui.separator();
        let on = matches!(mic, MicState::On | MicState::Waiting(_));
        audio_row(ui, |ui| {
            ui.label("Микрофон · моно · 48 кГц");
            ui.add(
                egui::ProgressBar::new(if on { self.level.sqrt() } else { 0. })
                    .desired_width(125.)
                    .desired_height(8.)
                    .fill(theme::SUCCESS),
            );
        });
        ui.add_enabled_ui(!on && *mic != MicState::Switching, |ui| {
            device_menu(ui, "Вход", &inputs, &sound.input)
        });
        if on {
            ui.label(theme::dim("Выключите микрофон для смены входа."));
        }
        if let Some(name) = &self.details.cable {
            ui.label(theme::dim(format!("Кабель хоста · {name}")));
        }
    }

    fn clip(&self, ui: &mut Ui, clip: Option<Status>) {
        if let Some(peer) = &self.transfer {
            super::files::draw(ui, peer);
            ui.separator();
            ui.strong("Буфер обмена");
        }
        let Some(progress) = &self.clipboard else {
            ui.label("Общий буфер выключен в настройках клиента.");
            return;
        };
        let state = clip.unwrap_or_default();
        let label = match state {
            Status::Waiting => "Ожидаем разрешения на втором ПК. Проверьте настройки и версии.",
            Status::Ready => "Готов к обмену",
            Status::Preparing => "Подготовка и сжатие",
            Status::Sending(_) => "Отправка на хост",
            Status::Receiving(_) => "Получение с хоста",
            Status::Complete => "Буфер синхронизирован. Можно вставлять.",
            Status::Cancelled => "Передача отменена",
            Status::Failed => "Передача не завершена. Скопируйте ещё раз.",
            Status::Skipped => "Копия пропущена. Проверьте формат, размер и разрешение на файлы.",
        };
        ui.label(label);
        if let Status::Sending(p) | Status::Receiving(p) = state {
            ui.add(egui::ProgressBar::new(p as f32 / 100.).show_percentage());
        }
        if state.busy() && ui.button("Отменить передачу").clicked() {
            progress.cancel();
        }
        ui.label(theme::dim(if progress.files.load(Acquire) {
            "Текст, изображения и файлы · до 20 МиБ при передаче"
        } else {
            "Текст и изображения · для файлов нужно разрешение на обоих ПК"
        }));
        let (sent, received, suppressed) = progress.counts();
        ui.separator();
        ui.label(theme::dim("За сеанс на этом устройстве"));
        for (label, count) in [
            ("Отправлено", sent),
            ("Записано в буфер", received),
            ("Повторов пропущено", suppressed),
        ] {
            ui.horizontal(|ui| {
                ui.label(label);
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.monospace(count.to_string());
                });
            });
        }
    }

    fn diagnostics(&self, ui: &mut Ui) {
        if let Some((reason, action)) = self.recovery {
            ui.add(
                egui::Label::new(
                    RichText::new("Последнее восстановление видео").color(theme::ACCENT_TEXT),
                )
                .wrap(),
            );
            ui.add(egui::Label::new(format!("{reason}. {action}")).wrap());
        }
        if self
            .details
            .updated
            .is_some_and(|t| t.elapsed() < Duration::from_secs(5))
        {
            ui.label(
                RichText::new(format!(
                    "Цель хоста   {} FPS   ·   {:.1} Мбит/с видео",
                    self.details.fps,
                    self.details.video_kbps as f32 / 1000.
                ))
                .color(theme::ACCENT_TEXT),
            );
        }
        if let Some(timing) = &self.startup {
            ui.label(theme::dim(timing));
        }
        for row in &self.stats {
            ui.label(RichText::new(row).size(14.));
        }
        if self.sound.enabled.load(Acquire) {
            ui.label(theme::dim(format!(
                "Звук   {} мс в очереди   ·   PLC {} кадров   ·   Опустошений {}",
                self.sound.queue_ms.load(Relaxed),
                self.sound.concealed.load(Relaxed),
                self.sound.underruns.load(Relaxed)
            )));
            ui.label(theme::dim(format!(
                "Звук   отброшено {}   ·   ошибок Opus {}   ·   разрывов свыше 30 мс {}",
                self.sound.dropped.load(Relaxed),
                self.sound.decode_errors.load(Relaxed),
                self.sound.discontinuities.load(Relaxed)
            )));
        }
        ui.separator();
        ui.horizontal(|ui| {
            ui.colored_label(theme::SUCCESS, "FPS");
            ui.colored_label(theme::INFO, "RTT, мс");
            ui.label(theme::dim("30 с"));
        });
        let (rect, _) =
            ui.allocate_exact_size(vec2(ui.available_width(), 72.), egui::Sense::hover());
        let painter = ui.painter_at(rect);
        painter.rect_filled(rect, 6., theme::INPUT_BG);
        let graph = rect.shrink(5.);
        let (fps_max, rtt_max) = graph_scales(&self.history);
        for n in 1..=3 {
            let y = graph.bottom() - graph.height() * n as f32 / 3.;
            painter.hline(graph.x_range(), y, Stroke::new(1.0_f32, theme::SURFACE_HI));
        }
        if let Some((now, _, _)) = self.history.back() {
            let mut prev = None;
            for &(at, rtt, fps) in &self.history {
                let x = graph.right() - now.duration_since(at).as_secs_f32() / 30. * graph.width();
                let r = egui::pos2(
                    x,
                    graph.bottom() - (rtt / rtt_max).clamp(0.0, 1.0) * graph.height(),
                );
                let f = egui::pos2(
                    x,
                    graph.bottom() - (fps as f32 / fps_max).clamp(0.0, 1.0) * graph.height(),
                );
                if let Some((last, a, b)) = prev {
                    if at.duration_since(last) < Duration::from_secs(2) {
                        painter.line_segment([a, r], Stroke::new(1.7_f32, theme::INFO));
                        painter.line_segment([b, f], Stroke::new(1.7_f32, theme::SUCCESS));
                    }
                }
                prev = Some((at, r, f));
            }
        }
        painter.text(
            graph.left_top(),
            Align2::LEFT_TOP,
            format!("{fps_max:.0} FPS"),
            FontId::monospace(11.),
            theme::SUCCESS,
        );
        painter.text(
            graph.right_top(),
            Align2::RIGHT_TOP,
            format!("{rtt_max:.0} мс"),
            FontId::monospace(11.),
            theme::INFO,
        );
    }
}

fn graph_scales(history: &VecDeque<(Instant, f32, u32)>) -> (f32, f32) {
    let fps_max = history
        .iter()
        .map(|(_, _, f)| *f as f32)
        .fold(60.0_f32, f32::max);
    let rtt_max = history
        .iter()
        .map(|(_, r, _)| if r.is_finite() { *r } else { 0.0 })
        .fold(50.0_f32, f32::max);
    (fps_max, rtt_max)
}

fn audio_row(ui: &mut Ui, contents: impl FnOnce(&mut Ui)) {
    if ui.available_width() < 360. {
        ui.vertical(contents);
    } else {
        ui.horizontal_wrapped(contents);
    }
}

fn device_menu(
    ui: &mut Ui,
    label: &str,
    devices: &[(String, String)],
    state: &parking_lot::Mutex<Option<String>>,
) {
    let original = state.lock().clone();
    let mut choice = original.clone();
    let default = "По умолчанию Windows";
    let name = choice.as_ref().map_or(default, |id| {
        devices
            .iter()
            .find(|(key, _)| key == id)
            .map_or("Не подключено", |(_, s)| s.as_str())
    });
    audio_row(ui, |ui| {
        ui.add_sized([48., 32.], egui::Label::new(theme::dim(label)));
        egui::ComboBox::from_id_salt(label)
            .width(ui.available_size_before_wrap().x)
            .truncate()
            .selected_text(name)
            .show_ui(ui, |ui| {
                ui.selectable_value(&mut choice, None, default);
                for (id, name) in devices {
                    ui.selectable_value(&mut choice, Some(id.clone()), name);
                }
            });
    });
    if choice != original {
        *state.lock() = choice;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::{Context, Event, RawInput};
    fn frame(
        ctx: &Context,
        hud: &mut Hud,
        width: f32,
        dpi: f32,
        full: bool,
        events: Vec<Event>,
    ) -> LauncherAction {
        let bounds = Rect::from_min_size(Pos2::ZERO, vec2(width, 420.));
        let mut input = RawInput {
            screen_rect: Some(bounds),
            events,
            ..Default::default()
        };
        input
            .viewports
            .get_mut(&egui::ViewportId::ROOT)
            .unwrap()
            .native_pixels_per_point = Some(dpi);
        let mut action = LauncherAction::None;
        let (rtt, fps, decode, rate, mic, privacy) = if full {
            (
                100.1,
                120,
                12.34,
                100.,
                MicState::Waiting(
                    "Ожидаем восстановления виртуального аудиовхода хоста. ".repeat(5),
                ),
                PrivacyDisplayState::Error("Ошибка переключения мониторов. ".repeat(5), Some(true)),
            )
        } else {
            (9.9, 9, 0.01, 9.9, MicState::Off, PrivacyDisplayState::Off)
        };
        hud.last_sample = None;
        hud.recovery = full.then_some((
            "Декодирование продолжается, но вывод кадров на экран остановился",
            "Перезапуск рендера и запрос нового ключевого кадра",
        ));
        hud.sample(
            rtt,
            fps,
            decode,
            rate,
            NetworkSample {
                video_kbps: if full { 100_123 } else { 0 },
                audio_kbps: if full { 256 } else { 0 },
                assembled: if full { 144 } else { 0 },
                decoded: if full { 140 } else { 0 },
                presented: if full { 110 } else { 0 },
                dimensions: if full { (7680, 4320) } else { (800, 600) },
                ..Default::default()
            },
        );
        let output = ctx.run(input, |ctx| {
            action = hud.draw(ctx, &privacy, &mic, &mut false);
        });
        assert!((output.pixels_per_point - dpi).abs() < 0.01);
        assert_eq!(hud.buttons.len(), 7);
        for (i, rect) in hud.buttons.iter().enumerate() {
            assert!(bounds.contains_rect(*rect), "{width} {dpi} {rect:?}");
            assert!(hud.buttons[..i]
                .iter()
                .all(|other| !rect.intersects(*other)));
        }
        action
    }

    #[test]
    fn statistics_distinguish_audio_only_partial_and_low_rate_video() {
        let mut hud = Hud {
            panel: Some(Panel::Stats),
            ..Default::default()
        };
        for (video_kbps, mbps, assembled) in [(0, 0., 0), (2000, 0., 0), (100, 0.025, 1)] {
            hud.last_sample = None;
            hud.sample(
                2.,
                0,
                0.,
                mbps,
                NetworkSample {
                    video_kbps,
                    audio_kbps: 190,
                    assembled,
                    ..Default::default()
                },
            );
            assert!(hud.stats[0].contains("звук 190"));
            assert!(hud.stats[0].contains(&format!("видео {video_kbps} ")));
            assert!(hud.stats[1].contains(&format!("собрано {assembled} ")));
            assert_eq!(hud.stats[3].contains("нет видеоданных"), video_kbps == 0);
        }
        assert_eq!(hud.metrics[3], "25 кбит/с");
    }

    #[test]
    fn recovery_notice_wraps_and_keeps_keyboard_focus() {
        let ctx = Context::default();
        LauncherUI::setup_theme(&ctx);
        for (width, scale) in [(320., 2.), (400., 1.5), (910., 1.)] {
            let screen = Rect::from_min_size(Pos2::ZERO, vec2(width, 420.));
            let draw = |events| {
                let mut input = RawInput {
                    screen_rect: Some(screen),
                    events,
                    ..Default::default()
                };
                input
                    .viewports
                    .get_mut(&egui::ViewportId::ROOT)
                    .unwrap()
                    .native_pixels_per_point = Some(scale);
                let _ = ctx.run(input, |ctx| {
                    let action = LauncherUI::draw_stream_notice(ctx,
                        "Декодирование продолжается, но вывод кадров на экран остановился.\nПерезапуск рендера и запрос нового ключевого кадра");
                    assert!(matches!(action, LauncherAction::None));
                });
            };
            draw(vec![]);
            draw(vec![Event::Key {
                key: egui::Key::Tab,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: Default::default(),
            }]);
            draw(vec![]);
            let rect = ctx
                .memory(|m| m.area_rect(egui::Id::new("stream_notice")))
                .unwrap();
            assert!(screen.contains_rect(rect), "{width} {scale} {rect:?}");
            assert!(ctx.memory(|m| m.focused().is_some()));
        }
    }

    #[test]
    fn hud_positions_stay_fixed_at_different_scales_and_widths() {
        let ctx = Context::default();
        LauncherUI::setup_theme(&ctx);
        for (width, dpi) in [
            (1920., 1.),
            (1024., 1.),
            (910., 1.5),
            (640., 1.5),
            (400., 2.),
            (320., 2.),
        ] {
            let mut hud = Hud {
                last_devices: Some(Instant::now()),
                clipboard: Some(Arc::new(Progress::default())),
                ..Default::default()
            };
            for _ in 0..2 {
                frame(&ctx, &mut hud, width, dpi, false, vec![]);
            }
            let baseline = hud.buttons.clone();
            hud.sound.enabled.store(true, Release);
            for panel in [
                None,
                Some(Panel::Stats),
                Some(Panel::Screen),
                Some(Panel::Sound),
                Some(Panel::Clipboard),
                Some(Panel::Session),
            ] {
                hud.panel = panel;
                frame(&ctx, &mut hud, width, dpi, true, vec![]);
                assert_eq!(baseline, hud.buttons, "{width}, {dpi}, {panel:?}");
                let rect = ctx
                    .memory(|m| m.area_rect(egui::Id::new("in_stream_hud")))
                    .unwrap();
                assert!(
                    rect.right() <= width && rect.bottom() <= 420.,
                    "{width}, {dpi}, {panel:?} {rect:?}"
                );
                if panel == Some(Panel::Stats) && width >= 910. {
                    assert!(rect.height() > 275., "{rect:?}");
                }
            }
        }
    }

    #[test]
    fn sound_and_clipboard_panel_heights_track_controls_on_tall_displays() {
        for (width, height, dpi) in [
            (1920., 1080., 1.),
            (2560., 1440., 1.),
            (1280., 720., 1.5),
            (960., 540., 2.),
        ] {
            let ctx = Context::default();
            LauncherUI::setup_theme(&ctx);
            let mut hud = Hud {
                panel: Some(Panel::Sound),
                last_devices: Some(Instant::now()),
                clipboard: Some(Arc::new(Progress::default())),
                ..Default::default()
            };
            hud.sound.confirmed.store(true, Release);
            hud.sound.ready.store(true, Release);
            hud.sound.enabled.store(true, Release);
            hud.details.cable = Some("CABLE Input (VB-Audio Virtual Cable)".into());
            for (panel, heights) in [
                (Panel::Sound, 240.0..=355.0),
                (Panel::Clipboard, 180.0..=360.0),
            ] {
                hud.panel = Some(panel);
                for _ in 0..4 {
                    let mut input = RawInput {
                        screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(width, height))),
                        ..Default::default()
                    };
                    input
                        .viewports
                        .get_mut(&egui::ViewportId::ROOT)
                        .unwrap()
                        .native_pixels_per_point = Some(dpi);
                    let _ = ctx.run(input, |ctx| {
                        hud.draw(ctx, &PrivacyDisplayState::Off, &MicState::On, &mut false);
                    });
                }
                let rect = ctx
                    .memory(|m| m.area_rect(egui::Id::new("in_stream_hud")))
                    .unwrap();
                assert!(
                    rect.width() <= 679. && heights.contains(&rect.height()),
                    "{panel:?} {width} {height} {dpi} {rect:?}"
                );
            }
        }
    }

    #[test]
    fn hud_actions_stay_local_and_privacy_errors_preserve_state() {
        let ctx = Context::default();
        LauncherUI::setup_theme(&ctx);
        let mut hud = Hud::default();
        for _ in 0..3 {
            frame(&ctx, &mut hud, 910., 1., false, vec![]);
        }
        let tab = Event::Key {
            key: egui::Key::Tab,
            physical_key: Some(egui::Key::Tab),
            pressed: true,
            repeat: false,
            modifiers: Default::default(),
        };
        frame(&ctx, &mut hud, 910., 1., false, vec![tab]);
        frame(&ctx, &mut hud, 910., 1., false, vec![]);
        assert!(ctx.memory(|m| m.focused().is_some()));
        let click = |hud: &mut Hud, i: usize| {
            let pos = hud.buttons[i].center();
            let button = |pressed| Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed,
                modifiers: Default::default(),
            };
            frame(
                &ctx,
                hud,
                910.,
                1.,
                false,
                vec![Event::PointerMoved(pos), button(true)],
            );
            frame(&ctx, hud, 910., 1., false, vec![button(false)])
        };
        assert!(matches!(click(&mut hud, 5), LauncherAction::None));
        assert_eq!(hud.panel, Some(Panel::Stats));
        assert!(hud.close_panel());
        assert!(!hud.close_panel());
        assert!(matches!(click(&mut hud, 3), LauncherAction::ToggleMic));
        assert!(matches!(click(&mut hud, 0), LauncherAction::HideHud));
        assert!(!PrivacyDisplayState::from_ack(true, Some("ошибка".into())).physical());
        assert!(PrivacyDisplayState::from_ack(false, Some("ошибка".into())).physical());
        assert!(!PrivacyDisplayState::Error(String::new(), None).physical());
    }

    #[test]
    fn close_panel_preserves_probe_throttle_and_stats_history() {
        let mut hud = Hud {
            panel: Some(Panel::Screen),
            ..Default::default()
        };
        assert_eq!(hud.probe(), Some(true));
        assert_eq!(hud.probe(), None);
        hud.sample(12.5, 60, 4.0, 15.0, NetworkSample::default());
        assert_eq!(hud.history.len(), 1);
        assert!(hud.close_panel());
        assert_eq!(hud.probe(), None);
        assert_eq!(hud.history.len(), 1);

        let mut stale_hud = Hud {
            panel: Some(Panel::Stats),
            recovery: Some(("Нет кадров", "Запрос ключевого кадра")),
            ..Default::default()
        };
        stale_hud.sample(
            180.0,
            0,
            19.5,
            0.0,
            NetworkSample {
                received_at: Some(Instant::now() - Duration::from_secs(3)),
                render_us: 9000,
                dimensions: (1920, 1080),
                ..Default::default()
            },
        );
        assert!(stale_hud.video_stale);
        assert!(stale_hud.stats[2].contains("Отрисовка —"));
        assert!(stale_hud.stats[4].contains("Декодирование —"));
        assert_eq!(graph_scales(&stale_hud.history), (60.0, 180.0));
    }

    #[test]
    fn sound_combobox_selection_outside_hud_rect_keeps_panel_open() {
        let ctx = Context::default();
        LauncherUI::setup_theme(&ctx);
        let mut hud = Hud {
            panel: Some(Panel::Sound),
            last_devices: Some(Instant::now()),
            ..Default::default()
        };
        hud.sound.devices.lock().outputs = vec![("dev1".into(), "Наушники Studio".into())];
        frame(&ctx, &mut hud, 910., 1., false, vec![]);
        let popup_id = egui::Id::new("Выход").with("popup");
        ctx.memory_mut(|m| m.open_popup(popup_id));
        let click = |pos: Pos2, pressed: bool| Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: Default::default(),
        };
        let outside = egui::pos2(850., 380.);
        frame(
            &ctx,
            &mut hud,
            910.,
            1.,
            false,
            vec![Event::PointerMoved(outside), click(outside, true)],
        );
        frame(&ctx, &mut hud, 910., 1., false, vec![click(outside, false)]);
        assert_eq!(hud.panel, Some(Panel::Sound));
        ctx.memory_mut(|m| m.close_popup());
        frame(
            &ctx,
            &mut hud,
            910.,
            1.,
            false,
            vec![Event::PointerMoved(outside), click(outside, true)],
        );
        frame(&ctx, &mut hud, 910., 1., false, vec![click(outside, false)]);
        assert_eq!(hud.panel, None);
    }

    #[test]
    fn static_desktop_is_not_stale_and_preserves_last_metrics() {
        let mut hud = Hud {
            panel: Some(Panel::Stats),
            ..Default::default()
        };
        let static_net = NetworkSample {
            received_at: Some(Instant::now()),
            render_us: 9000,
            dimensions: (1920, 1080),
            codec: Some(core_protocol::VideoCodec::HEVC),
            ..Default::default()
        };
        hud.sample(11.0, 0, 4.25, 0.0, static_net);
        assert!(!hud.video_stale);
        assert!(hud.stats[2].contains("Отрисовка 9.00 мс"));
        assert!(hud.stats[4].contains("Декодирование 4.25 мс"));
        assert!(hud.stats[3].contains("нет видеоданных"));

        hud.last_sample = None;
        hud.sample(
            11.0,
            0,
            0.0,
            0.0,
            NetworkSample {
                render_us: 0,
                ..static_net
            },
        );
        assert!(!hud.video_stale);
        assert!(hud.stats[2].contains("Отрисовка —"));
        assert!(hud.stats[4].contains("Декодирование —"));

        hud.last_sample = None;
        hud.sample(
            11.0,
            0,
            4.25,
            0.0,
            NetworkSample {
                received_at: Some(Instant::now() - Duration::from_secs(3)),
                ..static_net
            },
        );
        assert!(hud.video_stale);
        assert!(hud.stats[2].contains("Отрисовка —"));
        assert!(hud.stats[4].contains("Декодирование —"));

        hud.last_sample = None;
        hud.recovery = Some((
            "Потеря видеопотока при активном соединении",
            "Перезапуск декодера и запрос нового ключевого кадра",
        ));
        hud.sample(
            11.0,
            30,
            4.25,
            5.0,
            NetworkSample {
                video_kbps: 5000,
                assembled: 30,
                decoded: 30,
                presented: 30,
                ..static_net
            },
        );
        assert!(hud.video_stale);
        assert!(hud.stats[2].contains("Отрисовка —"));
        assert!(hud.stats[4].contains("Декодирование —"));
    }

    #[test]
    fn static_and_stalled_states_fit_narrow_widths_with_russian_labels() {
        let ctx = Context::default();
        LauncherUI::setup_theme(&ctx);
        for (width, dpi) in [(320., 2.), (360., 1.5), (480., 1.25)] {
            let bounds = Rect::from_min_size(Pos2::ZERO, vec2(width, 420.));
            let mut hud = Hud {
                panel: Some(Panel::Stats),
                last_devices: Some(Instant::now()),
                ..Default::default()
            };
            let run = |hud: &mut Hud,
                       recovery: Option<(&'static str, &'static str)>,
                       net: NetworkSample,
                       mic: &MicState,
                       privacy: &PrivacyDisplayState| {
                hud.last_sample = None;
                hud.recovery = recovery;
                hud.sample(24.5, 0, 4.25, 0.0, net);
                let mut input = RawInput {
                    screen_rect: Some(bounds),
                    ..Default::default()
                };
                input
                    .viewports
                    .get_mut(&egui::ViewportId::ROOT)
                    .unwrap()
                    .native_pixels_per_point = Some(dpi);
                let output = ctx.run(input, |ctx| {
                    let action = hud.draw(ctx, privacy, mic, &mut false);
                    assert!(matches!(action, LauncherAction::None));
                });
                assert!((output.pixels_per_point - dpi).abs() < 0.01);
                assert_eq!(hud.buttons.len(), 7);
                for (i, rect) in hud.buttons.iter().enumerate() {
                    assert!(bounds.contains_rect(*rect), "{width} {dpi} {rect:?}");
                    assert!(hud.buttons[..i]
                        .iter()
                        .all(|other| !rect.intersects(*other)));
                }
                let rect = ctx
                    .memory(|m| m.area_rect(egui::Id::new("in_stream_hud")))
                    .unwrap();
                assert!(
                    rect.right() <= width && rect.bottom() <= 420.,
                    "{width} {dpi} {rect:?}"
                );
            };
            let base_net = NetworkSample {
                received_at: Some(Instant::now()),
                render_us: 9000,
                dimensions: (2560, 1440),
                codec: Some(core_protocol::VideoCodec::HEVC),
                ..Default::default()
            };
            run(
                &mut hud,
                None,
                base_net,
                &MicState::Off,
                &PrivacyDisplayState::Off,
            );
            run(
                &mut hud,
                None,
                base_net,
                &MicState::Off,
                &PrivacyDisplayState::Off,
            );
            let baseline = hud.buttons.clone();
            assert!(!hud.video_stale);
            assert!(hud.stats[2].contains("Отрисовка 9.00 мс"));
            assert!(hud.stats[4].contains("Декодирование 4.25 мс"));

            let long_mic = MicState::Waiting(
                "Ожидаем восстановления виртуального аудиовхода хоста. ".repeat(4),
            );
            let long_privacy =
                PrivacyDisplayState::Error("Ошибка переключения мониторов. ".repeat(4), Some(true));
            run(
                &mut hud,
                Some((
                    "Декодирование остановилось на статическом или потерянном потоке",
                    "Перезапуск рендера и запрос нового ключевого кадра",
                )),
                NetworkSample {
                    received_at: Some(Instant::now() - Duration::from_secs(3)),
                    ..base_net
                },
                &long_mic,
                &long_privacy,
            );
            assert_eq!(baseline, hud.buttons, "{width} {dpi}");
            assert!(hud.video_stale);
            assert!(hud.stats[2].contains("Отрисовка —"));
            assert!(hud.stats[4].contains("Декодирование —"));
        }
    }
}
