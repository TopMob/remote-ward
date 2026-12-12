//! # Remote-Ward Launcher UI
//!
//! Современный интерфейс лаунчера в стиле Parsec / Moonlight на базе egui:
//! - Левая навигационная панель (Подключение, Хост-сервер, Настройки, Диагностика)
//! - Управление качеством стрима до старта (резкость CAS, FastSync/VSync, монитор, звук)
//! - Встроенный просмотрщик логов и диагностики вместо консольного окна CMD
//! - Внутриигровой HUD оверлей (Ctrl+Shift+O)

use crate::config::AppConfig;
use crate::decoder::MftVideoDecoder;
use crate::discovery::{DiscoveredHost, LanDiscovery};
use egui::{Color32, RichText, Rounding, Stroke};
use std::net::{IpAddr, Ipv6Addr, SocketAddr};
use std::time::Instant;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LauncherTab {
    Connect,
    Host,
    Settings,
    Diagnostics,
}

#[derive(Debug, Clone)]
pub enum LauncherAction {
    None,
    Connect(String),
    Disconnect,
    SwitchMonitor,
    ToggleHostServer,
}

#[derive(Debug, Clone)]
pub struct HostLiveInfo {
    pub is_running: bool,
    pub client_addr: Option<SocketAddr>,
    pub public_addr: Option<SocketAddr>,
    pub frames_streamed: u64,
    pub auth_token: u64,
}

pub struct LauncherUI {
    pub active_tab: LauncherTab,
    pub manual_ip_input: String,
    pub auth_token_input: String,
    pub discovery: LanDiscovery,
    pub error_message: Option<String>,
    pub host_server_info: Option<HostLiveInfo>,
    pub show_overlay: bool,
    pub relative_mouse: bool,
    pub connecting_addr: Option<String>,
    pub copied_ip_at: Option<Instant>,
    pub copied_wan_at: Option<Instant>,
    pub copied_vpn_at: Option<Instant>,
    pub copied_token_at: Option<Instant>,
    pub cached_local_ip: String,
    pub cached_vpn_ip: Option<String>,
    pub last_net_refresh: Instant,
    pub cached_monitors: Vec<(usize, u32, u32)>,
    pub cached_codecs: Vec<core_protocol::VideoCodec>,
    pub log_filter: String,
    pub tearing_supported: bool,
}

impl LauncherUI {
    pub fn new(config: &AppConfig) -> Self {
        let cached_monitors = host_server::host_capture::ScreenCaptureSession::enumerate_monitors()
            .unwrap_or_else(|_| vec![(0, 1920, 1080)]);
        let cached_codecs = MftVideoDecoder::supported_codecs();
        Self {
            active_tab: if config.is_host_mode {
                LauncherTab::Host
            } else {
                LauncherTab::Connect
            },
            manual_ip_input: config.last_host_ip.clone(),
            auth_token_input: format!("{:016x}", config.auth_token),
            discovery: LanDiscovery::new(),
            error_message: None,
            host_server_info: None,
            show_overlay: false,
            relative_mouse: true,
            connecting_addr: None,
            copied_ip_at: None,
            copied_wan_at: None,
            copied_vpn_at: None,
            copied_token_at: None,
            cached_local_ip: get_local_ip_string(),
            cached_vpn_ip: get_vpn_ip_string(),
            last_net_refresh: Instant::now(),
            cached_monitors,
            cached_codecs,
            log_filter: String::new(),
            tearing_supported: true,
        }
    }

    /// Подключение системных fallback-шрифтов Windows (Segoe UI / Segoe UI Symbol) без глифов-заглушек
    fn configure_fonts(ctx: &egui::Context) {
        let mut fonts = egui::FontDefinitions::default();

        #[cfg(windows)]
        {
            const WIN_FONTS: [(&str, &str); 2] = [
                ("win_segoe_ui", r"C:\Windows\Fonts\segoeui.ttf"),
                ("win_segoe_sym", r"C:\Windows\Fonts\seguisym.ttf"),
            ];
            for (name, path) in WIN_FONTS {
                if let Ok(bytes) = std::fs::read(path) {
                    fonts
                        .font_data
                        .insert(name.to_owned(), egui::FontData::from_owned(bytes).into());
                    if let Some(prop) = fonts.families.get_mut(&egui::FontFamily::Proportional) {
                        if name == "win_segoe_ui" {
                            prop.insert(0, name.to_owned());
                        } else {
                            prop.push(name.to_owned());
                        }
                    }
                    if name == "win_segoe_sym" {
                        if let Some(mono) = fonts.families.get_mut(&egui::FontFamily::Monospace) {
                            mono.push(name.to_owned());
                        }
                    }
                }
            }
        }

        ctx.set_fonts(fonts);
    }

