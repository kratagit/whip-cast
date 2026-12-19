//! The overlay UI, rebuilt natively after `WhipCast/menu.html` and the MediaMTX player bar:
//!
//! - a hamburger button (top left) opening the settings sidebar: stream URL, mode, hotkeys,
//!   offsets, presets, config file actions, "Save and Restart Stream", "Exit Application";
//! - a player bar along the bottom: play/pause, mute, volume, live badge, fullscreen;
//! - full-window "Connecting" / "Offline" screens while there is no live picture;
//! - the menu's status line (green, or red for errors) for the results of its actions.
//!
//! The hamburger and the bar fade out after 2 s without mouse movement, like the original, and
//! the menu and hamburger sit on frosted glass (`backdrop-filter`), blurred by the renderer.

use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use egui::{Align2, Color32, CornerRadius, Pos2, Rect, RichText, Sense, Stroke, Vec2, vec2};

use crate::config::{Config, Placement};
use crate::whep::{Shared, StreamState};

// The palette of menu.html's CSS variables.
const GLASS: Color32 = Color32::from_rgba_premultiplied(15, 15, 19, 191); // rgba(20,20,25,.75)
const GLASS_HOVER: Color32 = Color32::from_rgba_premultiplied(34, 34, 43, 217); // rgba(40,40,50,.85)
const BORDER: Color32 = Color32::from_rgba_premultiplied(26, 26, 26, 26); // rgba(255,255,255,.1)
const BOX_BG: Color32 = Color32::from_rgba_premultiplied(0, 0, 0, 51); // rgba(0,0,0,.2)
const TEXT: Color32 = Color32::from_rgb(0xE0, 0xE0, 0xE0);
const LABEL: Color32 = Color32::from_rgb(0xB9, 0xBB, 0xBE);
const MUTED: Color32 = Color32::from_rgb(0x9c, 0xa3, 0xaf);
const ACCENT: Color32 = Color32::from_rgb(0x58, 0x65, 0xF2);
const ACCENT_HOVER: Color32 = Color32::from_rgb(0x47, 0x52, 0xC4);
const DANGER: Color32 = Color32::from_rgb(0xED, 0x42, 0x45);
const DANGER_HOVER: Color32 = Color32::from_rgb(0xC9, 0x38, 0x3A);
const GREY: Color32 = Color32::from_rgb(0x4F, 0x54, 0x5C);
const GREY_HOVER: Color32 = Color32::from_rgb(0x68, 0x6D, 0x73);
const SWITCH_OFF: Color32 = Color32::from_rgb(0x36, 0x39, 0x3F);
const OK_GREEN: Color32 = Color32::from_rgb(0x43, 0xB5, 0x81);
const SCREEN_BG: Color32 = Color32::from_rgb(0x0f, 0x0f, 0x12);
const LIVE_RED: Color32 = Color32::from_rgb(0xE5, 0x39, 0x35);

/// The hamburger hides after this long without mouse movement (menu.html: 2000 ms).
const HIDE_AFTER: Duration = Duration::from_millis(2000);
const SIDEBAR_WIDTH: f32 = 320.0;
const BAR_HEIGHT: f32 = 52.0;

pub enum Action {
    SaveAndRestart(Config),
    SavePreset(usize, Placement),
    LoadPreset(usize),
    CopyConfig,
    OpenConfigFolder,
    ToggleFullscreen,
    Exit,
}

/// A rectangle (in points) whose backdrop the renderer should blur.
#[derive(Clone, Copy)]
pub struct Glass {
    pub rect: Rect,
    pub radius: f32,
    pub opacity: f32,
}

/// Text fields as typed; numbers are parsed only when saving, as `parseInt(...) || 0` does.
struct Form {
    url: String,
    attach: bool,
    hotkey_stream: String,
    hotkey_mode: String,
    offset_x: String,
    offset_y: String,
    margin_right: String,
    margin_bottom: String,
}

/// JavaScript's `parseInt(s) || 0`: leading integer, anything unparsable is 0.
fn parse_int(s: &str) -> i64 {
    let t = s.trim();
    let end = t
        .char_indices()
        .find(|&(i, c)| !(c.is_ascii_digit() || (i == 0 && (c == '-' || c == '+'))))
        .map_or(t.len(), |(i, _)| i);
    t[..end].parse().unwrap_or(0)
}

