use super::*;
impl LauncherUI {
    pub(super) fn draw_settings_tab(
        &mut self,
        ui: &mut egui::Ui,
        config: &mut AppConfig,
    ) -> LauncherAction {
        let mut action = LauncherAction::None;
        let two_cols = ui.available_width() >= 600.0;
        egui::ScrollArea::vertical().id_salt("settings").show(ui, |ui| {
            theme::card(theme::CARD_PADDING).show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.label(theme::section_title("Автозапуск на этом компьютере"));
                let mut registered = self.startup_registration == Some(Registration::Current);
                let can_change = matches!(self.startup_registration, Some(Registration::Missing | Registration::Current));
                if ui.add_enabled(can_change, egui::Checkbox::new(&mut registered, "Запускать Remote-Ward при входе в Windows")).changed() {
                    action = LauncherAction::SetWindowsStartup(registered);
                }
                let mut host = config.autostart_host;
                if ui.add_enabled(self.startup_registration == Some(Registration::Current) || host,
                    egui::Checkbox::new(&mut host, "При автозапуске включать хост на этом компьютере")).changed()
                {
                    self.startup_error = config.set_autostart_host(host).err().map(str::to_owned);
                }
                if self.startup_registration == Some(Registration::Other) {
                    ui.label("Запись принадлежит другой копии Remote-Ward или отличается от ожидаемой. Эта копия её не меняет.");
                }
            });
            ui.add_space(12.0);
            if two_cols {
                ui.columns(2, |cols| {
                    cols[0].vertical(|ui| self.draw_settings_video_card(ui, config));
                    cols[1].vertical(|ui| self.draw_settings_render_card(ui, config));
                });
            } else {
                self.draw_settings_video_card(ui, config);
                ui.add_space(12.0);
                self.draw_settings_render_card(ui, config);
            }
            ui.add_space(12.0);
            theme::card(theme::CARD_PADDING).show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.label(theme::section_title("Сочетания клавиш клиента"));
                ui.add_space(8.0);
                for (action, title, binding) in [
                    (ShortcutAction::Menu, "Меню сессии", config.menu()),
                    (
                        ShortcutAction::Monitor,
                        "Следующий монитор",
                        config.monitor(),
                    ),
                ] {
                    ui.horizontal(|ui| {
                        ui.label(title);
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            let active = self.recording == Some(action);
                            let label = if active {
                                "Нажмите клавиши…".to_owned()
                            } else {
                                binding.label()
                            };
                            if ui
                                .add_sized([168.0, 28.0], egui::Button::new(label))
                                .clicked()
                            {
                                self.recording = (!active).then_some(action);
                                self.binding_error = None;
                            }
                        });
                    });
                    if self.recording == Some(action) {
                        if let Some(message) = self.binding_error {
                            ui.colored_label(ui.visuals().error_fg_color, message);
                        }
                    }
                }
            });
            ui.add_space(12.0);
            theme::card(theme::CARD_PADDING).show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.label(theme::section_title("Звук и обмен данными"));
                ui.add_space(8.0);
                if ui
                    .checkbox(
                        &mut config.audio_enabled,
                        "Слушать звук хоста на клиенте",
                    )
                    .on_hover_text("При выключении хост прекращает отправку аудиопотока по сети.")
                    .changed()
                {
                    config.save();
                }
                if ui
                    .checkbox(
                        &mut config.mic_auto_enable,
                        "Передавать микрофон клиента на хост при подключении",
                    )
                    .on_hover_text("Автоматически запускать передачу микрофона с этого устройства при подключении.")
                    .changed()
                {
                    config.save();
                }
                if ui
                    .checkbox(&mut config.clipboard, "Общий буфер обмена (включите на обоих ПК)")
                    .on_hover_text("Синхронизация текста между буфером обмена клиента и хоста.")
                    .changed()
                {
                    config.save();
                }
                ui.add_space(6.0);
                let overhead_mbps = if config.audio_enabled { 1.6 } else { 0.0 }
                    + if config.mic_auto_enable { 1.6 } else { 0.0 };
                ui.label(
                    RichText::new(format!(
                        "Доп. нагрузка сверх видео: ~{:.1} Мбит/с",
                        overhead_mbps
                    ))
                    .size(12.0)
                    .color(theme::TEXT_DIM),
                );
            });
        });
        action
    }

    pub(super) fn draw_settings_video_card(&self, ui: &mut egui::Ui, config: &mut AppConfig) {
        theme::card(theme::CARD_PADDING)
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.label(theme::section_title("Видео сеанса"));
                ui.label(theme::dim("Клиент запрашивает эти параметры у хоста."))
                    .on_hover_text("При запуске встроенного хоста кодек, битрейт и FPS задают начальные значения. Разрешение выбирает клиент.");
                ui.spacing_mut().combo_width = ui.available_width().min(300.0);
                ui.add_space(10.0);

                let previous_preset = config.quality_preset.clone();
                egui::ComboBox::from_id_salt("settings_preset")
                    .width((ui.available_width() - 40.0).max(120.0))
                    .selected_text(&config.quality_preset)
                    .show_ui(ui, |ui| {
                        let presets = [
                            "Ultra (45 Mbps, 60 FPS)",
                            "Competitive (30 Mbps, 120 FPS)",
                            "Balanced (25 Mbps, 60 FPS)",
                            "Efficiency (15 Mbps, 60 FPS, HEVC)",
                            "Custom",
                        ];
                        for p in presets {
                            if ui
                                .selectable_value(&mut config.quality_preset, p.to_string(), p)
                                .clicked()
                            {
                                match p {
                                    "Ultra (45 Mbps, 60 FPS)" => {
                                        config.bitrate_mbps = 45;
                                        config.target_fps = 60;
                                        config.preferred_codec = core_protocol::VideoCodec::H264;
                                    }
                                    "Competitive (30 Mbps, 120 FPS)" => {
                                        config.bitrate_mbps = 30;
                                        config.target_fps = 120;
                                        config.preferred_codec = core_protocol::VideoCodec::H264;
                                    }
                                    "Balanced (25 Mbps, 60 FPS)" => {
                                        config.bitrate_mbps = 25;
                                        config.target_fps = 60;
                                        config.preferred_codec = core_protocol::VideoCodec::H264;
                                    }
                                    "Efficiency (15 Mbps, 60 FPS, HEVC)" => {
                                        config.bitrate_mbps = 15;
                                        config.target_fps = 60;
                                        config.auto_codec = false;
                                        config.preferred_codec = core_protocol::VideoCodec::HEVC;
                                    }
                                    _ => {}
                                }
                                config.save();
                            }
                        }
                    });
                if config.quality_preset != previous_preset {
                    config.save();
                }

                ui.add_space(10.0);

                ui.horizontal_wrapped(|ui| {
                    ui.label(theme::dim("Кодек:"));
                    let selected = (!config.auto_codec).then_some(config.preferred_codec);
                    for (codec, label) in [
                        (None, "Авто"),
                        (Some(core_protocol::VideoCodec::H264), "H.264"),
                        (Some(core_protocol::VideoCodec::HEVC), "HEVC / H.265"),
                    ] {
                        if ui.selectable_label(selected == codec, label).clicked() && selected != codec {
                            config.auto_codec = codec.is_none();
                            if let Some(codec) = codec {
                                config.preferred_codec = codec;
                            }
                            Self::mark_custom_if_needed(config);
                            config.save();
                        }
                    }
                });

                ui.add_space(10.0);

                ui.vertical(|ui| {
                    ui.label(theme::dim("Битрейт"));
                    let resp = ui.add(
                        egui::Slider::new(
                            &mut config.bitrate_mbps,
                            (core_protocol::MIN_VIDEO_KBPS / 1000)
                                ..=(core_protocol::MAX_VIDEO_KBPS / 1000),
                        )
                        .suffix(" Мбит/с"),
                    );
                    if resp.changed() {
                        Self::mark_custom_if_needed(config);
                    }
                    if resp.drag_stopped() || resp.lost_focus() {
                        config.save();
                    }
                });

                ui.add_space(8.0);

                ui.horizontal_wrapped(|ui| {
                    ui.label(theme::dim("FPS:"));
                    for fps in [15, 30, 60, 90, 120, 144] {
                        let is_active = config.target_fps == fps;
                        if ui
                            .selectable_value(&mut config.target_fps, fps, format!("{}", fps))
                            .clicked()
                            && !is_active
                        {
                            Self::mark_custom_if_needed(config);
                            config.save();
                        }
                    }
                });

                ui.add_space(8.0);
                ui.horizontal_wrapped(|ui| {
                    use core_protocol::StreamSize;
                    ui.label(theme::dim("Разрешение:"));
                    for (size, label) in [
                        (StreamSize::Native, "Исходное"),
                        (StreamSize::P720, "720p"),
                        (StreamSize::P540, "540p"),
                    ] {
                        if ui.selectable_value(&mut config.stream_size, size, label).changed() {
                            config.save();
                        }
                    }
                });
            });
    }

    pub(super) fn draw_settings_render_card(&self, ui: &mut egui::Ui, config: &mut AppConfig) {
        theme::card(theme::CARD_PADDING).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(theme::section_title("Вывод на клиенте"));
            ui.spacing_mut().combo_width = ui.available_width().min(300.0);
            ui.add_space(10.0);

            let fs_label = if self.tearing_supported {
                "FastSync"
            } else {
                "FastSync недоступен"
            };
            if ui
                .checkbox(&mut config.fastsync_tearing, fs_label)
                .changed()
            {
                config.save();
            }

            ui.add_space(8.0);

            ui.vertical(|ui| {
                ui.label(theme::dim("CAS резкость"));
                let resp = ui.add(
                    egui::Slider::new(&mut config.cas_sharpening, 0.0..=1.0)
                        .custom_formatter(|v, _| format!("{:.0}%", v * 100.0)),
                );
                if resp.drag_stopped() || resp.lost_focus() {
                    config.save();
                }
            });
        });
    }
}