    /// Настройка визуальной темы Obsidian / Neon Violet
    pub fn setup_theme(ctx: &egui::Context) {
        Self::configure_fonts(ctx);
        let mut visuals = egui::Visuals::dark();
        visuals.override_text_color = Some(Color32::from_rgb(233, 230, 242));
        visuals.panel_fill = Color32::from_rgb(15, 14, 21); // #0c0a14
        visuals.window_fill = Color32::from_rgb(20, 18, 34); // #141222
        visuals.extreme_bg_color = Color32::from_rgb(10, 8, 16);
        visuals.faint_bg_color = Color32::from_rgb(30, 26, 48);

        // Кнопки и поля ввода по умолчанию
        visuals.widgets.inactive.bg_fill = Color32::from_rgb(26, 23, 42);
        visuals.widgets.inactive.bg_stroke = Stroke::new(1.0f32, Color32::from_rgb(54, 48, 71));
        visuals.widgets.inactive.fg_stroke = Stroke::new(1.0f32, Color32::from_rgb(226, 232, 240));
        visuals.widgets.inactive.rounding = Rounding::same(6.0);

        visuals.widgets.hovered.bg_fill = Color32::from_rgb(42, 36, 68);
        visuals.widgets.hovered.bg_stroke = Stroke::new(1.0f32, Color32::from_rgb(100, 77, 157));
        visuals.widgets.hovered.fg_stroke = Stroke::new(1.0f32, Color32::from_rgb(255, 255, 255));
        visuals.widgets.hovered.rounding = Rounding::same(6.0);

        visuals.widgets.active.bg_fill = Color32::from_rgb(100, 77, 157);
        visuals.widgets.active.bg_stroke = Stroke::new(1.0f32, Color32::from_rgb(142, 117, 204));
        visuals.widgets.active.fg_stroke = Stroke::new(1.0f32, Color32::from_rgb(255, 255, 255));
        visuals.widgets.active.rounding = Rounding::same(6.0);

        visuals.selection.bg_fill = Color32::from_rgb(100, 77, 157);
        visuals.selection.stroke = Stroke::new(1.0f32, Color32::from_rgb(167, 139, 250));

        visuals.widgets.inactive.weak_bg_fill = Color32::from_rgba_unmultiplied(151, 132, 195, 32);
        visuals.widgets.hovered.weak_bg_fill = Color32::from_rgba_unmultiplied(151, 132, 195, 55);
        visuals.widgets.active.weak_bg_fill = Color32::from_rgba_unmultiplied(151, 132, 195, 75);
        ctx.set_visuals(visuals);
        ctx.style_mut(|style| {
            for role in [
                egui::TextStyle::Body,
                egui::TextStyle::Button,
                egui::TextStyle::Monospace,
            ] {
                if let Some(font) = style.text_styles.get_mut(&role) {
                    font.size = 15.;
                }
            }
        });
    }