impl Form {
    fn from(c: &Config) -> Self {
        Self {
            url: c.stream_url.clone(),
            attach: c.attach_to_window,
            hotkey_stream: c.hotkey_toggle_stream.clone(),
            hotkey_mode: c.hotkey_toggle_mode.clone(),
            offset_x: c.placement.offset_x.to_string(),
            offset_y: c.placement.offset_y.to_string(),
            margin_right: c.placement.margin_right.to_string(),
            margin_bottom: c.placement.margin_bottom.to_string(),
        }
    }

    fn placement(&self) -> Placement {
        Placement {
            offset_x: parse_int(&self.offset_x),
            offset_y: parse_int(&self.offset_y),
            margin_right: parse_int(&self.margin_right),
            margin_bottom: parse_int(&self.margin_bottom),
        }
    }

    /// `gatherForm()`: an empty URL keeps the saved one.
    fn to_config(&self, base: &Config) -> Config {
        let url = self.url.trim();
        Config {
            attach_to_window: self.attach,
            stream_url: if url.is_empty() { base.stream_url.clone() } else { url.to_owned() },
            hotkey_toggle_stream: self.hotkey_stream.clone(),
            hotkey_toggle_mode: self.hotkey_mode.clone(),
            placement: self.placement(),
            presets: base.presets,
        }
    }
}

pub struct Panel {
    pub menu_open: bool,
    last_activity: Instant,
    form: Form,
    status: Option<(String, bool, Instant)>,
}

fn ease_out(t: f32) -> f32 {
    1.0 - (1.0 - t).powi(4)
}

impl Panel {
    pub fn new(config: &Config) -> Self {
        Self { menu_open: false, last_activity: Instant::now(), form: Form::from(config), status: None }
    }

    /// Mouse moved or a key was pressed: show the controls again.
    pub fn activity(&mut self) {
        self.last_activity = Instant::now();
    }

    pub fn reload(&mut self, config: &Config) {
        self.form = Form::from(config);
    }

    /// `showStatus()`: the green (or red) line under the logo, faded out after 3 s.
    pub fn status(&mut self, text: impl Into<String>, is_error: bool) {
        self.status = Some((text.into(), is_error, Instant::now()));
    }

    pub fn style(ctx: &egui::Context) {
        ctx.set_fonts(fonts());
        ctx.all_styles_mut(|style| {
            style.visuals = egui::Visuals::dark();
            style.visuals.override_text_color = Some(TEXT);
            style.visuals.extreme_bg_color = Color32::from_black_alpha(128);
            style.visuals.selection.bg_fill = ACCENT.gamma_multiply(0.6);
            style.visuals.selection.stroke = Stroke::new(1.0, ACCENT);
            for w in [
                &mut style.visuals.widgets.inactive,
                &mut style.visuals.widgets.hovered,
                &mut style.visuals.widgets.active,
                &mut style.visuals.widgets.noninteractive,
            ] {
                w.corner_radius = CornerRadius::same(4);
                w.bg_stroke = Stroke::new(1.0, BORDER);
                w.expansion = 0.0;
            }
            style.visuals.widgets.hovered.bg_stroke = Stroke::new(1.0, BORDER);
            style.text_styles.insert(egui::TextStyle::Body, egui::FontId::proportional(14.0));
            style.spacing.item_spacing = vec2(10.0, 5.0);
            style.spacing.scroll.bar_width = 8.0;
            style.interaction.tooltip_delay = 0.5;
        });
    }

