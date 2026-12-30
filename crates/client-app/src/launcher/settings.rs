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
                } else if self.startup_registration == Some(Registration::Current) {
                    let disabled = match self.last_approved_check {
                        Some((at, flag)) if at.elapsed() < std::time::Duration::from_secs(2) => flag,
                        _ => {
                            let flag = crate::windows_startup::is_disabled_in_task_manager();
                            self.last_approved_check = Some((Instant::now(), flag));
                            flag
                        }
                    };
                    if disabled {
                        ui.colored_label(
                            theme::WARNING,
                            "Автозапуск отключён в диспетчере задач Windows (StartupApproved).",
                        );
                    }
                }
            });
            ui.add_space(12.0);
            self.devices.draw(ui, self.host_server_info.is_none() && !self.service.owns_host() && self.connecting_addr.is_none());
            ui.add_space(12.0);
            self.updates.draw(ui);
            ui.add_space(12.0);
            let target = self.parse_manual_endpoint().unwrap_or_default().to_ascii_lowercase();
            if !target.is_empty() {
                let mut separate = config.profiles.contains_key(&target);
                let label = format!("Отдельные настройки видео и звука для {target}");
                if ui.checkbox(&mut separate, label)
                    .on_hover_text("При отключении профиль удаляется и снова действуют общие настройки.")
                    .changed()
                {
                    if separate {
                        config.profiles.insert(target.clone(), config.stream.clone());
                    } else {
                        config.profiles.remove(&target);
                    }
                    config.save();
                }
            }
            let mut profile = config.profile(&target).clone();
            if two_cols {
                ui.columns(2, |cols| {
                    cols[0].vertical(|ui| self.draw_settings_video_card(ui, &mut profile));
                    cols[1].vertical(|ui| self.draw_settings_render_card(ui, config));
                });
            } else {
                self.draw_settings_video_card(ui, &mut profile);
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
                ui.label(theme::section_title("Звук профиля"));
                ui.add_space(8.0);
                ui.checkbox(
                        &mut profile.audio_enabled,
                        "Слушать звук хоста на клиенте",
                    )
                    .on_hover_text("При выключении хост прекращает отправку аудиопотока по сети.");
                ui.checkbox(
                        &mut profile.mic_auto_enable,
                        "Передавать микрофон клиента на хост при подключении",
                    )
                    .on_hover_text("Автоматически запускать передачу микрофона с этого устройства при подключении.");
                let audio_kbps = host_server::audio::reserve_kbps(profile.audio_enabled, profile.mic_auto_enable);
                ui.label(theme::dim(format!("Резерв для аудио · {audio_kbps} кбит/с")));
            });
            ui.add_space(12.0);
            theme::card(theme::CARD_PADDING).show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.label(theme::section_title("Обмен данными (общие настройки)"));
                ui.add_space(8.0);
                if ui
                    .checkbox(&mut config.clipboard, "Общий буфер обмена (включите на обоих ПК)")
                    .on_hover_text("Текст и изображения будут автоматически доступны на другом ПК. Включайте только для доверенного соединения.")
                    .changed()
                {
                    config.save();
                }
                if ui.add_enabled(config.clipboard,egui::Checkbox::new(&mut config.clipboard_files,"Разрешить передачу файлов через буфер"))
                    .on_hover_text("Включите на обоих ПК. При копировании файлы будут отправлены автоматически. До 20 МиБ при передаче, до 100 МиБ после распаковки.")
                    .changed() {config.save();}
                ui.add_space(6.0);
                if ui.checkbox(&mut config.file_transfer, "Файлы и папки с подтверждением")
                    .on_hover_text("Включите на обоих ПК и перезапустите хост. Только для доверенного сеанса. До 64 ГиБ за передачу.")
                    .changed() { config.save(); }
            });
            if config.profile(&target) != &profile {
                *config.profile_mut(&target) = profile;
                self.profile_dirty = true;
            }
            // Avoid encrypting and flushing settings on every slider movement.
            if self.profile_dirty && !ui.input(|i| i.pointer.primary_down()) {
                config.save();
                self.profile_dirty = false;
            }
        });
        action
    }

    pub(super) fn draw_settings_video_card(
        &self,
        ui: &mut egui::Ui,
        config: &mut crate::config::StreamProfile,
    ) {
        theme::card(theme::CARD_PADDING)
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.label(theme::section_title("Видео сеанса"));
                ui.label(theme::dim("Клиент запрашивает эти параметры у хоста."))
                    .on_hover_text("Встроенный хост берёт начальные значения из общих настроек. Разрешение выбирает клиент.");
                ui.spacing_mut().combo_width = ui.available_width().min(300.0);
                ui.add_space(10.0);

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
                                apply_preset(config, p);
                            }
                        }
                    });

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
                        ui.selectable_value(&mut config.stream_size, size, label);
                    }
                });
                let can_adapt = config.stream_size != core_protocol::StreamSize::P540;
                ui.add_enabled(
                    can_adapt,
                    egui::Checkbox::new(
                        &mut config.adaptive_resolution,
                        "Подстраивать разрешение под сеть",
                    ),
                )
                .on_hover_text(if can_adapt {
                    "При длительных потерях снижаем разрешение до 720p или 540p. После стабилизации возвращаемся к выбранному пределу."
                } else {
                    "Уже выбран минимум 540p — дополнительное снижение разрешения недоступно."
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
                .add_enabled(
                    self.tearing_supported,
                    egui::Checkbox::new(&mut config.fastsync_tearing, fs_label),
                )
                .changed()
            {
                config.save();
            }

            ui.add_space(8.0);

            ui.vertical(|ui| {
                ui.label(theme::dim("CAS резкость"));
                let resp = ui.add(
                    egui::Slider::new(&mut config.cas_sharpening, 0.0..=1.0)
                        .custom_formatter(|v, _| format!("{:.0}%", v * 100.0))
                        .custom_parser(parse_percent_unit),
                );
                if resp.drag_stopped() || resp.lost_focus() {
                    config.save();
                }
            });
        });
    }
}

