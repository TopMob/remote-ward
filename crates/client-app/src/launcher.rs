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
    HostStartMenu,
    HostTaskSwitch,
    TestLocalTaskSwitch,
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
    pub keyboard_test_result: Option<String>,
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
            keyboard_test_result: None,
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
                        prop.push(name.to_owned());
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
        visuals.override_text_color = Some(Color32::from_rgb(248, 250, 252));
        visuals.panel_fill = Color32::from_rgb(12, 10, 20); // #0c0a14
        visuals.window_fill = Color32::from_rgb(20, 18, 34); // #141222
        visuals.extreme_bg_color = Color32::from_rgb(10, 8, 16);
        visuals.faint_bg_color = Color32::from_rgb(30, 26, 48);

        // Кнопки и поля ввода по умолчанию
        visuals.widgets.inactive.bg_fill = Color32::from_rgb(26, 23, 42);
        visuals.widgets.inactive.bg_stroke = Stroke::new(1.0f32, Color32::from_rgb(46, 41, 78));
        visuals.widgets.inactive.fg_stroke = Stroke::new(1.0f32, Color32::from_rgb(226, 232, 240));
        visuals.widgets.inactive.rounding = Rounding::same(6.0);

        visuals.widgets.hovered.bg_fill = Color32::from_rgb(42, 36, 68);
        visuals.widgets.hovered.bg_stroke = Stroke::new(1.0f32, Color32::from_rgb(124, 58, 237));
        visuals.widgets.hovered.fg_stroke = Stroke::new(1.0f32, Color32::from_rgb(255, 255, 255));
        visuals.widgets.hovered.rounding = Rounding::same(6.0);

        visuals.widgets.active.bg_fill = Color32::from_rgb(124, 58, 237);
        visuals.widgets.active.bg_stroke = Stroke::new(1.0f32, Color32::from_rgb(139, 92, 246));
        visuals.widgets.active.fg_stroke = Stroke::new(1.0f32, Color32::from_rgb(255, 255, 255));
        visuals.widgets.active.rounding = Rounding::same(6.0);

        visuals.selection.bg_fill = Color32::from_rgb(124, 58, 237);
        visuals.selection.stroke = Stroke::new(1.0f32, Color32::from_rgb(167, 139, 250));

        ctx.set_visuals(visuals);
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
        let is_hosting = self.host_server_info.as_ref().is_some_and(|i| i.is_running);
        let has_client = self
            .host_server_info
            .as_ref()
            .is_some_and(|i| i.client_addr.is_some());

        egui::SidePanel::left("rw_sidebar")
            .resizable(false)
            .exact_width(216.0)
            .frame(
                egui::Frame::none()
                    .fill(Color32::from_rgb(16, 13, 27))
                    .stroke(Stroke::new(1.0_f32, Color32::from_rgb(36, 31, 58)))
                    .inner_margin(egui::Margin::symmetric(14.0, 16.0)),
            )
            .show(ctx, |ui| {
                ui.label(
                    RichText::new("REMOTE-WARD")
                        .size(18.0)
                        .strong()
                        .color(Color32::WHITE),
                );
                ui.add_space(2.0);
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new("v0.1.0")
                            .size(10.5)
                            .color(Color32::from_rgb(148, 163, 184)),
                    );
                    ui.label(
                        RichText::new("ULTRA LOW LATENCY")
                            .size(10.0)
                            .strong()
                            .color(Color32::from_rgb(167, 139, 250)),
                    );
                });

                ui.add_space(12.0);

                // Живой статус системы
                let (status_text, status_color) = if self.connecting_addr.is_some() {
                    ("ПОДКЛЮЧЕНИЕ...", Color32::from_rgb(250, 204, 21))
                } else if has_client {
                    ("СТРИМИНГ ХОСТА", Color32::from_rgb(96, 165, 250))
                } else if is_hosting {
                    ("ХОСТ АКТИВЕН", Color32::from_rgb(52, 211, 153))
                } else {
                    ("ГОТОВ К РАБОТЕ", Color32::from_rgb(52, 211, 153))
                };

                egui::Frame::none()
                    .fill(Color32::from_rgb(24, 20, 40))
                    .stroke(Stroke::new(1.0_f32, Color32::from_rgb(46, 41, 78)))
                    .rounding(Rounding::same(6.0))
                    .inner_margin(egui::Margin::symmetric(10.0, 6.0))
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            draw_status_dot(ui, status_color, 4.0);
                            ui.label(
                                RichText::new(status_text)
                                    .size(10.5)
                                    .strong()
                                    .color(status_color),
                            );
                        });
                    });

                ui.add_space(18.0);
                ui.label(
                    RichText::new("НАВИГАЦИЯ")
                        .size(10.0)
                        .strong()
                        .color(Color32::from_rgb(100, 116, 139)),
                );
                ui.add_space(6.0);

                let nav_items = [
                    (LauncherTab::Connect, "Подключение", "Поиск ПК и вход"),
                    (LauncherTab::Host, "Хост-сервер", "Запуск по F5"),
                    (LauncherTab::Settings, "Настройки", "CAS, кодек, FPS, звук"),
                    (LauncherTab::Diagnostics, "Диагностика", "Железо и логи"),
                ];

                for (tab, title, subtitle) in nav_items {
                    let selected = self.active_tab == tab;
                    let fill = if selected {
                        Color32::from_rgb(44, 32, 82)
                    } else {
                        Color32::TRANSPARENT
                    };
                    let stroke = if selected {
                        Stroke::new(1.0_f32, Color32::from_rgb(124, 58, 237))
                    } else {
                        Stroke::NONE
                    };
                    let frame = egui::Frame::none()
                        .fill(fill)
                        .stroke(stroke)
                        .rounding(Rounding::same(8.0))
                        .inner_margin(egui::Margin::symmetric(10.0, 8.0))
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.vertical(|ui| {
                                ui.label(RichText::new(title).size(13.5).strong().color(
                                    if selected {
                                        Color32::WHITE
                                    } else {
                                        Color32::from_rgb(203, 213, 225)
                                    },
                                ));
                                ui.label(
                                    RichText::new(subtitle)
                                        .size(10.5)
                                        .color(Color32::from_rgb(148, 163, 184)),
                                );
                            });
                        })
                        .response;

                    if nav_button(ui, frame.rect, title).clicked() {
                        self.active_tab = tab;
                        if tab == LauncherTab::Host {
                            config.is_host_mode = true;
                            config.save();
                        } else if tab == LauncherTab::Connect {
                            config.is_host_mode = false;
                            config.save();
                        }
                    }
                    ui.add_space(4.0);
                }

                ui.with_layout(egui::Layout::bottom_up(egui::Align::LEFT), |ui| {
                    if let Some(ref vpn_ip) = self.cached_vpn_ip {
                        ui.label(
                            RichText::new(format!("VPN: {}", vpn_ip))
                                .size(10.5)
                                .color(Color32::from_rgb(167, 139, 250)),
                        );
                    }
                    ui.label(
                        RichText::new(format!("IP: {}", self.cached_local_ip))
                            .size(10.5)
                            .color(Color32::from_rgb(100, 116, 139)),
                    );
                    ui.label(
                        RichText::new(format!(
                            "{} • {} Mbps • {} FPS",
                            match config.preferred_codec {
                                core_protocol::VideoCodec::H264 => "H.264",
                                core_protocol::VideoCodec::HEVC => "HEVC",
                            },
                            config.bitrate_mbps,
                            config.target_fps
                        ))
                        .size(10.5)
                        .color(Color32::from_rgb(148, 163, 184)),
                    );
                });
            });

        egui::CentralPanel::default()
            .frame(
                egui::Frame::none()
                    .fill(Color32::from_rgb(12, 10, 20))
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
                .stroke(Stroke::new(1.0f32, Color32::from_rgb(139, 92, 246)))
                .rounding(Rounding::same(8.0))
                .inner_margin(12.0)
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.add_space(8.0);
                        ui.label(
                            RichText::new(format!(
                                "Подключение к хост-серверу {}... Инициализация видеопотока...",
                                target
                            ))
                            .size(13.0)
                            .strong()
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
                                .strong()
                                .color(Color32::from_rgb(248, 113, 113)),
                        );
                        ui.label(
                            RichText::new(err)
                                .color(Color32::from_rgb(252, 165, 165))
                                .size(12.0),
                        );
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui.button(RichText::new("×").size(12.0)).clicked() {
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
            self.error_message = Some(
                "Укажите корректный Auth Token хоста (16-символьный hex с вкладки «Хост-сервер»)"
                    .to_string(),
            );
            false
        }
    }

    fn draw_connect_left_column(
        &mut self,
        ui: &mut egui::Ui,
        config: &mut AppConfig,
    ) -> LauncherAction {
        let mut action = LauncherAction::None;

        ui.label(
            RichText::new("ОБНАРУЖЕНИЕ ХОСТОВ В ЛОКАЛЬНОЙ СЕТИ")
                .size(12.0)
                .strong()
                .color(Color32::from_rgb(148, 163, 184)),
        );
        ui.add_space(6.0);

        let discovered = self.discovery.get_active_hosts();

        if discovered.is_empty() {
            egui::Frame::none()
                .fill(Color32::from_rgb(18, 16, 28))
                .stroke(Stroke::new(1.0f32, Color32::from_rgb(38, 34, 60)))
                .rounding(Rounding::same(8.0))
                .inner_margin(16.0)
                .show(ui, |ui| {
                    ui.vertical_centered(|ui| {
                        ui.add_space(12.0);
                        ui.spinner();
                        ui.add_space(10.0);
                        ui.label(
                            RichText::new("Поиск хост-серверов в домашней сети...")
                                .size(13.0)
                                .color(Color32::from_rgb(203, 213, 225)),
                        );
                        ui.add_space(4.0);
                        ui.label(
                            RichText::new(
                                "Убедитесь, что приложение запущено на втором ПК во вкладке «Хост-сервер».",
                            )
                            .size(11.0)
                            .color(Color32::from_rgb(148, 163, 184)),
                        );
                        ui.add_space(12.0);
                    });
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

        ui.add_space(14.0);

        // Секция ручного ввода адреса
        ui.label(
            RichText::new("РУЧНОЙ ВВОД АДРЕСА (LAN / TAILSCALE VPN)")
                .size(12.0)
                .strong()
                .color(Color32::from_rgb(148, 163, 184)),
        );
        ui.add_space(6.0);

        ui.horizontal(|ui| {
            let text_w = (ui.available_width() - 80.0).max(120.0);
            let text_edit = ui.add_sized(
                [text_w, 32.0],
                egui::TextEdit::singleline(&mut self.manual_ip_input)
                    .hint_text("Например: 100.x.y.z (Tailscale) или 192.168.1.4"),
            );

            if text_edit.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                if let Some(addr) = self.parse_manual_endpoint() {
                    if self.ensure_valid_auth_token(config) {
                        config.record_ip(&self.manual_ip_input);
                        action = LauncherAction::Connect(addr);
                    }
                } else {
                    self.error_message = Some(
                        "Неверный формат адреса хоста. Ожидается IP (например 100.x.y.z или 192.168.1.4) или host:порт".to_string(),
                    );
                }
            }

            let is_connecting = self.connecting_addr.is_some();
            let connect_btn = ui.add_enabled(
                !is_connecting,
                egui::Button::new(RichText::new("Вход").strong()).min_size(egui::vec2(68.0, 32.0)),
            );
            if connect_btn.clicked() {
                if let Some(addr) = self.parse_manual_endpoint() {
                    if self.ensure_valid_auth_token(config) {
                        config.record_ip(&self.manual_ip_input);
                        action = LauncherAction::Connect(addr);
                    }
                } else {
                    self.error_message = Some(
                        "Неверный формат адреса хоста. Ожидается IP (например 100.x.y.z или 192.168.1.4) или host:порт".to_string(),
                    );
                }
            }
        });

        // Валидация синтаксиса в реальном времени (строго без блокирующего DNS на UI-потоке)
        let trimmed_input = self.manual_ip_input.trim();
        if !trimmed_input.is_empty() {
            if let Some(resolved) = self.parse_manual_endpoint() {
                ui.add_space(2.0);
                ui.label(
                    RichText::new(format!("OK: Адрес для подключения: {}", resolved))
                        .size(11.0)
                        .color(Color32::from_rgb(52, 211, 153)),
                );
            } else {
                ui.add_space(2.0);
                ui.label(
                    RichText::new("!: Ожидается IPv4, IPv6 или host (по умолчанию порт 48001)")
                        .size(11.0)
                        .color(Color32::from_rgb(251, 191, 36)),
                );
            }
        }

        // Быстрые подсказки недавних IP
        if !config.recent_ips.is_empty() {
            ui.add_space(6.0);
            ui.horizontal_wrapped(|ui| {
                ui.label(
                    RichText::new("Недавние:")
                        .size(11.0)
                        .color(Color32::from_rgb(100, 116, 139)),
                );
                for ip in &config.recent_ips {
                    if ui.link(RichText::new(ip).size(11.0)).clicked() {
                        self.manual_ip_input = ip.clone();
                    }
                }
            });
        }

        ui.add_space(12.0);

        // Секция Auth Token хоста
        ui.label(
            RichText::new("ТОКЕН ДОСТУПА (AUTH TOKEN)")
                .size(12.0)
                .strong()
                .color(Color32::from_rgb(148, 163, 184)),
        );
        ui.add_space(4.0);

        let token_w = ui.available_width().max(120.0);
        let token_edit = ui.add_sized(
            [token_w, 30.0],
            egui::TextEdit::singleline(&mut self.auth_token_input)
                .font(egui::TextStyle::Monospace)
                .hint_text("16-символьный hex токен со вкладки «Хост-сервер»"),
        );

        if let Some(parsed_token) =
            host_server::HostConfig::parse_auth_token_str(&self.auth_token_input)
        {
            if token_edit.changed() && config.auth_token != parsed_token {
                config.auth_token = parsed_token;
                config.save();
            }
            ui.add_space(2.0);
            ui.label(
                RichText::new("OK: Токен валиден и сохранен в remote_ward_config.json")
                    .size(11.0)
                    .color(Color32::from_rgb(52, 211, 153)),
            );
        } else {
            ui.add_space(2.0);
            ui.label(
                RichText::new(
                    "!: Неверный токен (скопируйте 16-символьный hex с вкладки «Хост-сервер»)",
                )
                .size(11.0)
                .color(Color32::from_rgb(251, 191, 36)),
            );
        }

        action
    }

    fn draw_connect_right_column(
        &mut self,
        ui: &mut egui::Ui,
        config: &mut AppConfig,
    ) -> LauncherAction {
        let mut action = LauncherAction::None;

        ui.label(
            RichText::new("АКТИВНЫЙ ПРОФИЛЬ")
                .size(12.0)
                .strong()
                .color(Color32::from_rgb(148, 163, 184)),
        );
        ui.add_space(8.0);

        egui::Frame::none()
            .fill(Color32::from_rgb(20, 18, 32))
            .stroke(Stroke::new(1.0f32, Color32::from_rgb(46, 41, 78)))
            .rounding(Rounding::same(8.0))
            .inner_margin(12.0)
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal_wrapped(|ui| {
                    ui.label(
                        RichText::new(&config.quality_preset)
                            .size(13.0)
                            .strong()
                            .color(Color32::from_rgb(248, 250, 252)),
                    );
                    if ui.button(RichText::new("Настроить").size(11.5)).clicked() {
                        self.active_tab = LauncherTab::Settings;
                    }
                });

                ui.add_space(6.0);
                let codec_label = match config.preferred_codec {
                    core_protocol::VideoCodec::HEVC => "HEVC (H.265)",
                    _ => "H.264 (NVENC)",
                };
                let fastsync_label = if config.fastsync_tearing && self.tearing_supported {
                    "FastSync ON"
                } else {
                    "VSync"
                };
                let cas_pct = (config.cas_sharpening * 100.0).round() as u32;
                let audio_label = if config.audio_enabled {
                    "Звук ON"
                } else {
                    "Звук OFF"
                };

                ui.label(
                    RichText::new(format!(
                        "{} • {} Мбит/с • {} FPS",
                        codec_label, config.bitrate_mbps, config.target_fps
                    ))
                    .size(12.0)
                    .color(Color32::from_rgb(192, 132, 252)),
                );
                ui.add_space(2.0);
                ui.label(
                    RichText::new(format!(
                        "{} • CAS {}% • {}",
                        fastsync_label, cas_pct, audio_label
                    ))
                    .size(11.0)
                    .color(Color32::from_rgb(148, 163, 184)),
                );
            });

        ui.add_space(16.0);

        // Большая кнопка подключения
        let is_connecting = self.connecting_addr.is_some();
        let btn_text = if is_connecting {
            "ПОДКЛЮЧЕНИЕ К ХОСТУ..."
        } else {
            "ПОДКЛЮЧИТЬСЯ К ХОСТУ"
        };

        let primary_connect = ui.add_sized(
            [ui.available_width(), 44.0],
            egui::Button::new(
                RichText::new(btn_text)
                    .size(13.5)
                    .strong()
                    .color(Color32::WHITE),
            )
            .fill(if is_connecting {
                Color32::from_rgb(76, 50, 120)
            } else {
                Color32::from_rgb(124, 58, 237)
            }),
        );

        if primary_connect.clicked() && !is_connecting {
            if let Some(addr) = self.parse_manual_endpoint() {
                if self.ensure_valid_auth_token(config) {
                    config.record_ip(&self.manual_ip_input);
                    action = LauncherAction::Connect(addr);
                }
            } else {
                self.error_message = Some(
                    "Укажите корректный IP хоста в поле ввода (например, 100.x.y.z или 192.168.1.4)".to_string(),
                );
            }
        }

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
            .stroke(Stroke::new(1.0f32, Color32::from_rgb(46, 41, 78)))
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
                                    .strong()
                                    .color(Color32::from_rgb(248, 250, 252)),
                            );
                            draw_status_dot(ui, Color32::from_rgb(52, 211, 153), 4.0);
                            ui.label(
                                RichText::new("ONLINE")
                                    .size(10.0)
                                    .strong()
                                    .color(Color32::from_rgb(52, 211, 153)),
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
                            .size(11.0)
                            .color(Color32::from_rgb(148, 163, 184)),
                        );

                        ui.label(
                            RichText::new(format!("GPU: {}", host.beacon.gpu_name))
                                .size(11.0)
                                .color(Color32::from_rgb(167, 139, 250)),
                        );
                    });

                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let btn = ui.add_sized(
                            [110.0, 34.0],
                            egui::Button::new(
                                RichText::new("Стримить")
                                    .size(13.0)
                                    .strong()
                                    .color(Color32::WHITE),
                            )
                            .fill(Color32::from_rgb(124, 58, 237)),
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
                    .fill(Color32::from_rgb(20, 18, 32))
                    .stroke(Stroke::new(1.0f32, Color32::from_rgb(46, 41, 78)))
                    .rounding(Rounding::same(10.0))
                    .inner_margin(24.0)
                    .show(ui, |ui| {
                        ui.set_width(card_width);

                        // 1. Статус службы
                        let is_running = self.host_server_info.as_ref().is_some_and(|i| i.is_running);
                        let client_opt = self.host_server_info.as_ref().and_then(|i| i.client_addr);
                        let frames = self
                            .host_server_info
                            .as_ref()
                            .map_or(0, |i| i.frames_streamed);

                        ui.horizontal_wrapped(|ui| {
                            ui.label(
                                RichText::new("Статус службы:")
                                    .size(14.0)
                                    .color(Color32::from_rgb(148, 163, 184)),
                            );
                            if !is_running {
                                let c = Color32::from_rgb(148, 163, 184);
                                draw_status_dot(ui, c, 4.5);
                                ui.label(RichText::new("ОСТАНОВЛЕН").size(14.0).strong().color(c));
                            } else if let Some(client_ip) = client_opt {
                                let c = Color32::from_rgb(96, 165, 250);
                                draw_status_dot(ui, c, 4.5);
                                ui.label(
                                    RichText::new(format!("СТРИМИНГ АКТИВЕН (клиент {})", client_ip))
                                        .size(14.0)
                                        .strong()
                                        .color(c),
                                );
                            } else {
                                let c = Color32::from_rgb(52, 211, 153);
                                draw_status_dot(ui, c, 4.5);
                                ui.label(
                                    RichText::new("АКТИВЕН (ОЖИДАНИЕ КЛИЕНТА)")
                                        .size(14.0)
                                        .strong()
                                        .color(c),
                                );
                            }
                        });

                        ui.add_space(14.0);

                        // 2. Кнопка Запуска / Остановки хоста
                        if !is_running {
                            let start_btn = ui.add_sized(
                                [ui.available_width(), 44.0],
                                egui::Button::new(
                                    RichText::new("ЗАПУСТИТЬ ХОСТ-СЕРВЕР   [F5]")
                                        .size(14.5)
                                        .strong()
                                        .color(Color32::WHITE),
                                )
                                .fill(Color32::from_rgb(16, 185, 129)),
                            );
                            highlight_focus(ui, &start_btn);
                            if start_btn.clicked() {
                                action = LauncherAction::ToggleHostServer;
                            }
                        } else {
                            let stop_btn = ui.add_sized(
                                [ui.available_width(), 44.0],
                                egui::Button::new(
                                    RichText::new("ОСТАНОВИТЬ ХОСТ-СЕРВЕР")
                                        .size(14.5)
                                        .strong()
                                        .color(Color32::WHITE),
                                )
                                .fill(Color32::from_rgb(220, 38, 38)),
                            );
                            highlight_focus(ui, &stop_btn);
                            if client_opt.is_none() {
                                if ui.button("Проверить Alt+Tab на этом ПК").on_hover_text("Откройте ещё одно окно. Тест переключит окна локально, без сети.").clicked() {
                                    action=LauncherAction::TestLocalTaskSwitch;
                                }
                                if let Some(result)=&self.keyboard_test_result {ui.small(result);}
                            }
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
                                RichText::new("Локальный IP (LAN):")
                                    .size(13.0)
                                    .color(Color32::from_rgb(148, 163, 184)),
                            );
                            ui.label(
                                RichText::new(&formatted_endpoint)
                                    .size(14.0)
                                    .strong()
                                    .color(Color32::from_rgb(248, 250, 252)),
                            );
                            let copied = self
                                .copied_ip_at
                                .is_some_and(|t| t.elapsed().as_secs_f32() < 2.0);
                            let label = if copied { "Скопировано!" } else { "Скопировать IP" };
                            if ui.button(RichText::new(label).size(12.0)).clicked() {
                                ui.output_mut(|o| o.copied_text = formatted_endpoint.clone());
                                self.copied_ip_at = Some(Instant::now());
                            }
                        });

                        ui.add_space(6.0);
                        if let Some(ref vpn_ip) = self.cached_vpn_ip {
                            let vpn_endpoint = format!("{}:48001", vpn_ip);
                            ui.horizontal_wrapped(|ui| {
                                ui.label(
                                    RichText::new("VPN / Tailscale IP:")
                                        .size(13.0)
                                        .color(Color32::from_rgb(148, 163, 184)),
                                );
                                ui.label(
                                    RichText::new(&vpn_endpoint)
                                        .size(14.0)
                                        .strong()
                                        .color(Color32::from_rgb(52, 211, 153)),
                                );
                                let copied = self
                                    .copied_vpn_at
                                    .is_some_and(|t| t.elapsed().as_secs_f32() < 2.0);
                                let label = if copied {
                                    "Скопировано!"
                                } else {
                                    "Скопировать VPN"
                                };
                                if ui.button(RichText::new(label).size(12.0)).clicked() {
                                    ui.output_mut(|o| o.copied_text = vpn_endpoint.clone());
                                    self.copied_vpn_at = Some(Instant::now());
                                }
                            });
                        } else {
                            ui.label(
                                RichText::new(
                                    "VPN / Tailscale IP: не обнаружен (запустите Tailscale для подключения через интернет)",
                                )
                                .size(11.5)
                                .color(Color32::from_rgb(100, 116, 139)),
                            );
                        }

                        if is_running {
                            if let Some(wan_addr) = self
                                .host_server_info
                                .as_ref()
                                .and_then(|i| i.public_addr)
                            {
                                let wan_str = wan_addr.to_string();
                                ui.add_space(6.0);
                                ui.horizontal_wrapped(|ui| {
                                    ui.label(
                                        RichText::new("Внешний WAN IP (STUN):")
                                            .size(13.0)
                                            .color(Color32::from_rgb(148, 163, 184)),
                                    );
                                    ui.label(
                                        RichText::new(&wan_str)
                                            .size(14.0)
                                            .strong()
                                            .color(Color32::from_rgb(192, 132, 252)),
                                    );
                                    let copied = self
                                        .copied_wan_at
                                        .is_some_and(|t| t.elapsed().as_secs_f32() < 2.0);
                                    let label = if copied {
                                        "Скопировано!"
                                    } else {
                                        "Скопировать WAN"
                                    };
                                    if ui.button(RichText::new(label).size(12.0)).clicked() {
                                        ui.output_mut(|o| o.copied_text = wan_str.clone());
                                        self.copied_wan_at = Some(Instant::now());
                                    }
                                });
                            }

                            ui.add_space(6.0);
                            ui.horizontal_wrapped(|ui| {
                                ui.label(
                                    RichText::new(format!("Передано кадров: {}", frames))
                                        .size(12.0)
                                        .color(Color32::from_rgb(192, 132, 252)),
                                );
                                ui.add_space(12.0);
                                ui.label(
                                    RichText::new("LAN Discovery: маяк активен (порт 48002)")
                                        .size(12.0)
                                        .color(Color32::from_rgb(52, 211, 153)),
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
                                RichText::new("Токен доступа (Auth Token):")
                                    .size(13.0)
                                    .color(Color32::from_rgb(148, 163, 184)),
                            );
                            ui.label(
                                RichText::new(&token_hex)
                                    .size(13.5)
                                    .monospace()
                                    .strong()
                                    .color(Color32::from_rgb(250, 204, 21)),
                            );
                            let copied = self
                                .copied_token_at
                                .is_some_and(|t| t.elapsed().as_secs_f32() < 2.0);
                            let label = if copied {
                                "Скопировано!"
                            } else {
                                "Скопировать токен"
                            };
                            if ui.button(RichText::new(label).size(12.0)).clicked() {
                                ui.output_mut(|o| o.copied_text = token_hex.clone());
                                self.copied_token_at = Some(Instant::now());
                            }
                        });
                        ui.label(
                            RichText::new("Укажите этот токен на клиенте во вкладке «Подключение».")
                                .size(11.0)
                                .color(Color32::from_rgb(100, 116, 139)),
                        );

                    ui.add_space(14.0);

                    // 4. Выбор монитора и параметры захвата хоста
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new("Монитор для захвата:")
                                .size(12.5)
                                .color(Color32::from_rgb(148, 163, 184)),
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

                    ui.add_space(8.0);

                    let host_codec = match config.preferred_codec {
                        core_protocol::VideoCodec::HEVC => "HEVC / H.265",
                        _ => "H.264",
                    };
                    ui.label(
                        RichText::new(format!(
                            "Профиль хоста: {} • {} Мбит/с • {} FPS  (меняется во вкладке «Настройки»)",
                            host_codec, config.bitrate_mbps, config.target_fps
                        ))
                        .size(11.5)
                        .color(Color32::from_rgb(148, 163, 184)),
                    );

                    ui.add_space(12.0);

                    // 5. Плашка оборудования и подсистем
                    ui.horizontal_wrapped(|ui| {
                        ui.label(
                            RichText::new("Кодирование:")
                                .size(11.0)
                                .color(Color32::from_rgb(100, 116, 139)),
                        );
                        ui.label(
                            RichText::new("NVIDIA NVENC Hardware (D3D11 Zero-Copy)")
                                .size(11.0)
                                .color(Color32::from_rgb(203, 213, 225)),
                        );
                    });

                    ui.add_space(4.0);

                    ui.horizontal_wrapped(|ui| {
                        ui.label(
                            RichText::new("Захват экрана:")
                                .size(11.0)
                                .color(Color32::from_rgb(100, 116, 139)),
                        );
                        ui.label(
                            RichText::new("Windows Graphics Capture (WGC)")
                                .size(11.0)
                                .color(Color32::from_rgb(203, 213, 225)),
                        );
                        ui.add_space(16.0);
                        ui.label(
                            RichText::new("Аудио:")
                                .size(11.0)
                                .color(Color32::from_rgb(100, 116, 139)),
                        );
                        ui.label(
                            RichText::new("WASAPI Loopback 48kHz Stereo")
                                .size(11.0)
                                .color(Color32::from_rgb(203, 213, 225)),
                        );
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
            .fill(Color32::from_rgb(20, 18, 32))
            .stroke(Stroke::new(1.0f32, Color32::from_rgb(46, 41, 78)))
            .rounding(Rounding::same(10.0))
            .inner_margin(16.0)
            .show(ui, |ui| {
                ui.label(
                    RichText::new("ВИДЕО И КОДИРОВАНИЕ")
                        .size(12.0)
                        .strong()
                        .color(Color32::from_rgb(192, 132, 252)),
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
            .fill(Color32::from_rgb(20, 18, 32))
            .stroke(Stroke::new(1.0f32, Color32::from_rgb(46, 41, 78)))
            .rounding(Rounding::same(10.0))
            .inner_margin(16.0)
            .show(ui, |ui| {
                ui.label(
                    RichText::new("РЕНДЕРИНГ, СЕТЬ И ЗВУК")
                        .size(12.0)
                        .strong()
                        .color(Color32::from_rgb(192, 132, 252)),
                );
                ui.add_space(10.0);

                let fs_label = if self.tearing_supported {
                    "FastSync (минимальный инпут-лаг, AllowTearing)"
                } else {
                    "FastSync (VSync fallback — tearing не поддержан)"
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
                    .checkbox(
                        &mut config.audio_enabled,
                        "Передача звука (WASAPI 48kHz Stereo)",
                    )
                    .changed()
                {
                    config.save();
                }
            });
    }

    fn draw_diagnostics_tab(&mut self, ui: &mut egui::Ui) {
        // Верхняя карточка: система, кодеки и мониторы
        egui::Frame::none()
            .fill(Color32::from_rgb(20, 18, 32))
            .stroke(Stroke::new(1.0f32, Color32::from_rgb(46, 41, 78)))
            .rounding(Rounding::same(10.0))
            .inner_margin(14.0)
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new("СОСТОЯНИЕ СИСТЕМЫ И АППАРАТНОГО УСКОРЕНИЯ")
                            .size(12.0)
                            .strong()
                            .color(Color32::from_rgb(192, 132, 252)),
                    );
                });
                ui.add_space(8.0);

                ui.horizontal_wrapped(|ui| {
                    ui.label(
                        RichText::new(format!("Локальный IP: {}", self.cached_local_ip))
                            .size(12.0)
                            .color(Color32::from_rgb(226, 232, 240)),
                    );
                    ui.separator();
                    let (vpn_text, vpn_color) = match self.cached_vpn_ip {
                        Some(ref ip) => (
                            format!("VPN / Tailscale IP: {}", ip),
                            Color32::from_rgb(52, 211, 153),
                        ),
                        None => (
                            "VPN / Tailscale IP: не обнаружен".to_string(),
                            Color32::from_rgb(148, 163, 184),
                        ),
                    };
                    ui.label(RichText::new(vpn_text).size(12.0).color(vpn_color));
                    ui.separator();
                    let fs_text = if self.tearing_supported {
                        "DXGI FastSync: Поддерживается"
                    } else {
                        "DXGI FastSync: Не поддерживается (VSync)"
                    };
                    let fs_color = if self.tearing_supported {
                        Color32::from_rgb(52, 211, 153)
                    } else {
                        Color32::from_rgb(251, 191, 36)
                    };
                    ui.label(RichText::new(fs_text).size(12.0).color(fs_color));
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
                            .size(12.0)
                            .color(Color32::from_rgb(148, 163, 184)),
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
                            .size(11.5)
                            .color(Color32::from_rgb(148, 163, 184)),
                    );
                }
            });

        ui.add_space(10.0);

        // Панель управления журналом событий
        let logs = crate::log_buffer::snapshot_logs();
        let filter_w = (ui.available_width() - 320.0).clamp(120.0, 220.0);
        ui.horizontal_wrapped(|ui| {
            ui.label(
                RichText::new("ЖУРНАЛ СОБЫТИЙ")
                    .size(12.0)
                    .strong()
                    .color(Color32::from_rgb(148, 163, 184)),
            );
            ui.add_space(8.0);
            ui.add(
                egui::TextEdit::singleline(&mut self.log_filter)
                    .desired_width(filter_w)
                    .hint_text("Фильтр логов..."),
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
                                _ => Color32::from_rgb(148, 163, 184),
                            };
                            ui.horizontal_wrapped(|ui| {
                                ui.label(
                                    RichText::new(format!("[{}]", entry.level))
                                        .size(11.0)
                                        .monospace()
                                        .color(level_color),
                                );
                                ui.label(
                                    RichText::new(format!("{}: {}", entry.target, entry.message))
                                        .size(11.0)
                                        .monospace()
                                        .color(Color32::from_rgb(203, 213, 225)),
                                );
                            });
                        }
                        if shown == 0 {
                            ui.label(
                                RichText::new("Записей нет.")
                                    .size(11.5)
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
        (report, error): (&crate::app::shortcuts::Report, Option<&str>),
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
                        ui.horizontal_wrapped(|ui| {
                            ui.label("Клавиатура на ноутбуке, пока открыт HUD");
                            if ui.button("Пуск на ПК").clicked() {action=LauncherAction::HostStartMenu;}
                            if ui.button("Alt+Tab на ПК").clicked() {action=LauncherAction::HostTaskSwitch;}
                        });
                        ui.separator();
                        ui.horizontal_wrapped(|ui| {
                            ui.strong("Клавиатура");
                            ui.label(if report.installed { "Хук установлен" } else { "Резервный ввод" });
                            ui.label(if report.focused { "Окно в фокусе" } else { "Нет фокуса" });
                            ui.label(if report.active { "Захват включён" } else { "Захват на паузе" });
                        });
                        ui.label(format!("Поток {}   ·   Вход Win32 {}   ·   Доступ к состоянию {}   ·   Восстановлений {}",
                            if report.pump_alive { "отвечает" } else { "нет сигнала" },
                            report.callbacks, report.routed, report.repairs));
                        ui.label(format!("Вызовы хука {}   ·   Заблокировано {}   ·   Через окно {}   ·   Пропуски Win/Alt {}",
                            report.received,report.suppressed,report.fallback,report.missed));
                        ui.label(format!("Отсев по фокусу {}   ·   Программные {}   ·   Неверный код {}   ·   Занято {}",
                            report.focus_rejected,report.filtered,report.invalid,report.busy));
                        ui.label(format!("С клавиатуры в очередь    Win {}    Win+D {}    Alt+Tab {}    Ошибки {}",
                            report.win,report.win_d,report.alt_tab,report.failed_send));
                        ui.label(format!("Клиент    Отправлено по UDP {}    Ошибки отправки {}",report.sent,report.send_errors));
                        if let Some((at,stats)) = report.host {
                            ui.label(format!("Хост    Получено {}    SendInput успешно {}    Ошибки {}    Отклонено {}",
                                stats.received,stats.injected,stats.failed,stats.rejected));
                            if stats.failed>0 {
                                ui.colored_label(Color32::LIGHT_RED, format!("Последняя ошибка SendInput (Win32) {}",stats.last_error));
                            }
                            if at.elapsed().as_secs()>=5 {
                                ui.colored_label(Color32::YELLOW, format!("Последний отчёт хоста {} с назад",at.elapsed().as_secs()));
                            }
                        } else {
                            ui.weak("Нет отчёта хоста. Обновите хост, если данные не появятся через несколько секунд.");
                        }
                        if let Some(error) = error {
                            ui.colored_label(Color32::LIGHT_RED, format!("Последняя ошибка клавиатуры: {error}"));
                        }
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
    const COL_GAP: f32 = 32.0;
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