    /// Builds this frame's overlay. Returns the actions clicked and the glass rects to blur.
    pub fn ui(
        &mut self,
        ctx: &egui::Context,
        shared: &Shared,
        config: &Config,
        fullscreen: bool,
    ) -> (Vec<Action>, Vec<Glass>) {
        let mut actions = Vec::new();
        let mut glass = Vec::new();
        let state = shared.state();
        let idle = self.last_activity.elapsed();
        let active = self.menu_open || idle < HIDE_AFTER;
        if active && !self.menu_open {
            ctx.request_repaint_after(HIDE_AFTER.saturating_sub(idle) + Duration::from_millis(20));
        }

        if state != StreamState::Live {
            status_screen(ctx, state);
        } else if shared.paused.load(Ordering::Relaxed) {
            paused_badge(ctx);
        }

        // Sidebar slides in over 0.4 s (cubic-bezier(0.16, 1, 0.3, 1) is close to ease-out quart).
        let slide = ease_out(ctx.animate_bool_with_time(egui::Id::unique("sidebar_slide"), self.menu_open, 0.4));
        if active && state == StreamState::Live {
            self.player_bar(ctx, shared, fullscreen, (SIDEBAR_WIDTH * slide).max(0.0), &mut actions);
        }

        if slide > 0.001 {
            let x = -350.0 + 350.0 * slide;
            let rect = Rect::from_min_size(Pos2::new(x, 0.0), vec2(SIDEBAR_WIDTH, ctx.content_rect().height()));
            glass.push(Glass { rect, radius: 0.0, opacity: 1.0 });
            self.sidebar(ctx, rect, config, &mut actions);
        }

        // The hamburger fades over 0.3 s, as its CSS `transition: all 0.3s` does.
        // Like CSS `opacity: 0`, the hidden hamburger is invisible but still clickable.
        let shown = ctx.animate_bool_with_time(egui::Id::unique("hamburger_fade"), active, 0.3);
        let rect = Rect::from_min_size(Pos2::new(15.0, 15.0), vec2(40.0, 40.0));
        if shown > 0.001 {
            glass.push(Glass { rect, radius: 8.0, opacity: shown });
        }
        self.hamburger(ctx, rect, shown);

        // Double-click on the video toggles fullscreen, as on a browser <video>; a right click
        // anywhere on it opens or closes the menu, so it never hinges on finding the small button.
        if !ctx.is_pointer_over_egui() {
            if ctx.input(|i| i.pointer.button_double_clicked(egui::PointerButton::Primary)) {
                actions.push(Action::ToggleFullscreen);
            }
            if ctx.input(|i| i.pointer.button_clicked(egui::PointerButton::Secondary)) {
                self.toggle_menu();
            }
        }
        (actions, glass)
    }

    fn toggle_menu(&mut self) {
        self.menu_open = !self.menu_open;
        self.activity();
    }

    fn hamburger(&mut self, ctx: &egui::Context, rect: Rect, opacity: f32) {
        let morph = ctx.animate_bool_with_time(egui::Id::unique("hamburger_morph"), self.menu_open, 0.3);
        egui::Area::new(egui::Id::unique("hamburger"))
            .order(egui::Order::Foreground)
            .fixed_pos(rect.min)
            .show(ctx, |ui| {
                let (rect, resp) = ui.allocate_exact_size(rect.size(), Sense::click());
                let p = ui.painter();
                let bg = if resp.hovered() { GLASS_HOVER } else { GLASS };
                p.rect_filled(rect, CornerRadius::same(8), bg.gamma_multiply(opacity));
                p.rect_stroke(rect, CornerRadius::same(8), Stroke::new(1.0, BORDER.gamma_multiply(opacity)), egui::StrokeKind::Inside);
                // Three 20x2 lines, 5 px apart, turning into an X (lines 1 and 3 rotate ±45°,
                // the middle one fades), like the CSS transforms.
                let c = rect.center();
                let color = TEXT.gamma_multiply(opacity);
                let line = |center: Pos2, angle: f32, alpha: f32| {
                    let d = vec2(angle.cos(), angle.sin()) * 10.0;
                    p.line_segment([center - d, center + d], Stroke::new(2.0, color.gamma_multiply(alpha)));
                };
                let a = morph * std::f32::consts::FRAC_PI_4;
                line(c + vec2(0.0, -7.0 * (1.0 - morph)), a, 1.0);
                line(c, 0.0, 1.0 - morph);
                line(c + vec2(0.0, 7.0 * (1.0 - morph)), -a, 1.0);
                if resp.clicked() {
                    self.toggle_menu();
                }
            });
    }