fn apply_preset(config: &mut crate::config::StreamProfile, preset: &str) {
    match preset {
        "Ultra (45 Mbps, 60 FPS)" => {
            config.bitrate_mbps = 45;
            config.target_fps = 60;
            config.auto_codec = true;
            config.preferred_codec = core_protocol::VideoCodec::H264;
        }
        "Competitive (30 Mbps, 120 FPS)" => {
            config.bitrate_mbps = 30;
            config.target_fps = 120;
            config.auto_codec = true;
            config.preferred_codec = core_protocol::VideoCodec::H264;
        }
        "Balanced (25 Mbps, 60 FPS)" => {
            config.bitrate_mbps = 25;
            config.target_fps = 60;
            config.auto_codec = true;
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
}

fn parse_percent_unit(text: &str) -> Option<f64> {
    let cleaned = text.trim().trim_end_matches('%').trim().replace(',', ".");
    let value = cleaned.parse::<f64>().ok()?;
    if !value.is_finite() {
        return None;
    }
    Some((value / 100.0).clamp(0.0, 1.0))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn presets_reset_auto_codec_and_percent_parser_handles_cas_input() {
        let mut profile = crate::config::StreamProfile::default();
        apply_preset(&mut profile, "Efficiency (15 Mbps, 60 FPS, HEVC)");
        assert!(!profile.auto_codec);
        assert_eq!(profile.preferred_codec, core_protocol::VideoCodec::HEVC);
        for preset in [
            "Ultra (45 Mbps, 60 FPS)",
            "Competitive (30 Mbps, 120 FPS)",
            "Balanced (25 Mbps, 60 FPS)",
        ] {
            apply_preset(&mut profile, "Efficiency (15 Mbps, 60 FPS, HEVC)");
            apply_preset(&mut profile, preset);
            assert!(profile.auto_codec, "{preset}");
            assert_eq!(profile.preferred_codec, core_protocol::VideoCodec::H264);
        }
        assert_eq!(parse_percent_unit("55%"), Some(0.55));
        assert_eq!(parse_percent_unit(" 120 % "), Some(1.0));
        assert_eq!(parse_percent_unit("12,5"), Some(0.125));
        assert_eq!(parse_percent_unit("NaN"), None);
    }
}
