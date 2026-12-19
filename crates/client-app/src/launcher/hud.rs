use super::*;
impl LauncherUI {
    pub(crate) fn draw_stream_notice(
        &mut self,
        ctx: &egui::Context,
        notice: &str,
    ) -> LauncherAction {
        let mut action = LauncherAction::None;
        let painter = ctx.layer_painter(egui::LayerId::background());
        painter.rect_filled(ctx.screen_rect(), 0.0, Color32::from_black_alpha(140));
        egui::Area::new(egui::Id::new("stream_notice"))
            .anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO)
            .show(ctx, |ui| {
                theme::banner(theme::ACCENT).show(ui, |ui| {
                    ui.label(RichText::new(notice).size(16.0).strong());
                    ui.add_space(8.0);
                    ui.horizontal(|ui| {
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

    /// Отрисовка внутриигрового HUD оверлея поверх видеотрансляции
    pub(crate) fn draw_in_stream_hud(
        &mut self,
        ctx: &egui::Context,
        rtt_ms: f32,
        fps: u32,
        decode_ms: f64,
        bitrate_mbps: f32,
        network: NetworkSample,
    ) -> LauncherAction {
        let mut action = LauncherAction::None;

        egui::Area::new(egui::Id::new("in_stream_hud"))
            .fixed_pos([20.0, 20.0])
            .show(ctx, |ui| {
                egui::Frame::none()
                    .fill(Color32::from_rgba_unmultiplied(13, 11, 22, 232))
                    .rounding(theme::rounding(theme::RADIUS_CARD))
                    .inner_margin(14.0)
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            let live_color = theme::SUCCESS;
                            draw_status_dot(ui, live_color, 4.0);
                            ui.label(
                                RichText::new("REMOTE-WARD LIVE")
                                    .size(12.0)
                                    .strong()
                                    .color(live_color),
                            );
                            ui.add_space(8.0);
                            ui.label(
                                RichText::new(format!("{} FPS", fps))
                                    .size(12.0)
                                    .strong()
                                    .color(Color32::WHITE),
                            );
                            ui.label(
                                RichText::new(format!("RTT: {:.1} мс", rtt_ms))
                                    .size(12.0)
                                    .color(Color32::from_rgb(148, 163, 184)),
                            );
                            ui.label(
                                RichText::new(format!("Декод: {:.2} мс", decode_ms))
                                    .size(12.0)
                                    .color(Color32::from_rgb(148, 163, 184)),
                            );
                            ui.label(
                                RichText::new(format!("{:.1} Мбит/с", bitrate_mbps))
                                    .size(12.0)
                                    .color(theme::ACCENT_TEXT),
                            );

                            ui.add_space(12.0);

                            let is_switching = matches!(
                                self.privacy_display_state,
                                PrivacyDisplayState::Switching
                            );
                            let is_privacy_on =
                                matches!(self.privacy_display_state, PrivacyDisplayState::On);

                            if ui
                                .add_enabled(
                                    !is_privacy_on && !is_switching,
                                    egui::Button::new(
                                        RichText::new("Следующий монитор").size(11.0),
                                    ),
                                )
                                .clicked()
                            {
                                action = LauncherAction::SwitchMonitor;
                            }

                            let (priv_label, priv_fill, priv_tooltip) = match self.privacy_display_state
                            {
                                PrivacyDisplayState::On => (
                                    "Включить мониторы",
                                    theme::ACCENT,
                                    "Вернуть физические мониторы сервера и удалить виртуальный экран",
                                ),
                                PrivacyDisplayState::Switching => (
                                    "Переключение...",
                                    theme::SURFACE_HI,
                                    "Переключение дисплеев на сервере...",
                                ),
                                PrivacyDisplayState::Off | PrivacyDisplayState::Error(_) => (
                                    "Выключить мониторы",
                                    theme::SURFACE_HI,
                                    "Создать виртуальный монитор 1:1 под это устройство и погасить физические экраны сервера",
                                ),
                            };
                            let priv_btn = ui
                                .add_enabled(
                                    !is_switching,
                                    egui::Button::new(
                                        RichText::new(priv_label)
                                            .size(11.0)
                                            .color(Color32::WHITE),
                                    )
                                    .fill(priv_fill),
                                )
                                .on_hover_text(priv_tooltip);
                            if priv_btn.clicked() {
                                action = LauncherAction::TogglePrivacyDisplay;
                            }

                            let is_mic_switching =
                                matches!(self.mic_state, MicState::Switching);
                            let (mic_label, mic_fill, mic_tooltip) = match self.mic_state {
                                MicState::On => (
                                    "Микрофон: Вкл",
                                    theme::ACCENT,
                                    "Передача микрофона с этого устройства на виртуальный аудиовход хоста активна (нажмите, чтобы выключить)",
                                ),
                                MicState::Waiting(_) => (
                                    "Микрофон · ожидание",
                                    theme::SURFACE_HI,
                                    "Ожидаем восстановления устройства. Нажмите, чтобы выключить микрофон.",
                                ),
                                MicState::Switching => (
                                    "Микрофон...",
                                    theme::SURFACE_HI,
                                    "Подключение виртуального аудиовхода на хосте...",
                                ),
                                MicState::Off | MicState::Error(_) => (
                                    "Микрофон: Выкл",
                                    theme::SURFACE_HI,
                                    "Передавать микрофон с этого устройства на виртуальный аудиовход (VB-Cable) на хосте",
                                ),
                            };
                            let mic_btn = ui
                                .add_enabled(
                                    !is_mic_switching,
                                    egui::Button::new(
                                        RichText::new(mic_label)
                                            .size(11.0)
                                            .color(Color32::WHITE),
                                    )
                                    .fill(mic_fill),
                                )
                                .on_hover_text(mic_tooltip);
                            if mic_btn.clicked() {
                                action = LauncherAction::ToggleMic;
                            }

                            if ui
                                .button(RichText::new("Скрыть (Esc)").size(11.0))
                                .clicked()
                            {
                                self.show_overlay = false;
                            }

                            let disc_btn = ui.add(
                                egui::Button::new(
                                    RichText::new("Отключиться")
                                        .size(11.0)
                                        .color(Color32::WHITE),
                                )
                                .fill(theme::DANGER_BG),
                            );
                            if disc_btn.clicked() {
                                action = LauncherAction::Disconnect;
                            }
                        });
                        ui.separator();
                        ui.label(RichText::new(network.timings()).size(12.).color(theme::TEXT_DIM))
                            .on_hover_text("Последние замеры за секунду. Захват от метки Windows до передачи кадра кодеру. RTT измеряется в обе стороны. Прочерк означает отсутствие замера.");
                        ui.label(RichText::new(network.summary()).size(12.).color(theme::TEXT_DIM));
                        ui.horizontal(|ui| {
                            ui.checkbox(&mut self.relative_mouse, "Игровая мышь (Raw Input)")
                                .on_hover_text("Для рабочего стола отключите режим. Изменение вступит в силу после закрытия HUD.");
                            if let PrivacyDisplayState::Error(ref err) = self.privacy_display_state {
                                ui.add_space(12.0);
                                ui.label(
                                    RichText::new(err)
                                        .size(11.0)
                                        .color(theme::DANGER),
                                );
                            }
                            if let MicState::Error(ref err) | MicState::Waiting(ref err) = self.mic_state {
                                ui.add_space(12.0);
                                ui.label(
                                    RichText::new(err)
                                        .size(11.0)
                                        .color(theme::DANGER),
                                );
                            }
                        });
                    });
            });

        action
    }
}