    fn sidebar(&mut self, ctx: &egui::Context, rect: Rect, config: &Config, actions: &mut Vec<Action>) {
        egui::Area::new(egui::Id::unique("sidebar"))
            .order(egui::Order::Middle)
            .fixed_pos(rect.min)
            .show(ctx, |ui| {
                // Claim the whole panel first so clicks on its background never reach the video.
                ui.allocate_rect(rect, Sense::click());
                let p = ui.painter();
                p.rect_filled(rect, CornerRadius::ZERO, GLASS);
                p.line_segment([rect.right_top(), rect.right_bottom()], Stroke::new(1.0, BORDER));
                logo(p, Pos2::new(rect.min.x + 55.0 + (SIDEBAR_WIDTH - 55.0) / 2.0, 9.0 + 22.0));

                // padding: 60px 20px 20px. Everything scrolls together; when it fits, a
                // flex-grow spacer pushes the two big buttons to the bottom.
                let inner_x = (rect.min.x + 20.0, rect.max.x - 20.0);
                let view = Rect::from_min_max(Pos2::new(inner_x.0, 60.0), Pos2::new(inner_x.1 + 12.0, rect.max.y - 20.0));
                ui.scope_builder(egui::UiBuilder::new().max_rect(view), |ui| {
                    egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
                        let w = inner_x.1 - inner_x.0;
                        ui.set_width(w);
                        self.sidebar_form(ui, actions);
                        let buttons_h = 10.0 + 39.0 + 10.0 + 39.0 + 10.0;
                        let used = ui.min_rect().height();
                        ui.add_space((view.height() - used - buttons_h).max(0.0));
                        ui.spacing_mut().item_spacing.y = 0.0;
                        ui.add_space(10.0);
                        if css_button(ui, vec2(w, 39.0), "Save and Restart Stream", 14.0, ACCENT, ACCENT_HOVER).clicked() {
                            actions.push(Action::SaveAndRestart(self.form.to_config(config)));
                            self.menu_open = false;
                        }
                        ui.add_space(10.0);
                        if css_button(ui, vec2(w, 39.0), "Exit Application", 14.0, DANGER, DANGER_HOVER).clicked() {
                            actions.push(Action::Exit);
                        }
                        ui.add_space(10.0);
                    });
                });
            });
    }

    fn sidebar_form(&mut self, ui: &mut egui::Ui, actions: &mut Vec<Action>) {
        ui.spacing_mut().item_spacing.y = 0.0;
        let w = ui.available_width();

        // #status-msg
        let (text, color, alpha) = match &self.status {
            Some((t, err, since)) => {
                let e = since.elapsed().as_secs_f32();
                // opacity 1 for 3 s, then a 0.3 s fade, like the CSS transition.
                let a = if e < 3.0 { 1.0 } else { (1.0 - (e - 3.0) / 0.3).max(0.0) };
                if a > 0.0 {
                    ui.ctx().request_repaint_after(Duration::from_millis(if e < 3.0 { ((3.0 - e) * 1000.0) as u64 } else { 16 }));
                }
                (t.as_str(), if *err { DANGER } else { OK_GREEN }, a)
            }
            None => ("", OK_GREEN, 0.0),
        };
        let (r, _) = ui.allocate_exact_size(vec2(w, 15.0), Sense::hover());
        if alpha > 0.0 {
            ui.painter().text(r.center(), Align2::CENTER_CENTER, text, egui::FontId::proportional(12.0), color.gamma_multiply(alpha));
        }
        ui.add_space(10.0);

        form_group(ui, "Stream URL", &mut self.form.url, w, "Enter stream URL...");

        // .toggle-container
        boxed(ui, w, |ui| {
            ui.horizontal(|ui| {
                ui.label(RichText::new("Attach to Window").size(14.0).family(bold()).color(TEXT));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    switch(ui, &mut self.form.attach);
                });
            });
        });
        ui.add_space(15.0);

        let half = (w - 10.0) / 2.0;
        two_columns(ui, half, |ui, col| {
            if col == 0 {
                form_group(ui, "Toggle Stream Key", &mut self.form.hotkey_stream, half, "e.g. F8");
            } else {
                form_group(ui, "Toggle Mode Key", &mut self.form.hotkey_mode, half, "e.g. F8+F9");
            }
        });
        two_columns(ui, half, |ui, col| {
            if col == 0 {
                form_group(ui, "Offset X", &mut self.form.offset_x, half, "");
            } else {
                form_group(ui, "Offset Y", &mut self.form.offset_y, half, "");
            }
        });
        two_columns(ui, half, |ui, col| {
            if col == 0 {
                form_group(ui, "Margin Right", &mut self.form.margin_right, half, "");
            } else {
                form_group(ui, "Margin Bottom", &mut self.form.margin_bottom, half, "");
            }
        });

        label(ui, "Presets");
        let mut clicked = None;
        boxed(ui, w, |ui| {
            for i in 0..3 {
                if i > 0 {
                    ui.add_space(8.0);
                }
                ui.horizontal(|ui| {
                    ui.label(RichText::new(format!("Preset {}", i + 1)).size(13.0).family(bold()).color(TEXT));
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.spacing_mut().item_spacing.x = 5.0;
                        if css_button(ui, vec2(48.0, 24.0), "Load", 12.0, GREY, GREY_HOVER).clicked() {
                            clicked = Some((i, false));
                        }
                        if css_button(ui, vec2(48.0, 24.0), "Save", 12.0, GREY, GREY_HOVER).clicked() {
                            clicked = Some((i, true));
                        }
                    });
                });
            }
        });
        match clicked {
            Some((i, true)) => {
                actions.push(Action::SavePreset(i, self.form.placement()));
                self.status(format!("Preset {} saved!", i + 1), false);
            }
            Some((i, false)) => actions.push(Action::LoadPreset(i)),
            None => {}
        }
        ui.add_space(15.0);

        label(ui, "Config File");
        let half_btn = (w - 5.0) / 2.0;
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 5.0;
            if css_button(ui, vec2(half_btn, 30.0), "Copy", 12.0, GREY, GREY_HOVER)
                .on_hover_text("Copy config.json to the clipboard")
                .clicked()
            {
                actions.push(Action::CopyConfig);
            }
            if css_button(ui, vec2(half_btn, 30.0), "Show in Explorer", 12.0, GREY, GREY_HOVER)
                .on_hover_text("Select config.json in File Explorer")
                .clicked()
            {
                actions.push(Action::OpenConfigFolder);
            }
        });
        ui.add_space(15.0);
    }

    fn player_bar(&mut self, ctx: &egui::Context, shared: &Shared, fullscreen: bool, left: f32, actions: &mut Vec<Action>) {
        let screen = ctx.content_rect();
        let rect = Rect::from_min_max(Pos2::new(screen.min.x + left, screen.max.y - BAR_HEIGHT), screen.max);
        egui::Area::new(egui::Id::unique("player_bar"))
            .order(egui::Order::Middle)
            .fixed_pos(rect.min)
            .show(ctx, |ui| {
                // Fade from transparent to dark, so the bar reads over a bright picture.
                let p = ui.painter();
                let steps = 12;
                for s in 0..steps {
                    let t = s as f32 / steps as f32;
                    let band = Rect::from_min_max(
                        Pos2::new(rect.min.x, rect.min.y + rect.height() * t),
                        Pos2::new(rect.max.x, rect.min.y + rect.height() * (t + 1.0 / steps as f32)),
                    );
                    p.rect_filled(band, CornerRadius::ZERO, Color32::from_black_alpha((40.0 + 150.0 * t) as u8));
                }

                let row = Rect::from_min_max(rect.min + vec2(12.0, 8.0), rect.max - vec2(12.0, 8.0));
                ui.scope_builder(egui::UiBuilder::new().max_rect(row), |ui| {
                    ui.horizontal_centered(|ui| {
                        let paused = shared.paused.load(Ordering::Relaxed);
                        if icon_button(ui, if paused { Icon::Play } else { Icon::Pause }, if paused { "Play" } else { "Pause" }).clicked() {
                            shared.paused.store(!paused, Ordering::Relaxed);
                        }
                        let muted = shared.muted.load(Ordering::Relaxed) || shared.volume() == 0.0;
                        if icon_button(ui, if muted { Icon::Muted } else { Icon::Speaker }, if muted { "Unmute" } else { "Mute" }).clicked() {
                            if muted && shared.volume() == 0.0 {
                                shared.set_volume(1.0);
                            }
                            shared.muted.store(!muted, Ordering::Relaxed);
                        }
                        let mut volume = if shared.muted.load(Ordering::Relaxed) { 0.0 } else { shared.volume() };
                        ui.spacing_mut().slider_width = 90.0;
                        if ui.add(egui::Slider::new(&mut volume, 0.0..=1.0).show_value(false).trailing_fill(true)).changed() {
                            shared.set_volume(volume);
                            shared.muted.store(volume == 0.0, Ordering::Relaxed);
                        }
                        ui.add_space(8.0);
                        let (dot, _) = ui.allocate_exact_size(vec2(10.0, 10.0), Sense::hover());
                        ui.painter().circle_filled(dot.center(), 4.0, if paused { MUTED } else { LIVE_RED });
                        ui.label(RichText::new(if paused { "PAUSED" } else { "LIVE" }).size(13.0).family(bold()));

                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            let icon = if fullscreen { Icon::ExitFullscreen } else { Icon::Fullscreen };
                            if icon_button(ui, icon, if fullscreen { "Exit fullscreen" } else { "Fullscreen" }).clicked() {
                                actions.push(Action::ToggleFullscreen);
                            }
                        });
                    });
                });
            });
    }
}

