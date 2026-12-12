//! Единая дизайн-система лаунчера: палитра, размеры и готовые компоненты.
//!
//! Принципы: глубина создаётся тональными слоями фона (bg → surface → surface_hi),
//! а не обводками; один насыщенный фиолетовый акцент; статусные цвета яркие и чистые.

use egui::{Color32, Rounding, Stroke};

// ── Палитра ────────────────────────────────────────────────────────────────
/// Фон окна.
pub const BG: Color32 = Color32::from_rgb(13, 11, 22);
/// Боковая панель (чуть темнее/холоднее фона).
pub const SIDEBAR: Color32 = Color32::from_rgb(17, 14, 29);
/// Карточки.
pub const SURFACE: Color32 = Color32::from_rgb(24, 20, 41);
/// Приподнятые элементы внутри карточек (кнопки, чипы).
pub const SURFACE_HI: Color32 = Color32::from_rgb(35, 29, 60);
/// Элементы при наведении.
pub const SURFACE_HOVER: Color32 = Color32::from_rgb(46, 38, 78);
/// Поля ввода и «колодцы» (логи).
pub const INPUT_BG: Color32 = Color32::from_rgb(15, 12, 27);

/// Основной акцент.
pub const ACCENT: Color32 = Color32::from_rgb(139, 92, 246);
pub const ACCENT_HOVER: Color32 = Color32::from_rgb(158, 118, 250);
pub const ACCENT_PRESSED: Color32 = Color32::from_rgb(118, 72, 226);
/// Светлый акцент для текста и значений на тёмном.
pub const ACCENT_TEXT: Color32 = Color32::from_rgb(196, 176, 255);

pub const TEXT: Color32 = Color32::from_rgb(240, 237, 250);
pub const TEXT_DIM: Color32 = Color32::from_rgb(170, 164, 196);
pub const TEXT_FAINT: Color32 = Color32::from_rgb(112, 106, 144);

pub const SUCCESS: Color32 = Color32::from_rgb(52, 224, 161);
pub const SUCCESS_BG: Color32 = Color32::from_rgb(26, 138, 100);
pub const SUCCESS_BG_HOVER: Color32 = Color32::from_rgb(33, 164, 120);
pub const DANGER: Color32 = Color32::from_rgb(255, 99, 132);
pub const DANGER_BG: Color32 = Color32::from_rgb(214, 55, 92);
pub const DANGER_BG_HOVER: Color32 = Color32::from_rgb(236, 72, 110);
pub const WARNING: Color32 = Color32::from_rgb(255, 196, 61);
pub const INFO: Color32 = Color32::from_rgb(86, 190, 255);

/// Цвет кольца фокуса клавиатуры (доступность).
pub const FOCUS_RING: Color32 = Color32::from_rgb(150, 215, 255);

// ── Размеры ────────────────────────────────────────────────────────────────
pub const RADIUS_CARD: f32 = 16.0;
pub const RADIUS_CONTROL: f32 = 10.0;
pub const RADIUS_NAV: f32 = 12.0;
pub const CARD_PADDING: f32 = 22.0;
pub const SECTION_GAP: f32 = 18.0;
pub const SIDEBAR_WIDTH: f32 = 208.0;
pub const CONTROL_HEIGHT: f32 = 40.0;
pub const BUTTON_HEIGHT: f32 = 46.0;

pub fn rounding(r: f32) -> Rounding {
    Rounding::same(r)
}

/// Прозрачность цвета (для hover/glow-эффектов).
pub fn with_alpha(c: Color32, a: u8) -> Color32 {
    Color32::from_rgba_unmultiplied(c.r(), c.g(), c.b(), a)
}

/// Линейная интерполяция цветов (для плавных анимаций наведения).
pub fn mix(a: Color32, b: Color32, t: f32) -> Color32 {
    let t = t.clamp(0.0, 1.0);
    let l = |x: u8, y: u8| (x as f32 + (y as f32 - x as f32) * t).round() as u8;
    Color32::from_rgb(l(a.r(), b.r()), l(a.g(), b.g()), l(a.b(), b.b()))
}

// ── Компоненты ─────────────────────────────────────────────────────────────
/// Карточка без обводки: тональная заливка + крупное скругление.
pub fn card(padding: f32) -> egui::Frame {
    egui::Frame::none()
        .fill(SURFACE)
        .rounding(rounding(RADIUS_CARD))
        .inner_margin(padding)
        .shadow(egui::epaint::Shadow {
            offset: egui::vec2(0.0, 6.0),
            blur: 20.0,
            spread: 0.0,
            color: Color32::from_black_alpha(70),
        })
}

