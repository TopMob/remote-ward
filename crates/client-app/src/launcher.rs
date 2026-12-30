//! # Remote-Ward Launcher UI
//!
//! Современный интерфейс лаунчера в стиле Parsec / Moonlight на базе egui:
//! - Левая навигационная панель (Подключение, Хост-сервер, Настройки, Диагностика)
//! - Управление качеством стрима до старта (резкость CAS, FastSync/VSync, монитор, звук)
//! - Встроенный просмотрщик логов и диагностики вместо консольного окна CMD
//! - Внутриигровой HUD оверлей (Ctrl+Shift+O)

mod connect;
mod devices;
mod diagnostics;
mod files;
mod host;
mod hud;
mod updates;
mod wake;

#[derive(Default, Clone, Copy)]
pub(crate) struct NetworkSample {
    pub received_at: Option<std::time::Instant>,
    pub video_kbps: u32,
    pub audio_kbps: u32,
    pub audio_packets: u32,
    pub audio_gap_ms: u32,
    pub assembled: u32,
    pub decoded: u32,
    pub presented: u32,
    pub evicted: u32,
    pub expected: u64,
    pub accepted_media: u64,
    pub invalid_media: u64,
    pub nacks: u32,
    pub codec: Option<core_protocol::VideoCodec>,
    pub missing: u64,
    pub repaired: u64,
    pub jitter_ms: f64,
    pub reported_at: Option<std::time::Instant>,
    pub capture_us: u32,
    pub encode_us: u32,
    pub render_us: u32,
    pub dimensions: (u32, u32),
}
impl NetworkSample {
    fn timings(self) -> String {
        let ms = |us| {
            if us == 0 {
                "—".into()
            } else {
                format!("{:.2} мс", f64::from(us) / 1000.)
            }
        };
        let fresh = self
            .reported_at
            .is_some_and(|time| time.elapsed() < std::time::Duration::from_secs(2));
        let (w, h) = self.dimensions;
        format!(
            "{w}×{h}  ·  Захват {}  ·  Кодирование {}  ·  Отрисовка {}",
            ms(if fresh { self.capture_us } else { 0 }),
            ms(if fresh { self.encode_us } else { 0 }),
            ms(self.render_us)
        )
    }
    fn summary(self) -> String {
        if self.expected == 0 {
            if self.video_kbps > 0 || self.assembled > 0 {
                return "Недостаточно данных для оценки потерь видео".into();
            }
            return "За последнюю секунду нет видеоданных".into();
        }
        let loss = self
            .missing
            .saturating_add(self.repaired)
            .min(self.expected) as f64
            * 100.
            / self.expected as f64;
        format!("Потери до повтора {loss:.2}%  ·  Восстановлено {}  ·  Не получено {}  ·  Джиттер {:.1} мс",
            self.repaired, self.missing, self.jitter_ms)
    }
}
#[test]
fn empty_video_window_does_not_report_zero_loss() {
    assert!(!NetworkSample::default().summary().contains('%'));
    let sample = NetworkSample {
        expected: 100,
        missing: 1,
        repaired: 2,
        jitter_ms: 0.,
        ..Default::default()
    };
    assert!(sample.summary().contains("3.00%"));
}

mod settings;
use crate::config::AppConfig;
use crate::decoder::DecoderProbe;
use crate::discovery::{DiscoveredHost, LanDiscovery};
use crate::theme;
use crate::windows_startup::Registration;
use egui::{Color32, RichText, Stroke};
use std::net::{IpAddr, Ipv6Addr, SocketAddr};
use std::sync::{mpsc, Arc, OnceLock};
use std::time::{Duration, Instant};

type SystemSnapshot = (String, Option<String>, Option<Vec<(usize, u32, u32)>>);

#[derive(Default)]
struct SystemProbe {
    pending: Option<mpsc::Receiver<SystemSnapshot>>,
    last_ip_refresh: Option<Instant>,
    last_monitor_refresh: Option<Instant>,
}