/// The "WHIPCAST" logo: 37 px, heavy, 2 px letter spacing, #5865f2 → #a7b0f6 gradient.
/// egui has no gradient text, so each letter takes its colour from its position.
fn logo(p: &egui::Painter, center: Pos2) {
    let font = egui::FontId::new(37.0, egui::FontFamily::Name("logo".into()));
    let letters: Vec<_> = "WHIPCAST"
        .chars()
        .map(|c| p.layout_no_wrap(c.to_string(), font.clone(), Color32::WHITE))
        .collect();
    let spacing = 2.0;
    let total: f32 = letters.iter().map(|g| g.size().x).sum::<f32>() + spacing * (letters.len() - 1) as f32;
    let (from, to) = (ACCENT, Color32::from_rgb(0xa7, 0xb0, 0xf6));
    let mut x = center.x - total / 2.0;
    for g in letters {
        let mid = (x + g.size().x / 2.0 - (center.x - total / 2.0)) / total;
        let color = from.lerp_to_gamma(to, mid);
        let w = g.size().x;
        let pos = Pos2::new(x, center.y - g.size().y / 2.0);
        p.galley_with_override_text_color(pos, g, color);
        x += w + spacing;
    }
}

fn label(ui: &mut egui::Ui, text: &str) {
    ui.label(RichText::new(text).size(13.0).family(bold()).color(LABEL));
    ui.add_space(5.0);
}

