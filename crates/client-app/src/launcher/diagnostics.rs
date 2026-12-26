use super::*;
use crate::log_buffer::LogEntry;

fn log_filter(query: &str) -> impl Fn(&LogEntry) -> bool {
    let needle = query.trim().to_lowercase();
    move |entry| {
        needle.is_empty()
            || entry.message.to_lowercase().contains(&needle)
            || entry.target.to_lowercase().contains(&needle)
    }
}

#[test]
fn log_filter_matches_russian_messages_and_mixed_case_targets() {
    let entry = LogEntry {
        level: tracing::Level::ERROR,
        target: "host_server::Захват".into(),
        message: "Ошибка при приёме кадра".into(),
    };
    assert!(log_filter("ошибка")(&entry));
    assert!(log_filter("  ПРИЁМ  ")(&entry));
    assert!(log_filter("SERVER::захват")(&entry));
    assert!(log_filter("  ")(&entry));
    assert!(!log_filter("звук")(&entry));
}

#[derive(Default)]
pub(super) struct LogView {
    snapshot: crate::log_buffer::LogSnapshot,
    query: String,
    layout: (f32, f32),
    rows: Vec<(usize, f32)>,
}

impl LogView {
    pub(super) fn is_empty(&self) -> bool {
        self.snapshot.entries.is_empty()
    }

    fn draw(&mut self, ui: &mut egui::Ui, query: &str) {
        let changed = self.snapshot.refresh();
        self.draw_entries(ui, query, changed);
    }

    fn draw_entries(&mut self, ui: &mut egui::Ui, query: &str, changed: bool) {
        let layout = (ui.available_width(), ui.ctx().pixels_per_point());
        if changed || self.query != query || self.layout != layout {
            self.layout = layout;
            query.clone_into(&mut self.query);
            self.rows.clear();
            let matches = log_filter(query);
            self.rows.extend(
                self.snapshot
                    .entries
                    .iter()
                    .enumerate()
                    .filter(|(_, entry)| matches(entry))
                    .map(|(index, _)| (index, 0.0)),
            );
        }

        if self.rows.is_empty() {
            let message = if self.snapshot.entries.is_empty() {
                "Записей нет."
            } else {
                "Совпадений нет. Измените запрос или очистите поле поиска."
            };
            ui.label(RichText::new(message).size(14.0).color(theme::TEXT_FAINT));
            return;
        }
        for (index, height) in &mut self.rows {
            let size = egui::vec2(layout.0, *height);
            if *height > 0.
                && !ui.is_rect_visible(egui::Rect::from_min_size(ui.next_widget_position(), size))
            {
                ui.allocate_space(size);
                continue;
            }
            let entry = &self.snapshot.entries[*index];
            let level_color = match entry.level {
                tracing::Level::ERROR => theme::DANGER,
                tracing::Level::WARN => theme::WARNING,
                tracing::Level::INFO => theme::INFO,
                _ => theme::TEXT_DIM,
            };
            *height = ui
                .horizontal_wrapped(|ui| {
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
                })
                .response
                .rect
                .height();
        }
    }
}

#[test]
fn cached_log_rows_keep_wrapped_heights_when_scrolling_and_resizing() {
    let ctx = egui::Context::default();
    let mut view = LogView::default();
    for i in 0..40 {
        view.snapshot.entries.push(Arc::new(LogEntry {
            level: tracing::Level::INFO,
            target: "fixture".into(),
            message: if i % 2 == 0 {
                "Ошибка ".repeat(15)
            } else {
                "Кадр".into()
            },
        }));
    }
    let mut draw = |width: f32, top: f32, filter: &str| {
        let mut height = 0.;
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(width, 200.),
            )),
            ..Default::default()
        };
        let _ = ctx.run(input, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                assert!(ui.available_width() <= width);
                ui.set_clip_rect(egui::Rect::from_min_size(
                    egui::pos2(0., top),
                    egui::vec2(width, 150.),
                ));
                let start = ui.next_widget_position().y;
                view.draw_entries(ui, filter, false);
                height = ui.next_widget_position().y - start;
            });
        });
        (height, view.rows.len())
    };
    let (full, count) = draw(520., 0., "");
    assert_eq!(count, 40);
    let (scrolled, _) = draw(520., full / 2., "");
    assert!((scrolled - full).abs() < 1., "{scrolled} vs {full}");
    let (narrow, _) = draw(240., 0., "");
    assert!(narrow > full, "{narrow} vs {full}");
    assert_eq!(draw(240., 0., "ошибка").1, 20);
    assert_eq!(draw(240., 0., "нет совпадений").1, 0);
}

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
        let filter_w = (ui.available_width() - 320.0).clamp(120.0, 220.0);
        ui.horizontal_wrapped(|ui| {
            ui.label(RichText::new("Журнал").size(14.0).color(theme::TEXT_DIM));
            ui.add_space(8.0);
            ui.add(
                egui::TextEdit::singleline(&mut self.log_filter)
                    .desired_width(filter_w)
                    .hint_text("Поиск по журналу"),
            );
            if ui.button("Копировать всё").clicked() {
                let dump = crate::log_buffer::snapshot_logs()
                    .iter()
                    .map(|e| format!("[{}] {}: {}", e.level, e.target, e.message))
                    .collect::<Vec<_>>()
                    .join("\n");
                ui.output_mut(|o| o.copied_text = dump);
            }
            if ui.button("Очистить журнал").clicked() {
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
                    self.logs.draw(ui, &self.log_filter);
                });
        });
    }
}