impl SystemProbe {
    fn poll(&mut self) -> Option<SystemSnapshot> {
        let rx = self.pending.as_ref()?;
        match rx.try_recv() {
            Ok(snapshot) => {
                self.pending = None;
                Some(snapshot)
            }
            Err(mpsc::TryRecvError::Empty) => None,
            Err(mpsc::TryRecvError::Disconnected) => {
                self.pending = None;
                None
            }
        }
    }

    fn maybe_refresh(&mut self, refresh_ips: bool, refresh_monitors: bool) {
        if self.pending.is_some() {
            return;
        }
        let need_ips = refresh_ips
            && self
                .last_ip_refresh
                .is_none_or(|t| t.elapsed() >= Duration::from_secs(3));
        let need_monitors = refresh_monitors
            && self
                .last_monitor_refresh
                .is_none_or(|t| t.elapsed() >= Duration::from_secs(15));
        if !need_ips && !need_monitors {
            return;
        }
        let now = Instant::now();
        if need_ips {
            self.last_ip_refresh = Some(now);
        }
        if need_monitors {
            self.last_monitor_refresh = Some(now);
        }
        let (tx, rx) = mpsc::sync_channel(1);
        if std::thread::Builder::new()
            .name("launcher-sysinfo".into())
            .spawn(move || {
                let local_ip = get_local_ip_string();
                let vpn_ip = get_vpn_ip_string();
                let monitors = need_monitors.then(|| {
                    host_server::host_capture::ScreenCaptureSession::enumerate_monitors()
                        .unwrap_or_else(|_| vec![(0, 1920, 1080)])
                });
                let _ = tx.send((local_ip, vpn_ip, monitors));
            })
            .is_ok()
        {
            self.pending = Some(rx);
        }
    }
}