/// `.form-group`: label, 5 px, input, 15 px.
fn form_group(ui: &mut egui::Ui, title: &str, value: &mut String, width: f32, hint: &str) {
    ui.vertical(|ui| {
        ui.set_width(width);
        label(ui, title);
        ui.add(
            egui::TextEdit::singleline(value)
                .desired_width(width)
                .margin(egui::Margin::symmetric(12, 8))
                .hint_text(hint),
        );
        ui.add_space(15.0);
    });
}

/// `.row`: two equal columns 10 px apart.
fn two_columns(ui: &mut egui::Ui, half: f32, mut add: impl FnMut(&mut egui::Ui, usize)) {
    ui.horizontal_top(|ui| {
        ui.spacing_mut().item_spacing.x = 10.0;
        for col in 0..2 {
            ui.allocate_ui(vec2(half, 200.0), |ui| add(ui, col));
        }
    });
}

/// `.toggle-container` / `.presets-container`: dark box, 1 px border, radius 6, padding 10.
fn boxed(ui: &mut egui::Ui, width: f32, add: impl FnOnce(&mut egui::Ui)) {
    egui::Frame::new()
        .fill(BOX_BG)
        .stroke(Stroke::new(1.0, BORDER))
        .corner_radius(CornerRadius::same(6))
        .inner_margin(egui::Margin::same(10))
        .show(ui, |ui| {
            ui.set_width(width - 22.0);
            add(ui);
        });
}

/// A CSS-like button: flat fill that changes on hover, bold centred text, radius 4.
fn css_button(ui: &mut egui::Ui, size: Vec2, text: &str, font_size: f32, fill: Color32, hover: Color32) -> egui::Response {
    let (rect, resp) = ui.allocate_exact_size(size, Sense::click());
    let bg = if resp.hovered() { hover } else { fill };
    ui.painter().rect_filled(rect, CornerRadius::same(4), bg);
    ui.painter().text(rect.center(), Align2::CENTER_CENTER, text, egui::FontId::new(font_size, bold()), Color32::WHITE);
    resp.on_hover_cursor(egui::CursorIcon::PointingHand)
}

/// `.switch`: 44x24 pill, #36393F off / accent on, 18 px white knob sliding 20 px in 0.4 s.
fn switch(ui: &mut egui::Ui, on: &mut bool) -> egui::Response {
    let (rect, mut resp) = ui.allocate_exact_size(vec2(44.0, 24.0), Sense::click());
    if resp.clicked() {
        *on = !*on;
        resp.mark_changed();
    }
    let t = ui.ctx().animate_bool_with_time(resp.id, *on, 0.4);
    ui.painter().rect_filled(rect, CornerRadius::same(12), SWITCH_OFF.lerp_to_gamma(ACCENT, t));
    let x = rect.left() + 3.0 + 9.0 + 20.0 * t;
    ui.painter().circle_filled(Pos2::new(x, rect.center().y), 9.0, Color32::WHITE);
    resp.on_hover_cursor(egui::CursorIcon::PointingHand)
}

