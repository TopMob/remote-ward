use super::*;
impl LauncherUI {
    pub(super) fn draw_client_tab(
        &mut self,
        ui: &mut egui::Ui,
        config: &mut AppConfig,
    ) -> LauncherAction {
        let mut action = LauncherAction::None;

        // Показ активного баннера подключения
        if let Some(ref target) = self.connecting_addr {
            theme::banner(theme::ACCENT).show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.add_space(8.0);
                    ui.label(
                        RichText::new(format!("Подключение к {}…", target))
                            .size(14.0)
                            .color(theme::ACCENT_TEXT),
                    );
                });
            });
            ui.add_space(12.0);
        }

        // Показ сообщения об ошибке
        let mut clear_error = false;
        if let Some(ref err) = self.error_message {
            theme::banner(theme::DANGER).show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    ui.label(RichText::new("!").size(14.0).color(theme::DANGER));
                    ui.add(
                        egui::Label::new(RichText::new(err).color(theme::DANGER).size(14.0)).wrap(),
                    );
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.button(RichText::new("×").size(14.0)).clicked() {
                            clear_error = true;
                        }
                    });
                });
            });
            ui.add_space(8.0);
        }
        if clear_error {
            self.error_message = None;
        }

        if let Some(target) = self.retry_target.as_ref() {
            if ui
                .button("Переподключиться")
                .on_hover_text(target)
                .clicked()
            {
                self.speed.cancel();
                return LauncherAction::Retry;
            }
            ui.add_space(8.0);
        }

        let avail_width = ui.available_width();
        let columns = compute_connect_column_widths(avail_width);

        egui::ScrollArea::vertical()
            .id_salt("connect")
            .show(ui, |ui| {
                if let Some((left_width, right_width)) = columns {
                    ui.horizontal_top(|ui| {
                        ui.vertical(|ui| {
                            ui.set_width(left_width);
                            let left_action = self.draw_connect_left_column(ui, config);
                            if !matches!(left_action, LauncherAction::None) {
                                action = left_action;
                            }
                        });

                        ui.add_space(24.0);

                        ui.vertical(|ui| {
                            ui.set_width(right_width);
                            let right_action = self.draw_connect_right_column(ui, config);
                            if !matches!(right_action, LauncherAction::None) {
                                action = right_action;
                            }
                        });
                    });
                } else {
                    ui.vertical(|ui| {
                        let left_action = self.draw_connect_left_column(ui, config);
                        if !matches!(left_action, LauncherAction::None) {
                            action = left_action;
                        }
                        ui.add_space(20.0);
                        let right_action = self.draw_connect_right_column(ui, config);
                        if !matches!(right_action, LauncherAction::None) {
                            action = right_action;
                        }
                    });
                }
            });

        action
    }

    pub(super) fn stage_valid_auth_token(&mut self, config: &mut AppConfig, target: &str) -> bool {
        if let Some(token) = host_server::HostConfig::parse_auth_token_str(&self.auth_token_input) {
            config.set_client_token(target, token);
            true
        } else {
            self.error_message = Some("Проверьте токен доступа хоста".to_string());
            false
        }
    }

    pub(super) fn ensure_valid_auth_token(&mut self, config: &mut AppConfig, target: &str) -> bool {
        if self.stage_valid_auth_token(config, target) {
            config.save();
            true
        } else {
            false
        }
    }

    pub(super) fn draw_connect_left_column(
        &mut self,
        ui: &mut egui::Ui,
        config: &mut AppConfig,
    ) -> LauncherAction {
        let mut action = LauncherAction::None;

        ui.add_space(4.);
        ui.label(theme::section_title("В сети").size(22.));
        ui.add_space(12.);
        let discovered = self.discovery.get_active_hosts();
        if !config.lan_discovery {
            ui.label(theme::dim("Поиск по локальной сети выключен"));
        } else if discovered.is_empty() {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label(theme::dim("Поиск компьютеров…"));
            });
        } else {
            let can_connect = self.connecting_addr.is_none();
            for host in discovered {
                let card_res = self.draw_host_card(ui, &host, can_connect);
                if let Some(target_addr) = card_res {
                    let has_saved = config.client_token(&target_addr).is_some();
                    if !has_saved && self.parse_manual_endpoint().as_ref() != Some(&target_addr) {
                        self.speed.cancel();
                        self.manual_ip_input = target_addr.clone();
                        self.auth_token_input.clear();
                        self.token_endpoint = Some(target_addr);
                        self.error_message = Some("Введите токен выбранного компьютера".into());
                    } else if has_saved || self.stage_valid_auth_token(config, &target_addr) {
                        self.manual_ip_input = target_addr.clone();
                        self.auth_token_input = saved_token(config, &target_addr);
                        self.token_endpoint = Some(target_addr.clone());
                        self.speed.cancel();
                        config.record_ip(&target_addr);
                        action = LauncherAction::Connect(target_addr);
                    }
                }
                ui.add_space(10.0);
            }
        }

        action
    }
    pub(super) fn draw_connect_right_column(
        &mut self,
        ui: &mut egui::Ui,
        config: &mut AppConfig,
    ) -> LauncherAction {
        let mut action = LauncherAction::None;
        ui.add_space(4.);
        theme::card(theme::CARD_PADDING).show(ui, |ui| {
            let w = ui.available_width();
            ui.spacing_mut().item_spacing.y = 10.;
            ui.label(theme::section_title("По адресу").size(22.));
            ui.add_space(6.);
            ui.label(theme::dim("Адрес компьютера"));
            let addr = ui.add_sized(
                [w, theme::CONTROL_HEIGHT],
                egui::TextEdit::singleline(&mut self.manual_ip_input)
                    .hint_text("IP или имя хоста")
                    .vertical_align(egui::Align::Center),
            );
            if addr.changed() {
                let next_ep = self.parse_manual_endpoint();
                let next_saved = next_ep
                    .as_deref()
                    .map(|ep| saved_token(config, ep))
                    .unwrap_or_default();
                if !next_saved.is_empty() {
                    self.auth_token_input = next_saved;
                    self.token_endpoint = next_ep;
                } else if next_ep != self.token_endpoint {
                    self.auth_token_input.clear();
                    self.token_endpoint = next_ep;
                }
            }
            ui.horizontal(|ui| {
                ui.label(theme::dim("Токен доступа"));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let toggle_label = if self.show_token {
                        "Скрыть"
                    } else {
                        "Показать"
                    };
                    if ui
                        .add(egui::Button::new(RichText::new(toggle_label).size(12.0)).frame(false))
                        .clicked()
                    {
                        self.show_token = !self.show_token;
                    }
                });
            });
            let token = ui.add_sized(
                [w, theme::CONTROL_HEIGHT],
                egui::TextEdit::singleline(&mut self.auth_token_input)
                    .password(!self.show_token)
                    .font(egui::TextStyle::Monospace)
                    .vertical_align(egui::Align::Center),
            );
            if token.changed() {
                self.token_endpoint = self.parse_manual_endpoint();
            }
            ui.add_space(6.);
            let enter = (addr.lost_focus() || token.lost_focus())
                && ui.input(|i| i.key_pressed(egui::Key::Enter));
            let submit = ui.add_sized(
                [w, theme::BUTTON_HEIGHT],
                theme::action_button("Подключиться", theme::ACCENT),
            );
            highlight_focus(ui, &submit);
            if (submit.clicked() || enter) && self.connecting_addr.is_none() {
                self.speed.cancel();
                if let Some(target) = self.parse_manual_endpoint() {
                    if self.stage_valid_auth_token(config, &target) {
                        self.token_endpoint = Some(target.clone());
                        config.record_ip(&target);
                        action = LauncherAction::Connect(target);
                    }
                } else {
                    self.error_message = Some("Проверьте адрес компьютера".into());
                }
            }
            if addr.changed() || token.changed() {
                self.wake.cancel();
                self.speed.cancel();
            }
            let endpoint = self.parse_manual_endpoint().unwrap_or_default();
            let idle = self.connecting_addr.is_none() && self.speed.result.is_none();
            self.wake
                .draw(ui, config, &endpoint, &self.auth_token_input, idle);
            if config.profiles.contains_key(&endpoint.to_ascii_lowercase()) {
                ui.label(theme::dim("Действует отдельный профиль видео и звука"));
            }
            if self.speed.draw(
                ui,
                config,
                &endpoint,
                self.connecting_addr.is_none() && !self.wake.busy(),
            ) {
                if let Some(target) = self.parse_manual_endpoint() {
                    if self.ensure_valid_auth_token(config, &target) {
                        if let Some(tok) = config.client_token(&target) {
                            self.speed.start(target, tok);
                        }
                    }
                } else {
                    self.error_message = Some("Проверьте адрес компьютера".into());
                }
            }
            if !config.recent_ips.is_empty() {
                ui.add_space(6.);
                ui.horizontal_wrapped(|ui| {
                    ui.label(theme::dim("Недавние"));
                    for ip in &config.recent_ips {
                        if ui.button(ip.as_str()).clicked() {
                            self.speed.cancel();
                            self.manual_ip_input = ip.clone();
                            self.auth_token_input = saved_token(config, ip);
                            self.token_endpoint = normalize_endpoint(ip);
                        }
                    }
                });
            }
        });
        action
    }

    pub(super) fn mark_custom_if_needed(config: &mut crate::config::StreamProfile) {
        let is_preset_match = (config.quality_preset == "Ultra (45 Mbps, 60 FPS)"
            && config.bitrate_mbps == 45
            && config.target_fps == 60)
            || (config.quality_preset == "Competitive (30 Mbps, 120 FPS)"
                && config.bitrate_mbps == 30
                && config.target_fps == 120)
            || (config.quality_preset == "Balanced (25 Mbps, 60 FPS)"
                && config.bitrate_mbps == 25
                && config.target_fps == 60)
            || (config.quality_preset == "Efficiency (15 Mbps, 60 FPS, HEVC)"
                && config.bitrate_mbps == 15
                && config.target_fps == 60
                && !config.auto_codec
                && config.preferred_codec == core_protocol::VideoCodec::HEVC);

        if !is_preset_match {
            config.quality_preset = "Custom".to_string();
        }
    }

    pub(super) fn draw_host_card(
        &self,
        ui: &mut egui::Ui,
        host: &DiscoveredHost,
        enabled: bool,
    ) -> Option<String> {
        let mut clicked_addr = None;
        let port_valid = host.beacon.control_port != 0;

        theme::card(16.0).show(ui, |ui| {
            let inner_w = ui.available_width();
            ui.set_width(inner_w);
            let render_info = |ui: &mut egui::Ui| {
                ui.horizontal_wrapped(|ui| {
                    ui.add(
                        egui::Label::new(
                            RichText::new(&host.beacon.server_name)
                                .size(16.0)
                                .strong()
                                .color(theme::TEXT),
                        )
                        .wrap(),
                    );
                    draw_status_dot(ui, theme::SUCCESS, 4.0);
                    ui.label(
                        RichText::new("ONLINE")
                            .size(12.0)
                            .strong()
                            .color(theme::SUCCESS),
                    );
                });

                ui.add_space(2.0);

                ui.add(
                    egui::Label::new(
                        RichText::new(format!(
                            "IP: {}  |  Экран: {}x{} @ {} FPS",
                            host.beacon.host_ip,
                            host.beacon.display_width,
                            host.beacon.display_height,
                            host.beacon.max_fps
                        ))
                        .size(14.0)
                        .color(theme::TEXT_DIM),
                    )
                    .wrap(),
                );

                ui.add(
                    egui::Label::new(
                        RichText::new(format!("GPU: {}", host.beacon.gpu_name))
                            .size(14.0)
                            .color(theme::ACCENT_TEXT),
                    )
                    .wrap(),
                );
            };
            let resolve_target = || {
                if !port_valid {
                    return None;
                }
                if let Ok(ip) = host.beacon.host_ip.parse::<IpAddr>() {
                    Some(SocketAddr::new(ip, host.beacon.control_port).to_string())
                } else {
                    let target = format!("{}:{}", host.beacon.host_ip, host.beacon.control_port);
                    normalize_endpoint(&target)
                }
            };
            if inner_w < 360.0 {
                ui.vertical(|ui| {
                    render_info(ui);
                    ui.add_space(8.0);
                    let btn = ui.add_enabled_ui(enabled && port_valid, |ui| {
                        ui.add_sized(
                            [ui.available_width(), 38.0],
                            theme::action_button("Стримить", theme::ACCENT),
                        )
                    });
                    if btn.inner.clicked() {
                        clicked_addr = resolve_target();
                    }
                });
            } else {
                let btn_w = 120.0;
                let text_w = (inner_w - btn_w - 12.0).max(120.0);
                ui.horizontal(|ui| {
                    ui.allocate_ui(egui::vec2(text_w, 0.0), |ui| {
                        ui.set_width(text_w);
                        ui.vertical(render_info);
                    });
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let btn = ui.add_enabled_ui(enabled && port_valid, |ui| {
                            ui.add_sized(
                                [btn_w, 40.0],
                                theme::action_button("Стримить", theme::ACCENT),
                            )
                        });
                        if btn.inner.clicked() {
                            clicked_addr = resolve_target();
                        }
                    });
                });
            }
        });

        clicked_addr
    }
}

