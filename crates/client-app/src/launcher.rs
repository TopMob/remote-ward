//! # Remote-Ward Launcher UI
//!
//! Современный интерфейс лаунчера в стиле Parsec / Moonlight на базе egui:
//! - Левая навигационная панель (Подключение, Хост-сервер, Настройки, Диагностика)
//! - Управление качеством стрима до старта (резкость CAS, FastSync/VSync, монитор, звук)
//! - Встроенный просмотрщик логов и диагностики вместо консольного окна CMD
//! - Внутриигровой HUD оверлей (Ctrl+Shift+O)

use crate::config::AppConfig;
use crate::decoder::DecoderProbe;
use std::sync::Arc;
use crate::discovery::{DiscoveredHost, LanDiscovery};
use crate::theme;
use crate::windows_startup::Registration;
use egui::{Color32, RichText, Stroke};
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
    Retry,
    HideLauncher,
    Exit,
    SetWindowsStartup(bool),
    SwitchMonitor,
    TogglePrivacyDisplay,
    ToggleMic,
    ToggleHostServer,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum PrivacyDisplayState {
    #[default]
    Off,
    Switching,
    On,
    Error(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum MicState {
    #[default]
    Off,
    Switching,
    On,
    Error(String),
}

#[derive(Debug, Clone)]
pub struct HostLiveInfo {
    pub is_running: bool,
    pub(crate) is_stopping: bool,
    pub(crate) is_ready: bool,
    pub client_addr: Option<SocketAddr>,
    pub public_addr: Option<SocketAddr>,
    pub frames_streamed: u64,
    pub auth_token: u64,
}

#[derive(Clone,Copy,PartialEq,Eq)]
pub enum ShortcutAction {
    Menu,
    Monitor,
}

pub struct LauncherUI {
    pub recording: Option<ShortcutAction>,
    pub binding_error: Option<&'static str>,
    pub active_tab: LauncherTab,
    pub manual_ip_input: String,
    pub auth_token_input: String,
    pub discovery: LanDiscovery,
    pub error_message: Option<String>,
    pub host_server_info: Option<HostLiveInfo>,
    pub show_overlay: bool,
    pub relative_mouse: bool,
    pub connecting_addr: Option<String>,
    pub(crate) retry_target: Option<String>,
    pub(crate) startup_registration: Option<Registration>,
    pub(crate) startup_error: Option<String>,
    pub(crate) tray_error: Option<String>,
    pub(crate) host_error: Option<String>,
    pub copied_ip_at: Option<Instant>,
    pub copied_wan_at: Option<Instant>,
    pub copied_vpn_at: Option<Instant>,
    pub copied_token_at: Option<Instant>,
    pub cached_local_ip: String,
    pub cached_vpn_ip: Option<String>,
    pub last_net_refresh: Instant,
    pub cached_monitors: Vec<(usize, u32, u32)>,
    pub(crate) decoder_probe: Arc<DecoderProbe>,
    pub log_filter: String,
    pub tearing_supported: bool,
    pub privacy_display_state: PrivacyDisplayState,
    pub mic_state: MicState,
}

impl LauncherUI {
    pub fn new(config: &AppConfig) -> Self {
        let cached_monitors = host_server::host_capture::ScreenCaptureSession::enumerate_monitors()
            .unwrap_or_else(|_| vec![(0, 1920, 1080)]);
        Self {
            recording: None,
            binding_error: None,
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
            retry_target: None,
            startup_registration: None,
            startup_error: None,
            tray_error: None,
            host_error: None,
            copied_ip_at: None,
            copied_wan_at: None,
            copied_vpn_at: None,
            copied_token_at: None,
            cached_local_ip: get_local_ip_string(),
            cached_vpn_ip: get_vpn_ip_string(),
            last_net_refresh: Instant::now(),
            cached_monitors,
            decoder_probe: Arc::default(),
            log_filter: String::new(),
            tearing_supported: true,
            privacy_display_state: PrivacyDisplayState::Off,
            mic_state: MicState::Off,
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
        theme::apply_visuals(ctx);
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
        let mut sidebar_action = LauncherAction::None;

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
            .exact_width(theme::SIDEBAR_WIDTH)
            .frame(
                egui::Frame::none()
                    .fill(theme::SIDEBAR)
                    .inner_margin(egui::Margin::symmetric(16., 28.)),
            )
            .show(ctx, |ui| {
                ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing.y = 6.;
                    ui.add_space(4.);
                    ui.label(
                        RichText::new("REMOTE WARD")
                            .size(13.)
                            .strong()
                            .color(theme::ACCENT_TEXT),
                    );
                    ui.add_space(18.);
                    for (tab, title) in [
                        (LauncherTab::Connect, "Подключение"),
                        (LauncherTab::Host, "Хост"),
                        (LauncherTab::Settings, "Настройки"),
                        (LauncherTab::Diagnostics, "Диагностика"),
                    ] {
                        let selected = self.active_tab == tab;
                        let (_, rect) = ui.allocate_space(egui::vec2(ui.available_width(), 46.));
                        let response = nav_button(ui, rect, title);
                        let hover_t = ui.ctx().animate_bool_with_time(
                            response.id.with("hover"),
                            response.hovered(),
                            0.12,
                        );
                        let sel_t = ui.ctx().animate_bool_with_time(
                            response.id.with("sel"),
                            selected,
                            0.15,
                        );
                        let alpha = (hover_t * 22.0).max(sel_t * 44.0) as u8;
                        if alpha > 0 {
                            ui.painter().rect_filled(
                                rect,
                                theme::rounding(theme::RADIUS_NAV),
                                theme::with_alpha(theme::ACCENT, alpha),
                            );
                        }
                        if sel_t > 0.01 {
                            let bar = egui::Rect::from_center_size(
                                egui::pos2(rect.left() + 6., rect.center().y),
                                egui::vec2(3., 22. * sel_t),
                            );
                            ui.painter().rect_filled(bar, 2., theme::ACCENT_HOVER);
                        }
                        ui.painter().text(
                            rect.left_center() + egui::vec2(22., 0.),
                            egui::Align2::LEFT_CENTER,
                            title,
                            egui::FontId::proportional(16.),
                            theme::mix(theme::TEXT_DIM, Color32::WHITE, sel_t.max(hover_t * 0.6)),
                        );
                        if response.clicked() {
                            self.recording = None;
                            self.binding_error = None;
                            self.active_tab = tab;
                            if matches!(tab, LauncherTab::Host | LauncherTab::Connect) {
                                config.is_host_mode = tab == LauncherTab::Host;
                                config.save();
                            }
                        }
                    }
                    ui.with_layout(egui::Layout::bottom_up(egui::Align::Center), |ui| {
                        if ui.button("Выход").clicked() {
                            sidebar_action = LauncherAction::Exit;
                        }
                        if ui.add_enabled(self.connecting_addr.is_none(), egui::Button::new("Свернуть в трей")).clicked() {
                            sidebar_action = LauncherAction::HideLauncher;
                        }
                        if self.active_tab != LauncherTab::Host
                            && self.host_server_info.as_ref().is_some_and(|h| h.is_running && h.is_ready)
                        {
                            ui.horizontal(|ui| {
                                draw_status_dot(ui, theme::SUCCESS, 4.0);
                                ui.label(RichText::new("Хост активен").color(theme::SUCCESS));
                            });
                        }
                    });
                });
            });

        egui::CentralPanel::default()
            .frame(
                egui::Frame::none()
                    .fill(theme::BG)
                    .inner_margin(egui::Margin::symmetric(28.0, 24.0)),
            )
            .show(ctx, |ui| {
                for message in [&self.tray_error, &self.host_error, &self.startup_error].into_iter().flatten() {
                    theme::banner(theme::DANGER).show(ui, |ui| { ui.label(message); });
                }
                match self.active_tab {
                    LauncherTab::Connect => {
                        action = self.draw_client_tab(ui, config);
                    }
                    LauncherTab::Host => {
                        action = self.draw_host_tab(ui, config);
                    }
                    LauncherTab::Settings => {
                        action = self.draw_settings_tab(ui, config);
                    }
                    LauncherTab::Diagnostics => {
                        self.draw_diagnostics_tab(ui);
                    }
                }
            });

        if !matches!(sidebar_action, LauncherAction::None) {
            sidebar_action
        } else if quick_start {
            LauncherAction::ToggleHostServer
        } else {
            action
        }
    }

    fn draw_client_tab(&mut self, ui: &mut egui::Ui, config: &mut AppConfig) -> LauncherAction {
        let mut action = LauncherAction::None;

        // Показ активного баннера подключения
        if let Some(ref target) = self.connecting_addr {
            theme::banner(theme::ACCENT)
                .show(ui, |ui| {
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
            theme::banner(theme::DANGER)
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new("!")
                                .size(14.0)
                                .color(theme::DANGER),
                        );
                        ui.label(
                            RichText::new(err)
                                .color(theme::DANGER)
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

        if let Some(target) = self.retry_target.as_ref() {
            if ui.button("Переподключиться").on_hover_text(target).clicked() {
                return LauncherAction::Retry;
            }
            ui.add_space(8.0);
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

        ui.add_space(4.);
        ui.label(theme::section_title("В сети").size(22.));
        ui.add_space(12.);
        let discovered = self.discovery.get_active_hosts();
        if discovered.is_empty() {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label(theme::dim("Поиск компьютеров…"));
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
                ui.add_space(10.0);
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
        ui.add_space(4.);
        theme::card(theme::CARD_PADDING)
            .show(ui, |ui| {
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
                ui.label(theme::dim("Токен доступа"));
                let token = ui.add_sized(
                    [w, theme::CONTROL_HEIGHT],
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
                    [w, theme::BUTTON_HEIGHT],
                    theme::action_button("Подключиться", theme::ACCENT),
                );
                highlight_focus(ui, &submit);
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
                        ui.label(theme::dim("Недавние"));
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
                && !config.auto_codec
                && config.preferred_codec == core_protocol::VideoCodec::HEVC);

        if !is_preset_match {
            config.quality_preset = "Custom".to_string();
        }
    }

    fn draw_host_card(&self, ui: &mut egui::Ui, host: &DiscoveredHost) -> Option<String> {
        let mut clicked_addr = None;

        theme::card(16.0)
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    // Иконка и имя хоста
                    ui.vertical(|ui| {
                        ui.horizontal_wrapped(|ui| {
                            ui.label(
                                RichText::new(&host.beacon.server_name)
                                    .size(16.0)
                                    .strong()
                                    .color(theme::TEXT),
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

                        ui.label(
                            RichText::new(format!(
                                "IP: {}  |  Экран: {}x{} @ {} FPS",
                                host.beacon.host_ip,
                                host.beacon.display_width,
                                host.beacon.display_height,
                                host.beacon.max_fps
                            ))
                            .size(14.0)
                            .color(theme::TEXT_DIM),
                        );

                        ui.label(
                            RichText::new(format!("GPU: {}", host.beacon.gpu_name))
                                .size(14.0)
                                .color(theme::ACCENT_TEXT),
                        );
                    });

                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let btn = ui.add_sized(
                            [120.0, 40.0],
                            theme::action_button("Стримить", theme::ACCENT),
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
        let card_width = (ui.available_width() - 64.0).clamp(280.0, 620.0);

        egui::ScrollArea::vertical().show(ui, |ui| {
            ui.vertical_centered(|ui| {
                ui.add_space(16.0);

                // Карточка управления хост-сервером
                theme::card(28.0)
                    .show(ui, |ui| {
                        ui.set_width(card_width);

                        // 1. Статус службы
                        let is_running =
                            self.host_server_info.as_ref().is_some_and(|i| i.is_running);
                        let is_stopping = self.host_server_info.as_ref().is_some_and(|i| i.is_stopping);
                        let is_ready = self.host_server_info.as_ref().is_some_and(|i| i.is_ready);
                        let client_opt = self.host_server_info.as_ref().and_then(|i| i.client_addr);
                        let frames = self
                            .host_server_info
                            .as_ref()
                            .map_or(0, |i| i.frames_streamed);

                        ui.horizontal_wrapped(|ui| {
                            ui.label(
                                RichText::new("Хост")
                                    .size(14.0)
                                    .color(theme::TEXT_DIM),
                            );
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
                        if is_stopping {
                            ui.add_enabled(false, egui::Button::new("Остановка хоста…"));
                        } else if !is_running {
                            let start_btn = ui.add_sized(
                                [ui.available_width(), theme::BUTTON_HEIGHT + 4.0],
                                theme::action_button("Запустить хост    F5", theme::SUCCESS_BG),
                            );
                            highlight_focus(ui, &start_btn);
                            if start_btn.clicked() {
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

                        ui.add_space(20.0);

                        // 3. Сетевые адреса и токен доступа хоста
                        let formatted_endpoint = format!("{}:48001", self.cached_local_ip);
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

                        ui.add_space(6.0);
                        if let Some(ref vpn_ip) = self.cached_vpn_ip {
                            let vpn_endpoint = format!("{}:48001", vpn_ip);
                            ui.horizontal_wrapped(|ui| {
                                ui.label(
                                    RichText::new("VPN")
                                        .size(14.0)
                                        .color(theme::TEXT_DIM),
                                );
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
                            if let Some(wan_addr) =
                                self.host_server_info.as_ref().and_then(|i| i.public_addr)
                            {
                                let wan_str = wan_addr.to_string();
                                ui.add_space(6.0);
                                ui.horizontal_wrapped(|ui| {
                                    ui.label(
                                        RichText::new("Внешний адрес")
                                            .size(14.0)
                                            .color(theme::TEXT_DIM),
                                    );
                                    ui.label(
                                        RichText::new(&wan_str)
                                            .size(14.0)
                                            .color(theme::ACCENT_TEXT),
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
                                        .color(theme::ACCENT_TEXT),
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
                        ui.horizontal(|ui| {
                            ui.label(
                                RichText::new("Экран")
                                    .size(14.0)
                                    .color(theme::TEXT_DIM),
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

    fn draw_settings_tab(&mut self, ui: &mut egui::Ui, config: &mut AppConfig) -> LauncherAction {
        let mut action = LauncherAction::None;
        let two_cols = ui.available_width() >= 600.0;
        egui::ScrollArea::vertical().show(ui, |ui| {
            theme::card(theme::CARD_PADDING).show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.label(theme::section_title("Автозапуск Windows"));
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
                ui.label("Хост использует те же порты, токен и сетевую доступность, что при ручном запуске. Существующий проброс портов продолжит действовать.");
                ui.label("Только после входа в ваш аккаунт. Windows может отключить или отложить запуск.");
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
                ui.label(theme::section_title("Сочетания клавиш"));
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
                ui.label(theme::section_title("Передача по сети (экономия трафика)"));
                ui.add_space(8.0);
                if ui
                    .checkbox(
                        &mut config.audio_enabled,
                        "Системный звук с хоста (~1.6 Мбит/с)",
                    )
                    .on_hover_text("При выключении хост прекращает отправку аудиопотока по сети.")
                    .changed()
                {
                    config.save();
                }
                if ui
                    .checkbox(
                        &mut config.mic_auto_enable,
                        "Авто-включение микрофона (~1.6 Мбит/с)",
                    )
                    .on_hover_text("Автоматически запускать передачу микрофона с этого устройства при подключении.")
                    .changed()
                {
                    config.save();
                }
                if ui
                    .checkbox(&mut config.clipboard, "Общий буфер обмена")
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

    fn draw_settings_video_card(&self, ui: &mut egui::Ui, config: &mut AppConfig) {
        theme::card(theme::CARD_PADDING)
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.label(theme::section_title("Видео"));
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

    fn draw_settings_render_card(&self, ui: &mut egui::Ui, config: &mut AppConfig) {
        theme::card(theme::CARD_PADDING)
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.label(theme::section_title("Вывод"));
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

    fn draw_diagnostics_tab(&mut self, ui: &mut egui::Ui) {
        // Верхняя карточка: система, кодеки и мониторы
        theme::card(theme::CARD_PADDING)
            .show(ui, |ui| {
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
                    let (vpn_text, vpn_color) = match self.cached_vpn_ip {
                        Some(ref ip) => (
                            format!("VPN / Tailscale IP: {}", ip),
                            theme::SUCCESS,
                        ),
                        None => (
                            "VPN / Tailscale IP: не обнаружен".to_string(),
                            theme::TEXT_DIM,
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
                            routes.iter().map(|r| format!("{:?}", r.codec)).collect::<Vec<_>>().join(", ")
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
            ui.label(
                RichText::new("Журнал")
                    .size(14.0)
                    .color(theme::TEXT_DIM),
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
        theme::inset(14.0)
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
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
                            if let MicState::Error(ref err) = self.mic_state {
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
            10.0,
            Stroke::new(2.0_f32, theme::FOCUS_RING),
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
                            "{tab:?} {size:?} {:?}",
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