/// Segoe UI (what `menu.html` asks for) when Windows has it, egui's built-in fonts otherwise.
/// A "bold" family stands in for CSS `font-weight: 600`.
fn fonts() -> egui::FontDefinitions {
    use egui::{FontData, FontFamily};
    let mut defs = egui::FontDefinitions::default();
    let fallback = defs.families.get(&FontFamily::Proportional).cloned().unwrap_or_default();
    let fonts_dir = std::env::var_os("WINDIR").map(|w| std::path::PathBuf::from(w).join("Fonts"));
    let load = |file: &str| fonts_dir.as_ref().and_then(|d| std::fs::read(d.join(file)).ok());

    let mut regular = fallback.clone();
    if let Some(bytes) = load("segoeui.ttf") {
        defs.font_data.insert("segoe".into(), std::sync::Arc::new(FontData::from_owned(bytes)));
        regular.insert(0, "segoe".into());
    }
    let mut bold = regular.clone();
    if let Some(bytes) = load("segoeuisb.ttf").or_else(|| load("segoeuib.ttf")) {
        defs.font_data.insert("segoe-bold".into(), std::sync::Arc::new(FontData::from_owned(bytes)));
        bold.insert(0, "segoe-bold".into());
    }
    let mut heavy = bold.clone();
    if let Some(bytes) = load("seguibl.ttf") {
        defs.font_data.insert("segoe-black".into(), std::sync::Arc::new(FontData::from_owned(bytes)));
        heavy.insert(0, "segoe-black".into());
    }
    defs.families.insert(FontFamily::Name("logo".into()), heavy);
    defs.families.insert(FontFamily::Proportional, regular);
    defs.families.insert(FontFamily::Name("bold".into()), bold);
    defs
}

fn bold() -> egui::FontFamily {
    egui::FontFamily::Name("bold".into())
}

fn status_screen(ctx: &egui::Context, state: StreamState) {
    let screen = ctx.content_rect();
    egui::Area::new(egui::Id::unique("status_screen"))
        .order(egui::Order::Background)
        .fixed_pos(Pos2::ZERO)
        .interactable(false)
        .show(ctx, |ui| {
            ui.painter().rect_filled(screen, CornerRadius::ZERO, SCREEN_BG);
            let c = screen.center();
            let (title, body) = match state {
                StreamState::Offline => (
                    "Stream is Offline",
                    "The streamer has not started broadcasting yet, or the stream has ended.",
                ),
                _ => ("Connecting to Stream", "Establishing a secure Peer-to-Peer connection..."),
            };
            let p = ui.painter();
            p.text(c + vec2(0.0, -40.0), Align2::CENTER_CENTER, title, egui::FontId::new(24.0, bold()), Color32::from_rgb(0xf3, 0xf4, 0xf6));
            p.text(c + vec2(0.0, -8.0), Align2::CENTER_CENTER, body, egui::FontId::proportional(14.0), MUTED);
            let t = ui.input(|i| i.time) as f32;
            if state == StreamState::Offline {
                // Three pulsing dots, as in the HTML version.
                for k in 0..3 {
                    let phase = ((t * 2.5 - k as f32 * 0.6).sin() * 0.5 + 0.5).clamp(0.35, 1.0);
                    p.circle_filled(c + vec2(-16.0 + 16.0 * k as f32, 28.0), 4.0, ACCENT.gamma_multiply(phase));
                }
                p.text(c + vec2(0.0, 56.0), Align2::CENTER_CENTER, "Auto-reconnecting when stream goes live...", egui::FontId::new(13.0, bold()), ACCENT);
            } else {
                // A ring with a rotating accent arc.
                let center = c + vec2(0.0, 32.0);
                p.circle_stroke(center, 14.0, Stroke::new(3.0, Color32::from_white_alpha(25)));
                let start = t * 6.0;
                let points: Vec<Pos2> = (0..=16)
                    .map(|i| {
                        let a = start + i as f32 / 16.0 * 1.6;
                        center + vec2(a.cos(), a.sin()) * 14.0
                    })
                    .collect();
                p.add(egui::Shape::line(points, Stroke::new(3.0, ACCENT)));
            }
            ui.ctx().request_repaint_after(Duration::from_millis(33));
        });
}