    /// Отрисовка основного окна лаунчера с боковой панелью навигации (Parsec / Moonlight style)
    pub fn draw_launcher(&mut self, ctx: &egui::Context, config: &mut AppConfig) -> LauncherAction {
        let mut action = LauncherAction::None;

        if matches!(
            self.active_tab,
            LauncherTab::Host | LauncherTab::Diagnostics
        ) && self.last_net_refresh.elapsed().as_secs() >= 3
        {
            self.cached_local_ip = get_local_ip_string();
            self.cached_vpn_ip = get_vpn_ip_string();
            self.last_net_refresh = Instant::now();
        }

        let quick_start = self.host_server_info.is_none()
            && self.connecting_addr.is_none()
            && ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::F5));
        if quick_start {
            self.active_tab = LauncherTab::Host;
        }

        egui::SidePanel::left("launcher_nav")
            .resizable(false)
            .exact_width(196.)
            .frame(
                egui::Frame::none()
                    .fill(Color32::from_rgb(20, 18, 29))
                    .inner_margin(egui::Margin::symmetric(14., 28.)),
            )
            .show(ctx, |ui| {
                ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing.y = 8.;
                    for (tab, title) in [
                        (LauncherTab::Connect, "Подключение"),
                        (LauncherTab::Host, "Хост"),
                        (LauncherTab::Settings, "Настройки"),
                        (LauncherTab::Diagnostics, "Диагностика"),
                    ] {
                        let selected = self.active_tab == tab;
                        let (_, rect) = ui.allocate_space(egui::vec2(ui.available_width(), 46.));
                        let response = nav_button(ui, rect, title);
                        if selected || response.hovered() {
                            ui.painter().rect_filled(
                                rect,
                                9.,
                                if selected {
                                    Color32::from_rgba_unmultiplied(126, 99, 183, 41)
                                } else {
                                    Color32::from_rgba_unmultiplied(160, 139, 220, 26)
                                },
                            );
                        }
                        let edge = if selected {
                            115
                        } else if response.hovered() {
                            82
                        } else {
                            41
                        };
                        ui.painter().rect_stroke(
                            rect,
                            9.,
                            Stroke::new(
                                1.0f32,
                                Color32::from_rgba_unmultiplied(177, 154, 219, edge),
                            ),
                        );
                        ui.painter().text(
                            rect.left_center() + egui::vec2(18., 0.),
                            egui::Align2::LEFT_CENTER,
                            title,
                            egui::FontId::proportional(16.),
                            if selected {
                                Color32::WHITE
                            } else {
                                Color32::from_rgb(209, 210, 231)
                            },
                        );
                        if response.clicked() {
                            self.active_tab = tab;
                            if matches!(tab, LauncherTab::Host | LauncherTab::Connect) {
                                config.is_host_mode = tab == LauncherTab::Host;
                                config.save();
                            }
                        }
                    }
                    if self.active_tab != LauncherTab::Host
                        && self.host_server_info.as_ref().is_some_and(|h| h.is_running)
                    {
                        ui.with_layout(egui::Layout::bottom_up(egui::Align::Center), |ui| {
                            ui.colored_label(Color32::from_rgb(133, 188, 168), "Хост активен");
                        });
                    }
                });
            });

        egui::CentralPanel::default()
            .frame(
                egui::Frame::none()
                    .fill(Color32::from_rgb(15, 14, 21))
                    .inner_margin(egui::Margin::symmetric(22.0, 18.0)),
            )
            .show(ctx, |ui| match self.active_tab {
                LauncherTab::Connect => {
                    action = self.draw_client_tab(ui, config);
                }
                LauncherTab::Host => {
                    action = self.draw_host_tab(ui, config);
                }
                LauncherTab::Settings => {
                    self.draw_settings_tab(ui, config);
                }
                LauncherTab::Diagnostics => {
                    self.draw_diagnostics_tab(ui);
                }
            });

        if quick_start {
            LauncherAction::ToggleHostServer
        } else {
            action
        }
    }

    fn draw_client_tab(&mut self, ui: &mut egui::Ui, config: &mut AppConfig) -> LauncherAction {
        let mut action = LauncherAction::None;

        // Показ активного баннера подключения
        if let Some(ref target) = self.connecting_addr {
            egui::Frame::none()
                .fill(Color32::from_rgb(30, 22, 54))
                .stroke(Stroke::new(1.0f32, Color32::from_rgb(142, 117, 204)))
                .rounding(Rounding::same(8.0))
                .inner_margin(12.0)
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.add_space(8.0);
                        ui.label(
                            RichText::new(format!("Подключение к {}…", target))
                                .size(14.0)
                                .color(Color32::from_rgb(216, 180, 254)),
                        );
                    });
                });
            ui.add_space(8.0);
        }

        // Показ сообщения об ошибке
        let mut clear_error = false;
        if let Some(ref err) = self.error_message {
            egui::Frame::none()
                .fill(Color32::from_rgba_premultiplied(127, 29, 29, 60))
                .stroke(Stroke::new(1.0f32, Color32::from_rgb(239, 68, 68)))
                .rounding(Rounding::same(8.0))
                .inner_margin(10.0)
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new("!")
                                .size(14.0)
                                .color(Color32::from_rgb(248, 113, 113)),
                        );
                        ui.label(
                            RichText::new(err)
                                .color(Color32::from_rgb(252, 165, 165))
                                .size(14.0),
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

        let avail_width = ui.available_width();
        let columns = compute_connect_column_widths(avail_width);

        egui::ScrollArea::vertical().show(ui, |ui| {
            if let Some((left_width, right_width)) = columns {
                ui.horizontal_top(|ui| {
                    ui.vertical(|ui| {
                        ui.set_width(left_width);
                        let left_action = self.draw_connect_left_column(ui, config);
                        if !matches!(left_action, LauncherAction::None) {
                            action = left_action;
                        }
                    });

                    ui.add_space(8.0);
                    ui.separator();
                    ui.add_space(8.0);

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
                    ui.add_space(12.0);
                    ui.separator();
                    ui.add_space(12.0);
                    let right_action = self.draw_connect_right_column(ui, config);
                    if !matches!(right_action, LauncherAction::None) {
                        action = right_action;
                    }
                });
            }
        });

        action
    }

    fn ensure_valid_auth_token(&mut self, config: &mut AppConfig) -> bool {
        if let Some(token) = host_server::HostConfig::parse_auth_token_str(&self.auth_token_input) {
            if config.auth_token != token {
                config.auth_token = token;
                config.save();
            }
            true
        } else {
            self.error_message = Some("Проверьте токен доступа хоста".to_string());
            false
        }
    }

    fn draw_connect_left_column(
        &mut self,
        ui: &mut egui::Ui,
        config: &mut AppConfig,
    ) -> LauncherAction {
        let mut action = LauncherAction::None;

        ui.add_space(12.);
        ui.label(RichText::new("В сети").size(21.));
        ui.add_space(14.);
        let discovered = self.discovery.get_active_hosts();
        if discovered.is_empty() {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label("Поиск компьютеров…");
            });
        } else {
            for host in discovered {
                let card_res = self.draw_host_card(ui, &host);
                if let Some(target_addr) = card_res {
                    if self.ensure_valid_auth_token(config) {
                        config.record_ip(&host.beacon.host_ip);
                        action = LauncherAction::Connect(target_addr);
                    }
                }
                ui.add_space(8.0);
            }
        }

        action
    }
    fn draw_connect_right_column(
        &mut self,
        ui: &mut egui::Ui,
        config: &mut AppConfig,
    ) -> LauncherAction {
        let mut action = LauncherAction::None;
        ui.add_space(12.);
        egui::Frame::none()
            .fill(Color32::from_rgba_unmultiplied(34, 30, 45, 154))
            .rounding(14.)
            .inner_margin(22.)
            .show(ui, |ui| {
                let w = ui.available_width();
                ui.spacing_mut().item_spacing.y = 10.;
                ui.label(RichText::new("По адресу").size(21.));
                ui.add_space(8.);
                ui.label("Адрес компьютера");
                let addr = ui.add_sized(
                    [w, 38.],
                    egui::TextEdit::singleline(&mut self.manual_ip_input)
                        .hint_text("IP или имя хоста")
                        .vertical_align(egui::Align::Center),
                );
                ui.label("Токен доступа");
                let token = ui.add_sized(
                    [w, 38.],
                    egui::TextEdit::singleline(&mut self.auth_token_input)
                        .font(egui::TextStyle::Monospace)
                        .vertical_align(egui::Align::Center),
                );
                if token.changed() {
                    if let Some(value) =
                        host_server::HostConfig::parse_auth_token_str(&self.auth_token_input)
                    {
                        if config.auth_token != value {
                            config.auth_token = value;
                            config.save();
                        }
                    }
                }
                ui.add_space(6.);
                let enter = (addr.lost_focus() || token.lost_focus())
                    && ui.input(|i| i.key_pressed(egui::Key::Enter));
                let submit = ui.add_sized(
                    [w, 44.],
                    egui::Button::new(RichText::new("Подключиться").size(16.))
                        .fill(Color32::from_rgba_unmultiplied(98, 76, 151, 158))
                        .stroke(Stroke::new(
                            1.0f32,
                            Color32::from_rgba_unmultiplied(171, 146, 216, 92),
                        )),
                );
                if (submit.clicked() || enter) && self.connecting_addr.is_none() {
                    if let Some(target) = self.parse_manual_endpoint() {
                        if self.ensure_valid_auth_token(config) {
                            config.record_ip(&self.manual_ip_input);
                            action = LauncherAction::Connect(target);
                        }
                    } else {
                        self.error_message = Some("Проверьте адрес компьютера".into());
                    }
                }
                if !config.recent_ips.is_empty() {
                    ui.add_space(6.);
                    ui.horizontal_wrapped(|ui| {
                        ui.label("Недавние");
                        for ip in &config.recent_ips {
                            if ui.button(ip.as_str()).clicked() {
                                self.manual_ip_input = ip.clone();
                            }
                        }
                    });
                }
            });
        action
    }

    fn mark_custom_if_needed(config: &mut AppConfig) {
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
                && config.preferred_codec == core_protocol::VideoCodec::HEVC);

        if !is_preset_match {
            config.quality_preset = "Custom".to_string();
        }
    }

    fn draw_host_card(&self, ui: &mut egui::Ui, host: &DiscoveredHost) -> Option<String> {
        let mut clicked_addr = None;

        egui::Frame::none()
            .fill(Color32::from_rgb(22, 20, 36))
            .stroke(Stroke::new(1.0f32, Color32::from_rgb(54, 48, 71)))
            .rounding(Rounding::same(8.0))
            .inner_margin(12.0)
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    // Иконка и имя хоста
                    ui.vertical(|ui| {
                        ui.horizontal_wrapped(|ui| {
                            ui.label(
                                RichText::new(&host.beacon.server_name)
                                    .size(14.0)
                                    .color(Color32::from_rgb(233, 230, 242)),
                            );
                            draw_status_dot(ui, Color32::from_rgb(133, 188, 168), 4.0);
                            ui.label(
                                RichText::new("ONLINE")
                                    .size(14.0)
                                    .color(Color32::from_rgb(133, 188, 168)),
                            );
                        });

                        ui.add_space(2.0);

                        ui.label(
                            RichText::new(format!(
                                "IP: {}  |  Экран: {}x{} @ {} FPS",
                                host.beacon.host_ip,
                                host.beacon.display_width,
                                host.beacon.display_height,
                                host.beacon.max_fps
                            ))
                            .size(14.0)
                            .color(Color32::from_rgb(195, 190, 211)),
                        );

                        ui.label(
                            RichText::new(format!("GPU: {}", host.beacon.gpu_name))
                                .size(14.0)
                                .color(Color32::from_rgb(167, 139, 250)),
                        );
                    });

                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let btn = ui.add_sized(
                            [110.0, 34.0],
                            egui::Button::new(
                                RichText::new("Стримить").size(14.0).color(Color32::WHITE),
                            )
                            .fill(Color32::from_rgb(100, 77, 157)),
                        );
                        if btn.clicked() {
                            if let Ok(ip) = host.beacon.host_ip.parse::<IpAddr>() {
                                clicked_addr =
                                    Some(SocketAddr::new(ip, host.beacon.control_port).to_string());
                            } else {
                                let target =
                                    format!("{}:{}", host.beacon.host_ip, host.beacon.control_port);
                                clicked_addr = normalize_endpoint(&target);
                            }
                        }
                    });
                });
            });

        clicked_addr
    }

    fn draw_host_tab(&mut self, ui: &mut egui::Ui, config: &mut AppConfig) -> LauncherAction {
        let mut action = LauncherAction::None;
        let card_width = (ui.available_width() - 48.0).clamp(280.0, 620.0);

        egui::ScrollArea::vertical().show(ui, |ui| {
            ui.vertical_centered(|ui| {
                ui.add_space(16.0);

                // Карточка управления хост-сервером
                egui::Frame::none()
                    .fill(Color32::from_rgba_unmultiplied(34, 30, 45, 154))
                    .stroke(Stroke::new(1.0f32, Color32::from_rgb(54, 48, 71)))
                    .rounding(Rounding::same(10.0))
                    .inner_margin(24.0)
                    .show(ui, |ui| {
                        ui.set_width(card_width);

                        // 1. Статус службы
                        let is_running =
                            self.host_server_info.as_ref().is_some_and(|i| i.is_running);
                        let client_opt = self.host_server_info.as_ref().and_then(|i| i.client_addr);
                        let frames = self
                            .host_server_info
                            .as_ref()
                            .map_or(0, |i| i.frames_streamed);

                        ui.horizontal_wrapped(|ui| {
                            ui.label(
                                RichText::new("Хост")
                                    .size(14.0)
                                    .color(Color32::from_rgb(195, 190, 211)),
                            );
                            if !is_running {
                                let c = Color32::from_rgb(195, 190, 211);
                                draw_status_dot(ui, c, 4.5);
                                ui.label(RichText::new("Остановлен").size(14.0).color(c));
                            } else if let Some(client_ip) = client_opt {
                                let c = Color32::from_rgb(96, 165, 250);
                                draw_status_dot(ui, c, 4.5);
                                ui.label(
                                    RichText::new(format!("Подключён {}", client_ip))
                                        .size(14.0)
                                        .color(c),
                                );
                            } else {
                                let c = Color32::from_rgb(133, 188, 168);
                                draw_status_dot(ui, c, 4.5);
                                ui.label(RichText::new("Ожидание подключения").size(14.0).color(c));
                            }
                        });

                        ui.add_space(14.0);

                        // 2. Кнопка Запуска / Остановки хоста
                        if !is_running {
                            let start_btn = ui.add_sized(
                                [ui.available_width(), 44.0],
                                egui::Button::new(
                                    RichText::new("Запустить хост    F5")
                                        .size(15.0)
                                        .color(Color32::WHITE),
                                )
                                .fill(Color32::from_rgba_unmultiplied(47, 105, 91, 126))
                                .stroke(Stroke::new(
                                    1.0f32,
                                    Color32::from_rgba_unmultiplied(117, 184, 159, 84),
                                )),
                            );
                            highlight_focus(ui, &start_btn);
                            if start_btn.clicked() {
                                action = LauncherAction::ToggleHostServer;
                            }
                        } else {
                            let stop_btn = ui.add_sized(
                                [ui.available_width(), 44.0],
                                egui::Button::new(
                                    RichText::new("Остановить хост")
                                        .size(15.0)
                                        .color(Color32::WHITE),
                                )
                                .fill(Color32::from_rgba_unmultiplied(123, 53, 78, 136))
                                .stroke(Stroke::new(
                                    1.0f32,
                                    Color32::from_rgba_unmultiplied(209, 113, 144, 84),
                                )),
                            );
                            highlight_focus(ui, &stop_btn);
                            if stop_btn.clicked() {
                                action = LauncherAction::ToggleHostServer;
                            }
                        }

                        ui.add_space(16.0);
                        ui.separator();
                        ui.add_space(14.0);

                        // 3. Сетевые адреса и токен доступа хоста
                        let formatted_endpoint = format!("{}:48001", self.cached_local_ip);
                        ui.horizontal_wrapped(|ui| {
                            ui.label(
                                RichText::new("Локальная сеть")
                                    .size(14.0)
                                    .color(Color32::from_rgb(195, 190, 211)),
                            );
                            ui.label(
                                RichText::new(&formatted_endpoint)
                                    .size(14.0)
                                    .color(Color32::from_rgb(233, 230, 242)),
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

                        ui.add_space(6.0);
                        if let Some(ref vpn_ip) = self.cached_vpn_ip {
                            let vpn_endpoint = format!("{}:48001", vpn_ip);
                            ui.horizontal_wrapped(|ui| {
                                ui.label(
                                    RichText::new("VPN")
                                        .size(14.0)
                                        .color(Color32::from_rgb(195, 190, 211)),
                                );
                                ui.label(
                                    RichText::new(&vpn_endpoint)
                                        .size(14.0)
                                        .color(Color32::from_rgb(133, 188, 168)),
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
                            if let Some(wan_addr) =
                                self.host_server_info.as_ref().and_then(|i| i.public_addr)
                            {
                                let wan_str = wan_addr.to_string();
                                ui.add_space(6.0);
                                ui.horizontal_wrapped(|ui| {
                                    ui.label(
                                        RichText::new("Внешний адрес")
                                            .size(14.0)
                                            .color(Color32::from_rgb(195, 190, 211)),
                                    );
                                    ui.label(
                                        RichText::new(&wan_str)
                                            .size(14.0)
                                            .color(Color32::from_rgb(193, 173, 235)),
                                    );
                                    let copied = self
                                        .copied_wan_at
                                        .is_some_and(|t| t.elapsed().as_secs_f32() < 2.0);
                                    let label = if copied {
                                        "Скопировано!"
                                    } else {
                                        "Копировать"
                                    };
                                    if ui.button(RichText::new(label).size(14.0)).clicked() {
                                        ui.output_mut(|o| o.copied_text = wan_str.clone());
                                        self.copied_wan_at = Some(Instant::now());
                                    }
                                });
                            }

                            ui.add_space(6.0);
                            ui.horizontal_wrapped(|ui| {
                                ui.label(
                                    RichText::new(format!("Передано кадров: {}", frames))
                                        .size(14.0)
                                        .color(Color32::from_rgb(193, 173, 235)),
                                );
                            });
                        }

                        ui.add_space(8.0);
                        let active_token = self
                            .host_server_info
                            .as_ref()
                            .filter(|i| i.is_running && i.auth_token != 0)
                            .map_or(config.auth_token, |i| i.auth_token);
                        let token_hex = format!("{:016x}", active_token);
                        ui.horizontal_wrapped(|ui| {
                            ui.label(
                                RichText::new("Токен доступа")
                                    .size(14.0)
                                    .color(Color32::from_rgb(195, 190, 211)),
                            );
                            ui.label(
                                RichText::new(&token_hex)
                                    .size(14.0)
                                    .monospace()
                                    .color(Color32::from_rgb(197, 181, 222)),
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
                        ui.horizontal(|ui| {
                            ui.label(
                                RichText::new("Экран")
                                    .size(14.0)
                                    .color(Color32::from_rgb(195, 190, 211)),
                            );
                            let selected_label = self
                                .cached_monitors
                                .iter()
                                .find(|(idx, _, _)| *idx as u32 == config.selected_monitor)
                                .map(|(idx, w, h)| format!("Монитор #{} ({}x{})", idx, w, h))
                                .unwrap_or_else(|| format!("Монитор #{}", config.selected_monitor));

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
            });
        });

        action
    }

    fn draw_settings_tab(&mut self, ui: &mut egui::Ui, config: &mut AppConfig) {
        let two_cols = ui.available_width() >= 600.0;
        egui::ScrollArea::vertical().show(ui, |ui| {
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
        });
    }

    fn draw_settings_video_card(&self, ui: &mut egui::Ui, config: &mut AppConfig) {
        egui::Frame::none()
            .fill(Color32::from_rgba_unmultiplied(34, 30, 45, 154))
            .stroke(Stroke::new(1.0f32, Color32::from_rgb(54, 48, 71)))
            .rounding(Rounding::same(10.0))
            .inner_margin(16.0)
            .show(ui, |ui| {
                ui.label(
                    RichText::new("Видео")
                        .size(14.0)
                        .color(Color32::from_rgb(193, 173, 235)),
                );
                ui.add_space(10.0);

                let previous_preset = config.quality_preset.clone();
                egui::ComboBox::from_id_salt("settings_preset")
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

                ui.horizontal(|ui| {
                    ui.label(RichText::new("Кодек:").color(Color32::from_rgb(203, 213, 225)));
                    let is_h264 = config.preferred_codec == core_protocol::VideoCodec::H264;
                    if ui.selectable_label(is_h264, "H.264 (NVENC)").clicked() {
                        config.preferred_codec = core_protocol::VideoCodec::H264;
                        Self::mark_custom_if_needed(config);
                        config.save();
                    }
                    let is_hevc = config.preferred_codec == core_protocol::VideoCodec::HEVC;
                    if ui.selectable_label(is_hevc, "HEVC / H.265").clicked() {
                        config.preferred_codec = core_protocol::VideoCodec::HEVC;
                        Self::mark_custom_if_needed(config);
                        config.save();
                    }
                });

                ui.add_space(10.0);

                ui.horizontal(|ui| {
                    ui.label("Битрейт:");
                    let resp = ui.add(
                        egui::Slider::new(&mut config.bitrate_mbps, 5..=100).suffix(" Мбит/с"),
                    );
                    if resp.changed() {
                        Self::mark_custom_if_needed(config);
                    }
                    if resp.drag_stopped() || resp.lost_focus() {
                        config.save();
                    }
                });

                ui.add_space(8.0);

                ui.horizontal(|ui| {
                    ui.label("FPS:");
                    for fps in [60, 90, 120, 144] {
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
            });
    }

    fn draw_settings_render_card(&self, ui: &mut egui::Ui, config: &mut AppConfig) {
        egui::Frame::none()
            .fill(Color32::from_rgba_unmultiplied(34, 30, 45, 154))
            .stroke(Stroke::new(1.0f32, Color32::from_rgb(54, 48, 71)))
            .rounding(Rounding::same(10.0))
            .inner_margin(16.0)
            .show(ui, |ui| {
                ui.label(
                    RichText::new("Вывод")
                        .size(14.0)
                        .color(Color32::from_rgb(193, 173, 235)),
                );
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

                ui.horizontal(|ui| {
                    ui.label("CAS резкость:");
                    let resp = ui.add(
                        egui::Slider::new(&mut config.cas_sharpening, 0.0..=1.0)
                            .custom_formatter(|v, _| format!("{:.0}%", v * 100.0)),
                    );
                    if resp.drag_stopped() || resp.lost_focus() {
                        config.save();
                    }
                });

                ui.add_space(8.0);
                ui.separator();
                ui.add_space(8.0);

                if ui
                    .checkbox(&mut config.audio_enabled, "Передавать звук")
                    .changed()
                {
                    config.save();
                }
            });
    }

    fn draw_diagnostics_tab(&mut self, ui: &mut egui::Ui) {
        // Верхняя карточка: система, кодеки и мониторы
        egui::Frame::none()
            .fill(Color32::from_rgba_unmultiplied(34, 30, 45, 154))
            .stroke(Stroke::new(1.0f32, Color32::from_rgb(54, 48, 71)))
            .rounding(Rounding::same(10.0))
            .inner_margin(14.0)
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new("Система")
                            .size(14.0)
                            .color(Color32::from_rgb(193, 173, 235)),
                    );
                });
                ui.add_space(8.0);

                ui.horizontal_wrapped(|ui| {
                    ui.label(
                        RichText::new(format!("Локальный IP: {}", self.cached_local_ip))
                            .size(14.0)
                            .color(Color32::from_rgb(226, 232, 240)),
                    );
                    ui.separator();
                    let (vpn_text, vpn_color) = match self.cached_vpn_ip {
                        Some(ref ip) => (
                            format!("VPN / Tailscale IP: {}", ip),
                            Color32::from_rgb(133, 188, 168),
                        ),
                        None => (
                            "VPN / Tailscale IP: не обнаружен".to_string(),
                            Color32::from_rgb(195, 190, 211),
                        ),
                    };
                    ui.label(RichText::new(vpn_text).size(14.0).color(vpn_color));
                    ui.separator();
                    let fs_text = if self.tearing_supported {
                        "DXGI FastSync: Поддерживается"
                    } else {
                        "DXGI FastSync: Не поддерживается (VSync)"
                    };
                    let fs_color = if self.tearing_supported {
                        Color32::from_rgb(133, 188, 168)
                    } else {
                        Color32::from_rgb(251, 191, 36)
                    };
                    ui.label(RichText::new(fs_text).size(14.0).color(fs_color));
                    ui.separator();
                    let codecs_str = if self.cached_codecs.is_empty() {
                        "не найдены".to_string()
                    } else {
                        self.cached_codecs
                            .iter()
                            .map(|c| format!("{:?}", c))
                            .collect::<Vec<_>>()
                            .join(", ")
                    };
                    ui.label(
                        RichText::new(format!("MFT Декодеры: {}", codecs_str))
                            .size(14.0)
                            .color(Color32::from_rgb(195, 190, 211)),
                    );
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
                            .color(Color32::from_rgb(195, 190, 211)),
                    );
                }
            });

        ui.add_space(10.0);

        // Панель управления журналом событий
        let logs = crate::log_buffer::snapshot_logs();
        let filter_w = (ui.available_width() - 320.0).clamp(120.0, 220.0);
        ui.horizontal_wrapped(|ui| {
            ui.label(
                RichText::new("Журнал")
                    .size(14.0)
                    .color(Color32::from_rgb(195, 190, 211)),
            );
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
        egui::Frame::none()
            .fill(Color32::from_rgb(12, 11, 20))
            .stroke(Stroke::new(1.0f32, Color32::from_rgb(40, 35, 68)))
            .rounding(Rounding::same(8.0))
            .inner_margin(10.0)
            .show(ui, |ui| {
                egui::ScrollArea::vertical()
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
                                tracing::Level::ERROR => Color32::from_rgb(248, 113, 113),
                                tracing::Level::WARN => Color32::from_rgb(251, 191, 36),
                                tracing::Level::INFO => Color32::from_rgb(96, 165, 250),
                                _ => Color32::from_rgb(195, 190, 211),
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
                                        .color(Color32::from_rgb(203, 213, 225)),
                                );
                            });
                        }
                        if shown == 0 {
                            ui.label(
                                RichText::new("Записей нет.")
                                    .size(14.0)
                                    .color(Color32::from_rgb(100, 116, 139)),
                            );
                        }
                    });
            });
    }

    /// Отрисовка внутриигрового HUD оверлея поверх видеотрансляции
    pub(crate) fn draw_in_stream_hud(
        &mut self,
        ctx: &egui::Context,
        rtt_ms: f32,
        fps: u32,
        decode_ms: f64,
        bitrate_mbps: f32,
    ) -> LauncherAction {
        let mut action = LauncherAction::None;

        egui::Area::new(egui::Id::new("in_stream_hud"))
            .fixed_pos([20.0, 20.0])
            .show(ctx, |ui| {
                egui::Frame::none()
                    .fill(Color32::from_rgba_premultiplied(14, 12, 24, 230))
                    .stroke(Stroke::new(1.0f32, Color32::from_rgb(124, 58, 237)))
                    .rounding(Rounding::same(8.0))
                    .inner_margin(12.0)
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            let live_color = Color32::from_rgb(52, 211, 153);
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
                                    .color(Color32::from_rgb(192, 132, 252)),
                            );

                            ui.add_space(12.0);

                            if ui
                                .button(RichText::new("Монитор (F8)").size(11.0))
                                .clicked()
                            {
                                action = LauncherAction::SwitchMonitor;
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
                                .fill(Color32::from_rgb(220, 38, 38)),
                            );
                            if disc_btn.clicked() {
                                action = LauncherAction::Disconnect;
                            }
                        });
                        ui.separator();
                        ui.checkbox(&mut self.relative_mouse, "Игровая мышь (Raw Input)")
                            .on_hover_text("Для рабочего стола отключите режим. Изменение вступит в силу после закрытия HUD.");
                    });
            });

        action
    }

    /// Неблокирующая проверка синтаксиса и нормализация адреса (`ip`, `ip:port`, `[ipv6]:port`, `hostname[:port]`)
    pub fn parse_manual_endpoint(&self) -> Option<String> {
        normalize_endpoint(&self.manual_ip_input)
    }
}

fn nav_button(ui: &egui::Ui, rect: egui::Rect, title: &str) -> egui::Response {
    let resp = ui.interact(
        rect,
        ui.make_persistent_id(("navigation", title)),
        egui::Sense::click(),
    );
    highlight_focus(ui, &resp);
    resp
}

fn highlight_focus(ui: &egui::Ui, response: &egui::Response) {
    if response.has_focus() {
        response.scroll_to_me(None);
        ui.painter().rect_stroke(
            response.rect.expand(2.0),
            8.0,
            Stroke::new(2.0_f32, Color32::from_rgb(125, 211, 252)),
        );
    }
}

fn is_valid_hostname(host: &str) -> bool {
    if host.is_empty() || host.len() > 253 {
        return false;
    }
    if !host.bytes().any(|b| b.is_ascii_alphabetic()) {
        return false;
    }
    host.split('.').all(|label| {
        !label.is_empty()
            && label.len() <= 63
            && !label.starts_with('-')
            && !label.ends_with('-')
            && label
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-')
    })
}

/// Проверяет синтаксис адреса и нормализует его к виду `host:port` без блокирующего DNS-запроса.
pub fn normalize_endpoint(raw: &str) -> Option<String> {
    let input = raw.trim();
    if input.is_empty() || input.bytes().any(|b| b.is_ascii_whitespace()) {
        return None;
    }

    if let Ok(addr) = input.parse::<SocketAddr>() {
        return (addr.port() != 0).then(|| addr.to_string());
    }

    if let Ok(ip) = input.parse::<IpAddr>() {
        return Some(SocketAddr::new(ip, 48001).to_string());
    }

    if let Some(inner) = input.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
        let ipv6 = inner.parse::<Ipv6Addr>().ok()?;
        return Some(SocketAddr::new(IpAddr::V6(ipv6), 48001).to_string());
    }
    if input.starts_with('[') {
        return None;
    }

    let (host, port) = match input.split_once(':') {
        Some((h, port_str)) => {
            if port_str.contains(':') {
                return None;
            }
            let port: u16 = port_str.parse().ok()?;
            if port == 0 {
                return None;
            }
            (h, port)
        }
        None => (input, 48001),
    };

    is_valid_hostname(host).then(|| format!("{}:{}", host, port))
}