/// Вложенная плашка внутри карточки.
pub fn inset(padding: f32) -> egui::Frame {
    egui::Frame::none()
        .fill(INPUT_BG)
        .rounding(rounding(RADIUS_CONTROL))
        .inner_margin(padding)
}

/// Баннер (подключение/ошибка): мягкая цветная заливка без обводки.
pub fn banner(color: Color32) -> egui::Frame {
    egui::Frame::none()
        .fill(with_alpha(color, 30))
        .rounding(rounding(RADIUS_CONTROL))
        .inner_margin(14.0)
}

/// Заголовок секции внутри карточки.
pub fn section_title(text: &str) -> egui::RichText {
    egui::RichText::new(text).size(18.0).strong().color(TEXT)
}

/// Подпись поля / вторичный текст.
pub fn dim(text: impl Into<String>) -> egui::RichText {
    egui::RichText::new(text.into()).size(14.0).color(TEXT_DIM)
}

/// Крупная кнопка действия с заливкой (без обводки).
pub fn action_button(text: &str, fill: Color32) -> egui::Button<'static> {
    egui::Button::new(
        egui::RichText::new(text.to_owned())
            .size(15.5)
            .strong()
            .color(Color32::WHITE),
    )
    .fill(fill)
    .stroke(Stroke::NONE)
    .rounding(rounding(RADIUS_CONTROL))
}

/// Применяет визуальную тему egui (без обводок виджетов, тональные состояния).
pub fn apply_visuals(ctx: &egui::Context) {
    let mut v = egui::Visuals::dark();
    v.override_text_color = Some(TEXT);
    v.panel_fill = BG;
    v.window_fill = SURFACE;
    v.window_stroke = Stroke::NONE;
    v.window_rounding = rounding(RADIUS_CARD);
    v.menu_rounding = rounding(RADIUS_CONTROL);
    v.extreme_bg_color = INPUT_BG;
    v.faint_bg_color = SURFACE_HI;
    v.hyperlink_color = ACCENT_TEXT;
    v.popup_shadow = egui::epaint::Shadow {
        offset: egui::vec2(0.0, 8.0),
        blur: 24.0,
        spread: 0.0,
        color: Color32::from_black_alpha(110),
    };

    let r = rounding(RADIUS_CONTROL);
    let w = &mut v.widgets;

    w.noninteractive.bg_fill = SURFACE;
    w.noninteractive.weak_bg_fill = SURFACE;
    w.noninteractive.bg_stroke = Stroke::new(1.0_f32, with_alpha(ACCENT_TEXT, 18)); // тонкие разделители
    w.noninteractive.fg_stroke = Stroke::new(1.0_f32, TEXT_DIM);
    w.noninteractive.rounding = r;

    w.inactive.bg_fill = SURFACE_HI;
    w.inactive.weak_bg_fill = SURFACE_HI;
    w.inactive.bg_stroke = Stroke::NONE;
    w.inactive.fg_stroke = Stroke::new(1.0_f32, TEXT);
    w.inactive.rounding = r;

    w.hovered.bg_fill = SURFACE_HOVER;
    w.hovered.weak_bg_fill = SURFACE_HOVER;
    w.hovered.bg_stroke = Stroke::NONE;
    w.hovered.fg_stroke = Stroke::new(1.0_f32, Color32::WHITE);
    w.hovered.rounding = r;
    w.hovered.expansion = 0.0;

    w.active.bg_fill = ACCENT_PRESSED;
    w.active.weak_bg_fill = ACCENT_PRESSED;
    w.active.bg_stroke = Stroke::NONE;
    w.active.fg_stroke = Stroke::new(1.0_f32, Color32::WHITE);
    w.active.rounding = r;
    w.active.expansion = 0.0;

    w.open.bg_fill = SURFACE_HOVER;
    w.open.weak_bg_fill = SURFACE_HOVER;
    w.open.bg_stroke = Stroke::NONE;
    w.open.rounding = r;

    v.selection.bg_fill = with_alpha(ACCENT, 140);
    v.selection.stroke = Stroke::new(1.0_f32, ACCENT_TEXT);

    ctx.set_visuals(v);
    ctx.style_mut(|s| {
        s.spacing.item_spacing = egui::vec2(10.0, 10.0);
        s.spacing.button_padding = egui::vec2(14.0, 7.0);
        s.spacing.interact_size.y = 34.0;
        s.spacing.slider_width = 120.0;
        s.spacing.combo_width = 160.0;
        s.visuals.slider_trailing_fill = true;
    });
}
