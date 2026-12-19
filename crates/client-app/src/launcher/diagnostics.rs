use super::*;
impl LauncherUI {
    pub(super) fn draw_diagnostics_tab(&mut self, ui: &mut egui::Ui) {
        // Верхняя карточка: система, кодеки и мониторы
        theme::card(theme::CARD_PADDING).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(theme::section_title("Система"));
            ui.add_space(8.0);

            ui.horizontal_wrapped(|ui| {
                ui.label(
                    RichText::new(format!("Локальный IP: {}", self.cached_local_ip))
                        .size(14.0)
                        .color(theme::TEXT),
                );
                ui.separator();
                if let Some(ip) = &self.cached_vpn_ip {
                    ui.label(
                        RichText::new(format!("VPN IP: {ip}"))
                            .size(14.0)
                            .color(theme::SUCCESS),
                    );
                    ui.separator();
                }
                let fs_text = if self.tearing_supported {
                    "DXGI FastSync: Поддерживается"
                } else {
                    "DXGI FastSync: Не поддерживается (VSync)"
                };
                let fs_color = if self.tearing_supported {
                    theme::SUCCESS
                } else {
                    theme::WARNING
                };
                ui.label(RichText::new(fs_text).size(14.0).color(fs_color));
                if let Some(routes) = self.decoder_probe.snapshot() {
                    ui.separator();
                    let codecs = if routes.is_empty() {
                        "не найдены".to_string()
                    } else {
                        routes
                            .iter()
                            .map(|r| format!("{:?}", r.codec))
                            .collect::<Vec<_>>()
                            .join(", ")
                    };
                    ui.label(
                        RichText::new(format!("MFT Декодеры: {}", codecs))
                            .size(14.0)
                            .color(theme::TEXT_DIM),
                    );
                }
            });

            if !self.cached_monitors.is_empty() {
                ui.add_space(6.0);
                let mons: Vec<String> = self
                    .cached_monitors
                    .iter()
                    .map(|(idx, w, h)| format!("#{} ({}x{})", idx, w, h))
                    .collect();
                ui.label(
                    RichText::new(format!("Мониторы: {}", mons.join("  |  ")))
                        .size(14.0)
                        .color(theme::TEXT_DIM),
                );
            }
        });

        ui.add_space(10.0);

        // Панель управления журналом событий
        let logs = crate::log_buffer::snapshot_logs();
        let filter_w = (ui.available_width() - 320.0).clamp(120.0, 220.0);
        ui.horizontal_wrapped(|ui| {
            ui.label(RichText::new("Журнал").size(14.0).color(theme::TEXT_DIM));
            ui.add_space(8.0);
            ui.add(
                egui::TextEdit::singleline(&mut self.log_filter)
                    .desired_width(filter_w)
                    .hint_text("Фильтр"),
            );
            if ui.button("Копировать всё").clicked() {
                let dump = logs
                    .iter()
                    .map(|e| format!("[{}] {}: {}", e.level, e.target, e.message))
                    .collect::<Vec<_>>()
                    .join("\n");
                ui.output_mut(|o| o.copied_text = dump);
            }
            if ui.button("Очистить").clicked() {
                crate::log_buffer::clear_logs();
            }
        });

        ui.add_space(6.0);

        // Область прокрутки логов
        theme::inset(14.0).show(ui, |ui| {
            ui.set_width(ui.available_width());
            egui::ScrollArea::vertical()
                .id_salt("logs")
                .stick_to_bottom(true)
                .max_height(ui.available_height().max(180.0))
                .show(ui, |ui| {
                    let needle = self.log_filter.trim().to_ascii_lowercase();
                    let mut shown = 0usize;
                    for entry in &logs {
                        if !needle.is_empty()
                            && !entry.message.to_ascii_lowercase().contains(&needle)
                            && !entry.target.to_ascii_lowercase().contains(&needle)
                        {
                            continue;
                        }
                        shown += 1;
                        let level_color = match entry.level {
                            tracing::Level::ERROR => theme::DANGER,
                            tracing::Level::WARN => theme::WARNING,
                            tracing::Level::INFO => theme::INFO,
                            _ => theme::TEXT_DIM,
                        };
                        ui.horizontal_wrapped(|ui| {
                            ui.label(
                                RichText::new(format!("[{}]", entry.level))
                                    .size(14.0)
                                    .monospace()
                                    .color(level_color),
                            );
                            ui.label(
                                RichText::new(format!("{}: {}", entry.target, entry.message))
                                    .size(14.0)
                                    .monospace()
                                    .color(theme::TEXT),
                            );
                        });
                    }
                    if shown == 0 {
                        ui.label(
                            RichText::new("Записей нет.")
                                .size(14.0)
                                .color(theme::TEXT_FAINT),
                        );
                    }
                });
        });
    }
}
