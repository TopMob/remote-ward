use super::*;

pub(super) fn port_conflict(video_port: u16) -> bool {
    video_port == 48001 || video_port == core_protocol::DISCOVERY_PORT
}

fn display_endpoint(bind_address: &str, detected_ip: &str) -> String {
    let trimmed = bind_address.trim();
    if trimmed.is_empty() || trimmed == "0.0.0.0" || trimmed == "::" {
        format!("{detected_ip}:48001")
    } else if trimmed.contains(':') && !trimmed.starts_with('[') {
        format!("[{trimmed}]:48001")
    } else {
        format!("{trimmed}:48001")
    }
}

impl LauncherUI {
    pub(super) fn draw_host_tab(
        &mut self,
        ui: &mut egui::Ui,
        config: &mut AppConfig,
    ) -> LauncherAction {
        let mut action = LauncherAction::None;
        let card_width = (ui.available_width() - 64.0).clamp(280.0, 620.0);

        egui::ScrollArea::vertical().id_salt("host").show(ui, |ui| {
            ui.vertical_centered(|ui| {
                ui.add_space(16.0);

                // Карточка управления хост-сервером
                theme::card(28.0).show(ui, |ui| {
                    ui.set_width(card_width);
                    use remote_ward_service::ServiceStatus;
                    match self.service {
                        ServiceStatus::Running(reason) if self.host_server_info.is_none() => {
                            ui.heading("Хост под управлением службы Windows");
                            ui.label(RichText::new(reason).color(theme::ACCENT_TEXT));
                            ui.add_space(12.);
                            ui.label("У службы свой токен. Для просмотра откройте service.ps1 с параметром ShowToken.");
                            ui.label("Остановить или перезапустить RemoteWard может администратор в services.msc. После остановки станет доступен встроенный хост.");
                            ui.label("При выходе из лаунчера служба продолжит работу.");
                            return;
                        }
                        ServiceStatus::Running(_) => {
                            ui.label("Встроенный хост запущен. Остановите его, чтобы передать управление службе RemoteWard.");
                        }
                        ServiceStatus::Stopped => {
                            ui.label("Служба RemoteWard остановлена. Доступен встроенный хост.");
                        }
                        ServiceStatus::Unknown => {
                            ui.label("Не удалось проверить состояние службы Windows.");
                        }
                        ServiceStatus::Absent => {}
                    }

                    // 1. Статус службы
                    let is_running = self.host_server_info.as_ref().is_some_and(|i| i.is_running);
                    let is_stopping = self
                        .host_server_info
                        .as_ref()
                        .is_some_and(|i| i.is_stopping);
                    let is_ready = self.host_server_info.as_ref().is_some_and(|i| i.is_ready);
                    let client_opt = self.host_server_info.as_ref().and_then(|i| i.client_addr);
                    let frames = self
                        .host_server_info
                        .as_ref()
                        .map_or(0, |i| i.frames_streamed);

                    ui.horizontal_wrapped(|ui| {
                        ui.label(RichText::new("Встроенный хост").size(14.0).color(theme::TEXT_DIM));
                        if is_stopping {
                            draw_status_dot(ui, theme::INFO, 4.5);
                            ui.label(RichText::new("Остановка…").size(14.0).color(theme::INFO));
                        } else if !is_running {
                            let c = theme::TEXT_DIM;
                            draw_status_dot(ui, c, 4.5);
                            ui.label(RichText::new("Остановлен").size(14.0).color(c));
                        } else if !is_ready {
                            draw_status_dot(ui, theme::INFO, 4.5);
                            ui.label(RichText::new("Запуск…").size(14.0).color(theme::INFO));
                        } else if let Some(client_ip) = client_opt {
                            let c = theme::INFO;
                            draw_status_dot(ui, c, 4.5);
                            ui.label(
                                RichText::new(format!("Подключён {}", client_ip))
                                    .size(14.0)
                                    .color(c),
                            );
                        } else {
                            let c = theme::SUCCESS;
                            draw_status_dot(ui, c, 4.5);
                            ui.label(RichText::new("Ожидание подключения").size(14.0).color(c));
                        }
                    });

                    ui.add_space(14.0);

                    // 2. Кнопка Запуска / Остановки хоста
                    let has_port_conflict = port_conflict(config.host_video_port);
                    if self.devices.installing() && !is_running {
                        ui.label("Дождитесь окончания установки драйвера.");
                    } else if is_stopping {
                        ui.add_enabled(false, egui::Button::new("Остановка хоста…"));
                    } else if !is_running {
                        let start_btn = ui.add_enabled_ui(!has_port_conflict, |ui| {
                            ui.add_sized(
                                [ui.available_width(), theme::BUTTON_HEIGHT + 4.0],
                                theme::action_button("Запустить хост    F5", theme::SUCCESS_BG),
                            )
                        });
                        highlight_focus(ui, &start_btn.inner);
                        if start_btn.inner.clicked() {
                            action = LauncherAction::ToggleHostServer;
                        }
                    } else {
                        let stop_btn = ui.add_sized(
                            [ui.available_width(), theme::BUTTON_HEIGHT + 4.0],
                            theme::action_button("Остановить хост", theme::DANGER_BG),
                        );
                        highlight_focus(ui, &stop_btn);
                        if stop_btn.clicked() {
                            action = LauncherAction::ToggleHostServer;
                        }
                    }

                    if let Some(peer) = &self.host_transfer {
                        ui.separator();
                        super::files::draw(ui,peer);
                    }
                    ui.add_space(20.0);

                    // 3. Сетевые адреса и токен доступа хоста
                    let formatted_endpoint =
                        display_endpoint(&config.bind_address, &self.cached_local_ip);
                    ui.horizontal_wrapped(|ui| {
                        ui.label(
                            RichText::new("Локальная сеть")
                                .size(14.0)
                                .color(theme::TEXT_DIM),
                        );
                        ui.label(
                            RichText::new(&formatted_endpoint)
                                .size(14.0)
                                .color(theme::TEXT),
                        );
                        let copied = self
                            .copied_ip_at
                            .is_some_and(|t| t.elapsed().as_secs_f32() < 2.0);
                        let label = if copied {
                            "Скопировано!"
                        } else {
                            "Копировать"
                        };
                        if ui.button(RichText::new(label).size(14.0)).clicked() {
                            ui.output_mut(|o| o.copied_text = formatted_endpoint.clone());
                            self.copied_ip_at = Some(Instant::now());
                        }
                    });

                    if let Some(ref vpn_ip) = self.cached_vpn_ip {
                        ui.add_space(6.0);
                        let vpn_endpoint = format!("{}:48001", vpn_ip);
                        ui.horizontal_wrapped(|ui| {
                            ui.label(RichText::new("VPN").size(14.0).color(theme::TEXT_DIM));
                            ui.label(
                                RichText::new(&vpn_endpoint)
                                    .size(14.0)
                                    .color(theme::SUCCESS),
                            );
                            let copied = self
                                .copied_vpn_at
                                .is_some_and(|t| t.elapsed().as_secs_f32() < 2.0);
                            let label = if copied {
                                "Скопировано!"
                            } else {
                                "Копировать"
                            };
                            if ui.button(RichText::new(label).size(14.0)).clicked() {
                                ui.output_mut(|o| o.copied_text = vpn_endpoint.clone());
                                self.copied_vpn_at = Some(Instant::now());
                            }
                        });
                    }

                    if is_running {
                        ui.add_space(6.0);
                        ui.horizontal_wrapped(|ui| {
                            ui.label(
                                RichText::new(format!("Передано кадров: {}", frames))
                                    .size(14.0)
                                    .color(theme::ACCENT_TEXT),
                            );
                        });
                    }

                    let locked = is_running || is_stopping;
                    ui.add_space(8.0);
                    ui.add_enabled_ui(!locked, |ui| {
                        ui.horizontal_wrapped(|ui| {
                            ui.label("Видео UDP");
                            if ui
                                .add(
                                    egui::DragValue::new(&mut config.host_video_port)
                                        .range(1..=65535),
                                )
                                .changed()
                            {
                                config.save();
                            }
                            ui.label("Привязка IP");
                            let before = config.lan_discovery;
                            let changed = ui
                                .add(
                                    egui::TextEdit::singleline(&mut config.bind_address)
                                        .desired_width(140.),
                                )
                                .changed()
                                | ui.checkbox(&mut config.stun, "STUN").changed()
                                | ui.checkbox(&mut config.lan_discovery, "Обнаружение в LAN")
                                    .changed();
                            if before != config.lan_discovery {
                                self.discovery = LanDiscovery::configured(config.lan_discovery);
                            }
                            if changed {
                                config.save();
                            }
                        });
                        if has_port_conflict {
                            ui.colored_label(
                                theme::DANGER,
                                format!(
                                    "Порт видео конфликтует с портом управления (48001) или обнаружения ({})",
                                    core_protocol::DISCOVERY_PORT
                                ),
                            );
                        }
                        if ui.checkbox(&mut config.minimize_on_privacy_loss,
                            "Сворачивать окна при обрыве связи с погашенными мониторами")
                            .on_hover_text("При переподключении хост снова погасит мониторы и вернёт окна. При обычном отключении окна останутся открытыми.")
                            .changed() {
                            config.save();
                        }
                    });
                    let active_token = self
                        .host_server_info
                        .as_ref()
                        .filter(|i| i.is_running && i.auth_token != 0)
                        .map_or_else(|| config.active_host_token(), |i| i.auth_token);
                    let token_hex = format!("{:016x}", active_token);
                    ui.horizontal_wrapped(|ui| {
                        ui.label(
                            RichText::new("Токен доступа")
                                .size(14.0)
                                .color(theme::TEXT_DIM),
                        );
                        ui.label(
                            RichText::new(&token_hex)
                                .size(14.0)
                                .monospace()
                                .color(theme::ACCENT_TEXT),
                        );
                        let copied = self
                            .copied_token_at
                            .is_some_and(|t| t.elapsed().as_secs_f32() < 2.0);
                        let label = if copied {
                            "Скопировано!"
                        } else {
                            "Копировать"
                        };
                        if ui.button(RichText::new(label).size(14.0)).clicked() {
                            ui.output_mut(|o| o.copied_text = token_hex.clone());
                            self.copied_token_at = Some(Instant::now());
                        }
                    });

                    ui.add_space(14.0);

                    // 4. Выбор монитора и параметры захвата хоста
                    ui.add_enabled_ui(!locked, |ui| {
                        ui.horizontal(|ui| {
                            ui.label(RichText::new("Экран").size(14.0).color(theme::TEXT_DIM));
                            let selected_label = self
                                .cached_monitors
                                .iter()
                                .find(|(idx, _, _)| *idx as u32 == config.selected_monitor)
                                .map(|(idx, w, h)| format!("Монитор #{} ({}x{})", idx, w, h))
                                .unwrap_or_else(|| {
                                    if self.cached_monitors.is_empty() {
                                        format!(
                                            "Монитор #{} (обновление…)",
                                            config.selected_monitor
                                        )
                                    } else {
                                        format!("Монитор #{}", config.selected_monitor)
                                    }
                                });

                            egui::ComboBox::from_id_salt("host_monitor_combo")
                                .selected_text(selected_label)
                                .show_ui(ui, |ui| {
                                    if self.cached_monitors.is_empty() {
                                        ui.selectable_value(
                                            &mut config.selected_monitor,
                                            0,
                                            "Основной монитор (#0)",
                                        );
                                    } else {
                                        for (idx, w, h) in &self.cached_monitors {
                                            let idx_u32 = *idx as u32;
                                            let label = format!("Монитор #{} ({}x{})", idx, w, h);
                                            if ui
                                                .selectable_value(
                                                    &mut config.selected_monitor,
                                                    idx_u32,
                                                    label,
                                                )
                                                .clicked()
                                            {
                                                config.save();
                                            }
                                        }
                                    }
                                });
                        });
                    });
                    if locked {
                        ui.label(theme::dim(
                            "Смена настроек и экрана доступна после остановки хоста.",
                        ));
                    }
                });
            });
        });

        action
    }
}