fn paused_badge(ctx: &egui::Context) {
    egui::Area::new(egui::Id::unique("paused"))
        .order(egui::Order::Background)
        .anchor(Align2::CENTER_CENTER, Vec2::ZERO)
        .interactable(false)
        .show(ctx, |ui| {
            let (rect, _) = ui.allocate_exact_size(vec2(72.0, 72.0), Sense::hover());
            ui.painter().circle_filled(rect.center(), 36.0, Color32::from_black_alpha(140));
            draw_icon(ui.painter(), Rect::from_center_size(rect.center(), vec2(30.0, 30.0)), Icon::Play, Color32::WHITE);
        });
}

#[derive(Clone, Copy)]
enum Icon {
    Play,
    Pause,
    Speaker,
    Muted,
    Fullscreen,
    ExitFullscreen,
}

fn icon_button(ui: &mut egui::Ui, icon: Icon, tooltip: &str) -> egui::Response {
    let (rect, resp) = ui.allocate_exact_size(vec2(34.0, 34.0), Sense::click());
    if resp.hovered() {
        ui.painter().rect_filled(rect, CornerRadius::same(6), Color32::from_white_alpha(25));
    }
    draw_icon(ui.painter(), rect.shrink(9.0), icon, Color32::WHITE);
    resp.on_hover_text(tooltip)
}

/// Icons drawn as shapes, so they look the same whatever fonts are available.
fn draw_icon(p: &egui::Painter, r: Rect, icon: Icon, color: Color32) {
    let s = Stroke::new(2.0, color);
    match icon {
        Icon::Play => {
            let pts = vec![r.left_top() + vec2(2.0, 0.0), r.right_center(), r.left_bottom() + vec2(2.0, 0.0)];
            p.add(egui::Shape::convex_polygon(pts, color, Stroke::NONE));
        }
        Icon::Pause => {
            let w = r.width() * 0.32;
            p.rect_filled(Rect::from_min_size(r.left_top() + vec2(1.0, 0.0), vec2(w, r.height())), CornerRadius::same(1), color);
            p.rect_filled(Rect::from_min_size(r.right_top() - vec2(w + 1.0, 0.0), vec2(w, r.height())), CornerRadius::same(1), color);
        }
        Icon::Speaker | Icon::Muted => {
            let h = r.height();
            let body = vec![
                r.left_top() + vec2(0.0, h * 0.32),
                r.left_top() + vec2(h * 0.22, h * 0.32),
                r.left_top() + vec2(h * 0.5, h * 0.05),
                r.left_top() + vec2(h * 0.5, h * 0.95),
                r.left_top() + vec2(h * 0.22, h * 0.68),
                r.left_top() + vec2(0.0, h * 0.68),
            ];
            p.add(egui::Shape::convex_polygon(body, color, Stroke::NONE));
            let c = r.left_center() + vec2(h * 0.5, 0.0);
            if matches!(icon, Icon::Muted) {
                let x = r.right_center() - vec2(h * 0.2, 0.0);
                p.line_segment([x + vec2(-4.0, -4.0), x + vec2(4.0, 4.0)], s);
                p.line_segment([x + vec2(-4.0, 4.0), x + vec2(4.0, -4.0)], s);
            } else {
                for radius in [h * 0.25, h * 0.45] {
                    let arc: Vec<Pos2> = (0..=8)
                        .map(|i| {
                            let a = -0.9 + 1.8 * i as f32 / 8.0;
                            c + vec2(a.cos(), a.sin()) * radius
                        })
                        .collect();
                    p.add(egui::Shape::line(arc, s));
                }
            }
        }
        Icon::Fullscreen | Icon::ExitFullscreen => {
            let l = r.width() * 0.35;
            let inward = matches!(icon, Icon::ExitFullscreen);
            for (corner, dx, dy) in [
                (r.left_top(), 1.0, 1.0),
                (r.right_top(), -1.0, 1.0),
                (r.left_bottom(), 1.0, -1.0),
                (r.right_bottom(), -1.0, -1.0),
            ] {
                let o = if inward { corner + vec2(dx * l, dy * l) } else { corner };
                let (sx, sy) = if inward { (-dx, -dy) } else { (dx, dy) };
                p.line_segment([o, o + vec2(sx * l, 0.0)], s);
                p.line_segment([o, o + vec2(0.0, sy * l)], s);
            }
        }
    }
}