type SpeedResult = Result<core_transport::bandwidth::Measurement, String>;
#[derive(Default)]
pub(super) struct SpeedTest {
    worker: Option<tokio::task::JoinHandle<()>>,
    result: Option<tokio::sync::oneshot::Receiver<SpeedResult>>,
    latest: Option<SpeedResult>,
}
impl Drop for SpeedTest {
    fn drop(&mut self) {
        self.cancel();
    }
}
impl SpeedTest {
    pub(super) fn cancel(&mut self) {
        if let Some(task) = self.worker.take() {
            task.abort();
        }
        self.result = None;
        self.latest = None;
    }
    #[cfg(test)]
    pub(super) fn running(&self) -> bool {
        self.result.is_some()
    }
    #[cfg(test)]
    pub(super) fn start_dummy(&mut self, tx: tokio::sync::oneshot::Sender<SpeedResult>) {
        let (_dummy_tx, rx) = tokio::sync::oneshot::channel();
        self.result = Some(rx);
        self.worker = Some(tokio::spawn(async move {
            let _hold = tx;
            std::future::pending::<()>().await;
        }));
    }
    fn start(&mut self, target: String, token: u64) {
        self.cancel();
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.result = Some(rx);
        self.worker = Some(tokio::spawn(async move {
            let measured = tokio::time::timeout(
                std::time::Duration::from_secs(15),
                core_transport::bandwidth::measure(&target, token),
            )
            .await
            .unwrap_or_else(|_| Err("Истекло время проверки".into()));
            let _ = tx.send(measured);
        }));
    }
    fn draw(
        &mut self,
        ui: &mut egui::Ui,
        config: &mut AppConfig,
        endpoint: &str,
        enabled: bool,
    ) -> bool {
        if let Some(rx) = &mut self.result {
            match rx.try_recv() {
                Ok(m) => {
                    self.latest = Some(m);
                    self.result = None;
                    self.worker = None;
                }
                Err(tokio::sync::oneshot::error::TryRecvError::Empty) => {
                    ui.horizontal_wrapped(|ui| {
                        ui.spinner();
                        ui.label("Измеряем скорость от хоста…");
                        if ui.button("Отмена").clicked() {
                            self.cancel();
                            self.latest = Some(Err("Проверка отменена".into()));
                        }
                    });
                    ui.ctx()
                        .request_repaint_after(std::time::Duration::from_millis(100));
                    return false;
                }
                Err(_) => {
                    self.result = None;
                    self.worker = None;
                    self.latest = Some(Err("Проверка прервана".into()));
                }
            }
        }
        let clicked = ui
            .add_enabled(enabled, egui::Button::new("Проверить скорость до хоста"))
            .clicked();
        match self.latest.as_ref() {
            Some(Ok(m)) => {
                ui.label(format!(
                    "От хоста {:.1} Мбит/с · потери {:.1}%",
                    m.mbps, m.loss_percent
                ));
                if ui
                    .button(format!("Установить {} Мбит/с", m.recommended_mbps))
                    .clicked()
                {
                    let profile = config.profile_mut(endpoint);
                    profile.bitrate_mbps = m.recommended_mbps;
                    LauncherUI::mark_custom_if_needed(profile);
                    config.save();
                }
            }
            Some(Err(e)) => {
                ui.label(e);
            }
            None => {}
        }
        clicked
    }
}