#[cfg(windows)]
fn cached_windows_fonts() -> &'static [(&'static str, Vec<u8>)] {
    static FONTS: OnceLock<Vec<(&'static str, Vec<u8>)>> = OnceLock::new();
    FONTS.get_or_init(|| {
        const WIN_FONTS: [(&str, &str); 2] = [
            ("win_segoe_ui", r"C:\Windows\Fonts\segoeui.ttf"),
            ("win_segoe_sym", r"C:\Windows\Fonts\seguisym.ttf"),
        ];
        WIN_FONTS
            .into_iter()
            .filter_map(|(name, path)| std::fs::read(path).ok().map(|bytes| (name, bytes)))
            .collect()
    })
}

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
    Exit,
    SetWindowsStartup(bool),
    SwitchMonitor,
    SelectMonitor(u32),
    HideHud,
    ToggleSound,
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
    Error(String, Option<bool>),
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum MicState {
    #[default]
    Off,
    Switching,
    On,
    Waiting(String),
    Error(String),
}

#[derive(Debug, Clone)]
pub struct HostLiveInfo {
    pub is_running: bool,
    pub(crate) is_stopping: bool,
    pub(crate) is_ready: bool,
    pub client_addr: Option<SocketAddr>,
    pub frames_streamed: u64,
    pub auth_token: u64,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ShortcutAction {
    Menu,
    Monitor,
}

impl PrivacyDisplayState {
    pub fn physical(&self) -> bool {
        matches!(self, Self::Off | Self::Error(_, Some(false)))
    }
    pub fn from_ack(enabled: bool, error: Option<String>) -> Self {
        if let Some(message) = error {
            Self::Error(message, Some(enabled))
        } else if enabled {
            Self::On
        } else {
            Self::Off
        }
    }
}
pub(crate) use hud::{HostDetails, Hud};
pub struct LauncherUI {
    pub(crate) hud: Hud,
    pub(crate) host_transfer: Option<host_server::transfer::Handle>,
    speed: connect::SpeedTest,
    pub(crate) wake: wake::HostCheck,
    pub(crate) devices: devices::Devices,
    updates: updates::Updates,
    profile_dirty: bool,
    pub recording: Option<ShortcutAction>,
    pub binding_error: Option<&'static str>,
    pub active_tab: LauncherTab,
    pub manual_ip_input: String,
    pub auth_token_input: String,
    token_endpoint: Option<String>,
    show_token: bool,
    last_approved_check: Option<(Instant, bool)>,
    sys_probe: SystemProbe,
    pub discovery: LanDiscovery,
    pub error_message: Option<String>,
    pub host_server_info: Option<HostLiveInfo>,
    pub(crate) service: remote_ward_service::ServiceStatus,
    pub show_overlay: bool,
    pub relative_mouse: bool,
    pub connecting_addr: Option<String>,
    pub(crate) retry_target: Option<String>,
    pub(crate) startup_registration: Option<Registration>,
    pub(crate) startup_error: Option<String>,
    pub(crate) tray_error: Option<String>,
    pub(crate) host_error: Option<String>,
    pub copied_ip_at: Option<Instant>,
    pub copied_vpn_at: Option<Instant>,
    pub copied_token_at: Option<Instant>,
    pub cached_local_ip: String,
    pub cached_vpn_ip: Option<String>,
    pub last_net_refresh: Instant,
    pub cached_monitors: Vec<(usize, u32, u32)>,
    pub(crate) decoder_probe: Arc<DecoderProbe>,
    pub log_filter: String,
    logs: diagnostics::LogView,
    pub tearing_supported: bool,
    pub privacy_display_state: PrivacyDisplayState,
    pub mic_state: MicState,
}

impl Drop for LauncherUI {
    fn drop(&mut self) {
        crate::config::flush_pending_saves();
    }
}

impl LauncherUI {
    pub fn new(config: &AppConfig) -> Self {
        let initial_endpoint = normalize_endpoint(&config.last_host_ip);
        let initial_token = saved_token(config, &config.last_host_ip);
        Self {
            speed: Default::default(),
            hud: Default::default(),
            host_transfer: None,
            profile_dirty: false,
            devices: Default::default(),
            updates: Default::default(),
            wake: Default::default(),
            recording: None,
            binding_error: None,
            active_tab: if config.is_host_mode {
                LauncherTab::Host
            } else {
                LauncherTab::Connect
            },
            manual_ip_input: config.last_host_ip.clone(),
            auth_token_input: initial_token,
            token_endpoint: initial_endpoint,
            show_token: false,
            last_approved_check: None,
            sys_probe: SystemProbe::default(),
            discovery: LanDiscovery::configured(config.lan_discovery),
            error_message: None,
            host_server_info: None,
            service: remote_ward_service::ServiceStatus::Absent,
            show_overlay: false,
            relative_mouse: true,
            connecting_addr: None,
            retry_target: None,
            startup_registration: None,
            startup_error: None,
            tray_error: None,
            host_error: None,
            copied_ip_at: None,
            copied_vpn_at: None,
            copied_token_at: None,
            cached_local_ip: "—".to_string(),
            cached_vpn_ip: None,
            last_net_refresh: Instant::now(),
            cached_monitors: Vec::new(),
            decoder_probe: Arc::default(),
            log_filter: String::new(),
            logs: Default::default(),
            tearing_supported: false,
            privacy_display_state: PrivacyDisplayState::Off,
            mic_state: MicState::Off,
        }
    }

    /// Подключение системных fallback-шрифтов Windows (Segoe UI / Segoe UI Symbol) без глифов-заглушек
    fn configure_fonts(ctx: &egui::Context) {
        let mut fonts = egui::FontDefinitions::default();

        #[cfg(windows)]
        {
            for (name, bytes) in cached_windows_fonts() {
                fonts.font_data.insert(
                    (*name).to_owned(),
                    egui::FontData::from_owned(bytes.clone()).into(),
                );
                if let Some(prop) = fonts.families.get_mut(&egui::FontFamily::Proportional) {
                    if *name == "win_segoe_ui" {
                        prop.insert(0, (*name).to_owned());
                    } else {
                        prop.push((*name).to_owned());
                    }
                }
                if *name == "win_segoe_sym" {
                    if let Some(mono) = fonts.families.get_mut(&egui::FontFamily::Monospace) {
                        mono.push((*name).to_owned());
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
        let mut exit_requested = false;

        if let Some((local_ip, vpn_ip, monitors)) = self.sys_probe.poll() {
            self.cached_local_ip = local_ip;
            self.cached_vpn_ip = vpn_ip;
            if let Some(monitors) = monitors {
                self.cached_monitors = monitors;
            }
            self.last_net_refresh = Instant::now();
        }
        let need_sysinfo = matches!(
            self.active_tab,
            LauncherTab::Host | LauncherTab::Diagnostics
        );
        if need_sysinfo {
            self.sys_probe.maybe_refresh(true, true);
        }
        if self.active_tab != LauncherTab::Connect {
            self.speed.cancel();
        }

        let quick_start = self.active_tab == LauncherTab::Host
            && self.host_server_info.is_none()
            && !self.devices.installing()
            && !self.service.owns_host()
            && self.connecting_addr.is_none()
            && !host::port_conflict(config.host_video_port)
            && ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::F5));
        if quick_start {
            self.speed.cancel();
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
                            if self.active_tab == LauncherTab::Settings && self.profile_dirty {
                                config.save();
                                self.profile_dirty = false;
                            }
                            if self.active_tab == LauncherTab::Connect
                                && tab != LauncherTab::Connect
                            {
                                self.speed.cancel();
                            }
                            self.recording = None;
                            self.binding_error = None;
                            self.active_tab = tab;
                            if matches!(tab, LauncherTab::Host | LauncherTab::Connect) {
                                config.is_host_mode = tab == LauncherTab::Host;
                                config.save();
                            }
                        }
                    }
                });
            });

        egui::CentralPanel::default()
            .frame(
                egui::Frame::none()
                    .fill(theme::BG)
                    .inner_margin(egui::Margin::symmetric(28.0, 24.0)),
            )
            .show(ctx, |ui| {
                if let Some(message) = &self.tray_error {
                    theme::banner(theme::DANGER).show(ui, |ui| {
                        ui.horizontal_wrapped(|ui| {
                            ui.label(message);
                            exit_requested = ui.button("Выйти из приложения").clicked();
                        });
                    });
                }
                if let Some(message) = self.host_error.clone() {
                    let mut clear = false;
                    theme::banner(theme::DANGER).show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.horizontal(|ui| {
                            ui.add(egui::Label::new(message).wrap());
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    if ui.button(RichText::new("×").size(14.0)).clicked() {
                                        clear = true;
                                    }
                                },
                            );
                        });
                    });
                    if clear {
                        self.host_error = None;
                    }
                    ui.add_space(6.0);
                }
                if let Some(message) = self.startup_error.clone() {
                    let mut clear = false;
                    theme::banner(theme::DANGER).show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.horizontal(|ui| {
                            ui.add(egui::Label::new(message).wrap());
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    if ui.button(RichText::new("×").size(14.0)).clicked() {
                                        clear = true;
                                    }
                                },
                            );
                        });
                    });
                    if clear {
                        self.startup_error = None;
                    }
                    ui.add_space(6.0);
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

        if self.active_tab != LauncherTab::Diagnostics && !self.logs.is_empty() {
            self.logs = Default::default();
        }
        if exit_requested {
            LauncherAction::Exit
        } else if quick_start {
            LauncherAction::ToggleHostServer
        } else {
            action
        }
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
    if response.gained_focus() {
        response.scroll_to_me(None);
    }
    if response.has_focus() {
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
fn saved_token(config: &AppConfig, ip: &str) -> String {
    normalize_endpoint(ip)
        .and_then(|target| config.client_token(&target))
        .map(|t| format!("{t:016x}"))
        .unwrap_or_default()
}
pub fn normalize_endpoint(raw: &str) -> Option<String> {
    let input = raw.trim();
    if input.is_empty() || input.bytes().any(|b| b.is_ascii_whitespace()) {
        return None;
    }

    if let Ok(addr) = input.parse::<SocketAddr>() {
        return (addr.port() != 0).then(|| addr.to_string().to_ascii_lowercase());
    }

    if let Ok(ip) = input.parse::<IpAddr>() {
        return Some(SocketAddr::new(ip, 48001).to_string().to_ascii_lowercase());
    }

    if let Some(inner) = input.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
        let ipv6 = inner.parse::<Ipv6Addr>().ok()?;
        return Some(
            SocketAddr::new(IpAddr::V6(ipv6), 48001)
                .to_string()
                .to_ascii_lowercase(),
        );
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

    is_valid_hostname(host).then(|| format!("{}:{}", host.to_ascii_lowercase(), port))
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
    #[ignore = "isolated egui timing, run alone in release"]
    async fn profile_idle_launcher() {
        use super::{AppConfig, LauncherTab, LauncherUI};
        use crate::log_buffer::{clear_logs, InAppLogLayer};
        use std::time::Instant;
        use tracing_subscriber::prelude::*;

        let ctx = egui::Context::default();
        LauncherUI::setup_theme(&ctx);
        let mut config = AppConfig {
            lan_discovery: false,
            ..Default::default()
        };
        let mut launcher = LauncherUI::new(&config);
        clear_logs();
        tracing::subscriber::with_default(
            tracing_subscriber::registry().with(InAppLogLayer),
            || {
                for index in 0..250 {
                    tracing::info!(index, "Тестовая запись диагностики");
                }
            },
        );
        let mut clock = 0.0;
        for (tab, filter) in [
            (LauncherTab::Host, ""),
            (LauncherTab::Diagnostics, ""),
            (LauncherTab::Diagnostics, "ОШИБКА"),
        ] {
            launcher.active_tab = tab;
            launcher.log_filter = filter.to_owned();
            let mut samples = Vec::new();
            let mut immediate = 0;
            for frame in 0..220 {
                clock += 1.0 / 30.0;
                let start = Instant::now();
                let output = ctx.run(
                    egui::RawInput {
                        screen_rect: Some(egui::Rect::from_min_size(
                            egui::Pos2::ZERO,
                            egui::vec2(880., 580.),
                        )),
                        time: Some(clock),
                        ..Default::default()
                    },
                    |ctx| {
                        launcher.draw_launcher(ctx, &mut config);
                    },
                );
                if frame >= 20 {
                    samples.push(start.elapsed().as_micros());
                    immediate += usize::from(
                        output.viewport_output[&egui::ViewportId::ROOT]
                            .repaint_delay
                            .is_zero(),
                    );
                }
            }
            samples.sort_unstable();
            println!(
                "{tab:?} filtered={} egui_us p50={} p95={} immediate={immediate}/200",
                !filter.is_empty(),
                samples[99],
                samples[189]
            );
        }
        clear_logs();
    }

    #[tokio::test]
    async fn launcher_tabs_fit_supported_widths() {
        use super::{AppConfig, LauncherAction, LauncherTab, LauncherUI};
        let ctx = egui::Context::default();
        LauncherUI::setup_theme(&ctx);
        let mut config = AppConfig {
            lan_discovery: false,
            ..Default::default()
        };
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
        assert_eq!(
            normalize_endpoint("Gaming-PC.LOCAL:48002"),
            Some("gaming-pc.local:48002".to_string())
        );
        assert_eq!(
            normalize_endpoint("[FE80::1]:48005"),
            Some("[fe80::1]:48005".to_string())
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
        assert!(host_server::HostConfig::parse_auth_token_str("0").is_none());
        assert!(host_server::HostConfig::parse_auth_token_str("invalid-token").is_none());
    }

    #[tokio::test]
    async fn host_controls_lock_while_stopping_and_port_conflicts_block_start() {
        use super::{AppConfig, HostLiveInfo, LauncherAction, LauncherTab, LauncherUI};
        let ctx = egui::Context::default();
        LauncherUI::setup_theme(&ctx);
        let mut config = AppConfig {
            lan_discovery: false,
            host_video_port: 48001,
            ..Default::default()
        };
        let mut launcher = LauncherUI::new(&config);
        launcher.active_tab = LauncherTab::Host;
        launcher.host_error = Some(
            "Длинное сообщение об ошибке запуска хоста для проверки переноса строк на узком окне"
                .into(),
        );
        launcher.startup_error =
            Some("Длинное сообщение об ошибке автозапуска для проверки переноса строк".into());
        let _ = ctx.run(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(880., 580.),
                )),
                events: vec![egui::Event::Key {
                    key: egui::Key::F5,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers: egui::Modifiers::NONE,
                }],
                ..Default::default()
            },
            |ctx| {
                assert!(matches!(
                    launcher.draw_launcher(ctx, &mut config),
                    LauncherAction::None
                ));
            },
        );
        launcher.active_tab = LauncherTab::Connect;
        config.host_video_port = 48000;
        let _ = ctx.run(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(880., 580.),
                )),
                events: vec![egui::Event::Key {
                    key: egui::Key::F5,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers: egui::Modifiers::NONE,
                }],
                ..Default::default()
            },
            |ctx| {
                assert!(matches!(
                    launcher.draw_launcher(ctx, &mut config),
                    LauncherAction::None
                ));
            },
        );
        launcher.active_tab = LauncherTab::Host;
        launcher.host_server_info = Some(HostLiveInfo {
            is_running: false,
            is_stopping: true,
            is_ready: false,
            client_addr: None,
            frames_streamed: 0,
            auth_token: 42,
        });
        let _ = ctx.run(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(880., 580.),
                )),
                ..Default::default()
            },
            |ctx| {
                assert!(matches!(
                    launcher.draw_launcher(ctx, &mut config),
                    LauncherAction::None
                ));
            },
        );
    }

    #[tokio::test]
    async fn host_card_keeps_button_visible_on_narrow_widths_and_speed_test_cancels() {
        use super::{connect::SpeedTest, AppConfig, DiscoveredHost, LauncherUI};
        let (tx, rx) = tokio::sync::oneshot::channel();
        let mut speed = SpeedTest::default();
        speed.start_dummy(tx);
        assert!(speed.running());
        speed.cancel();
        assert!(!speed.running());
        assert!(tokio::time::timeout(std::time::Duration::from_secs(1), rx)
            .await
            .is_ok());

        let ctx = egui::Context::default();
        LauncherUI::setup_theme(&ctx);
        let config = AppConfig {
            lan_discovery: false,
            ..Default::default()
        };
        let launcher = LauncherUI::new(&config);
        let host = DiscoveredHost {
            beacon: core_protocol::HostBeacon {
                server_name: "Очень длинное русское имя рабочего компьютера хоста".into(),
                host_ip: "192.168.100.123".into(),
                control_port: 48001,
                video_port: 48000,
                display_width: 3840,
                display_height: 2160,
                max_fps: 144,
                gpu_name: "NVIDIA GeForce RTX 4090 Laptop GPU Extended Edition".into(),
            },
            sender_addr: "192.168.100.123:48002".parse().unwrap(),
            last_seen: std::time::Instant::now(),
        };
        for width in [300., 360., 460.] {
            let _ = ctx.run(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(width, 320.),
                    )),
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        ui.set_width(width - 20.);
                        assert!(launcher.draw_host_card(ui, &host, true).is_none());
                        assert!(
                            ctx.used_rect().width() <= width + 1.,
                            "{width} {:?}",
                            ctx.used_rect()
                        );
                    });
                },
            );
        }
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