fn draw_status_dot(ui: &mut egui::Ui, color: Color32, radius: f32) {
    let diameter = radius * 2.0;
    let (rect, _) = ui.allocate_exact_size(egui::vec2(diameter, diameter), egui::Sense::hover());
    ui.painter().circle_filled(rect.center(), radius, color);
}

pub(crate) fn compute_connect_column_widths(avail_width: f32) -> Option<(f32, f32)> {
    if avail_width < 600.0 {
        return None;
    }
    const COL_GAP: f32 = 48.0;
    let usable = (avail_width - COL_GAP).max(0.0);
    let mut left = (usable * 0.56).floor().clamp(260.0, 560.0);
    let right = (usable - left).floor().max(220.0);
    if left + right > usable {
        left = (usable - right).floor().max(220.0);
    }
    Some((left, right))
}

fn get_local_ip_string() -> String {
    core_transport::get_local_ip()
        .map(|ip| ip.to_string())
        .unwrap_or_else(|| "127.0.0.1".to_string())
}

fn get_vpn_ip_string() -> Option<String> {
    core_transport::get_vpn_ip().map(|ip| ip.to_string())
}

#[cfg(test)]
mod tests {
    use super::{compute_connect_column_widths, normalize_endpoint};

    #[tokio::test]
    async fn launcher_tabs_fit_supported_widths() {
        use super::{AppConfig, LauncherAction, LauncherTab, LauncherUI};
        let ctx = egui::Context::default();
        LauncherUI::setup_theme(&ctx);
        let mut config = AppConfig::default();
        let mut launcher = LauncherUI::new(&config);
        for size in [egui::vec2(880., 580.), egui::vec2(1080., 700.)] {
            for tab in [
                LauncherTab::Connect,
                LauncherTab::Host,
                LauncherTab::Settings,
                LauncherTab::Diagnostics,
            ] {
                launcher.active_tab = tab;
                let output = ctx.run(
                    egui::RawInput {
                        screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, size)),
                        ..Default::default()
                    },
                    |ctx| {
                        assert!(matches!(
                            launcher.draw_launcher(ctx, &mut config),
                            LauncherAction::None
                        ));
                        assert!(
                            ctx.used_rect().width() <= size.x + 1.,
                            "{tab:?} {:?}",
                            ctx.used_rect()
                        );
                    },
                );
                assert!(!output.shapes.is_empty());
            }
        }
    }

    #[test]
    fn normalize_endpoint_handles_ip_ipv6_and_hostnames() {
        assert_eq!(
            normalize_endpoint("192.168.1.4"),
            Some("192.168.1.4:48001".to_string())
        );
        assert_eq!(
            normalize_endpoint("192.168.1.4:49000"),
            Some("192.168.1.4:49000".to_string())
        );
        assert_eq!(normalize_endpoint("::1"), Some("[::1]:48001".to_string()));
        assert_eq!(normalize_endpoint("[::1]"), Some("[::1]:48001".to_string()));
        assert_eq!(
            normalize_endpoint("[::1]:48005"),
            Some("[::1]:48005".to_string())
        );
        assert_eq!(
            normalize_endpoint("localhost"),
            Some("localhost:48001".to_string())
        );
        assert_eq!(
            normalize_endpoint("gaming-pc.local:48002"),
            Some("gaming-pc.local:48002".to_string())
        );

        assert_eq!(normalize_endpoint(""), None);
        assert_eq!(normalize_endpoint("192.168.1"), None);
        assert_eq!(normalize_endpoint("192.168.1.4:0"), None);
        assert_eq!(normalize_endpoint("[::1]:0"), None);
        assert_eq!(normalize_endpoint("bad host"), None);
        assert_eq!(normalize_endpoint("http://host"), None);
        assert_eq!(normalize_endpoint("-invalid.host"), None);
    }

    #[test]
    fn compute_connect_column_widths_fits_within_available_width() {
        assert_eq!(compute_connect_column_widths(480.0), None);
        assert_eq!(compute_connect_column_widths(599.0), None);

        for width in [600.0, 604.0, 664.0, 880.0, 1080.0, 1400.0] {
            let (left, right) = compute_connect_column_widths(width)
                .expect("ширина >= 600 должна использовать 2 колонки");
            assert!(left >= 220.0, "left width too small for {}", width);
            assert!(right >= 220.0, "right width too small for {}", width);
            assert!(
                left + right + 32.0 <= width + 0.5,
                "columns overflowed width {}: left={}, right={}",
                width,
                left,
                right
            );
        }
    }

    #[test]
    fn auth_token_hex_roundtrip_with_host_config_parser() {
        let token: u64 = 0x0a1b_2c3d_4e5f_6789;
        let hex = format!("{:016x}", token);
        assert_eq!(
            host_server::HostConfig::parse_auth_token_str(&hex),
            Some(token)
        );
        assert_eq!(host_server::HostConfig::parse_auth_token_str("0"), None);
        assert_eq!(
            host_server::HostConfig::parse_auth_token_str("invalid-token"),
            None
        );
    }
}

#[cfg(test)]
mod navigation_tests {
    use super::*;
    #[test]
    fn tab_and_enter_activate_host_without_os_input() {
        let ctx = egui::Context::default();
        let frame = |key: Option<egui::Key>, shift: bool| {
            let modifiers = egui::Modifiers {
                shift,
                ..Default::default()
            };
            let mut input = egui::RawInput {
                modifiers,
                ..Default::default()
            };
            if let Some(key) = key {
                for pressed in [true, false] {
                    input.events.push(egui::Event::Key {
                        key,
                        physical_key: None,
                        pressed,
                        repeat: false,
                        modifiers,
                    });
                }
            }
            let mut result = (None, false);
            let _ = ctx.run(input, |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    for title in ["Client", "Host"] {
                        let (_, rect) = ui.allocate_space(egui::vec2(100.0, 32.0));
                        let response = nav_button(ui, rect, title);
                        if response.has_focus() {
                            result.0 = Some(title);
                        }
                        if title == "Host" {
                            result.1 = response.clicked();
                        }
                    }
                });
            });
            result
        };
        frame(None, false);
        assert_eq!(frame(Some(egui::Key::Tab), false).0, Some("Client"));
        assert_eq!(frame(Some(egui::Key::Tab), false).0, Some("Host"));
        assert!(frame(Some(egui::Key::Enter), false).1);
        frame(Some(egui::Key::Tab), true);
        assert_eq!(frame(None, false).0, Some("Client"));
    }
}
