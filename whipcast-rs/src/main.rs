//! WhipCast: a low-latency WHEP stream viewer for Windows, native and browser-free.
//!
//! Threads: network (str0m WebRTC) → video decoder → UI (winit), and → audio (Opus → cpal).
//!
//! The decoder is Media Foundation on the GPU (DXVA), drawn with D3D11 without the picture
//! ever touching the CPU, under an egui overlay that reproduces the C# app's HTML menu. If
//! hardware decoding is unavailable (or `WHIPCAST_SOFTWARE=1`) it falls back to OpenH264 on
//! the CPU drawn with wgpu, without the overlay.
//!
//! Two run modes, as in the C# app: a normal window, or an overlay glued onto Discord's
//! window (owned by it, tracked at the fastest monitor's refresh rate). The window is rebuilt
//! when the mode changes; the stream keeps playing.
//!
//! Usage: `whipcast [STREAM_URL]`. The config lives in `%APPDATA%\whip-cast\config.json`,
//! shared with the C# build.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod audio;
mod config;
mod decode;
#[cfg(windows)]
mod hw;
#[cfg(windows)]
mod hw_blur;
#[cfg(windows)]
mod hw_ui;
mod render;
mod ui;
mod whep;
#[cfg(windows)]
mod win;

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::sync_channel;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use winit::application::ApplicationHandler;
use winit::event::{ElementState, KeyEvent, StartCause, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop, EventLoopProxy};
use winit::keyboard::{Key, NamedKey};
use winit::window::{Fullscreen, Window, WindowId};

use decode::{Slot, Stats};
use whep::Shared;

enum UserEvent {
    /// The decoder has a new picture.
    NewPicture,
    #[cfg(windows)]
    Hotkey(win::Hotkey),
}

enum Renderer {
    Software(render::Renderer),
    #[cfg(windows)]
    Hardware(hw::Renderer),
}

struct App {
    slot: Arc<Slot>,
    shared: Arc<Shared>,
    presented: Arc<AtomicU64>,
    window: Option<Arc<Window>>,
    renderer: Option<Renderer>,
    #[cfg(windows)]
    gpu: Option<Arc<hw::Gpu>>,
    store: config::Store,
    panel: ui::Panel,
    egui_ctx: egui::Context,
    egui_state: Option<egui_winit::State>,
    /// When egui next wants a frame without any input (fades, status line, spinner).
    next_repaint: Option<Instant>,

    /// Rebuild the window on the next tick (mode change, "Save and Restart").
    recreate: bool,
    /// The stream-visibility hotkey's state.
    visible: bool,
    /// Attached mode: Discord's window, our fullscreen state and the tracking cache.
    discord: Option<isize>,
    attached_fullscreen: bool,
    last_discord_rect: Option<(i32, i32, i32, i32)>,
    tick_interval: Duration,
    next_tick: Instant,
}

impl App {
    fn attach(&self) -> bool {
        cfg!(windows) && self.store.config.attach_to_window
    }

    #[cfg(windows)]
    fn own_hwnd(&self) -> Option<isize> {
        use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
        match self.window.as_ref()?.window_handle().ok()?.as_raw() {
            RawWindowHandle::Win32(h) => Some(h.hwnd.get()),
            _ => None,
        }
    }

    fn close_window(&mut self) {
        self.renderer = None;
        self.egui_state = None;
        self.window = None;
        self.attached_fullscreen = false;
    }

    /// `StartStreamCycle()`: (re)creates the window for the current mode. In attached mode
    /// it may create nothing (Discord missing, minimized or hidden); the tick retries.
    fn start_cycle(&mut self, event_loop: &ActiveEventLoop) {
        self.close_window();
        let title = format!("WhipCast - {}", self.store.config.stream_url);
        #[allow(unused_mut)]
        let mut attrs = Window::default_attributes().with_title(title).with_visible(false);
        #[cfg(windows)]
        {
            use winit::platform::windows::{IconExtWindows, WindowAttributesExtWindows};
            if let Ok(icon) = winit::window::Icon::from_resource(1, None) {
                attrs = attrs.with_window_icon(Some(icon.clone())).with_taskbar_icon(Some(icon));
            }
            if self.attach() {
                self.discord = win::find_discord();
                let Some(discord) = self.discord else { return };
                if win::is_iconic(discord) || !win::is_visible(discord) {
                    return; // the tick creates the window once Discord is restored
                }
                let Some(d) = win::window_rect(discord) else { return };
                let r = win::overlay_rect(d, self.store.config.placement);
                self.last_discord_rect = None;
                attrs = attrs
                    .with_decorations(false)
                    .with_skip_taskbar(true)
                    .with_owner_window(discord)
                    .with_position(winit::dpi::PhysicalPosition::new(r.x, r.y))
                    .with_inner_size(winit::dpi::PhysicalSize::new(r.w as u32, r.h as u32));
            } else {
                attrs = attrs.with_inner_size(winit::dpi::LogicalSize::new(1280.0, 720.0));
                // CenterScreen, as the C# form.
                if let Some(m) = event_loop.primary_monitor() {
                    let scale = m.scale_factor();
                    let (w, h) = ((1280.0 * scale) as i32, (720.0 * scale) as i32);
                    let (p, s) = (m.position(), m.size());
                    attrs = attrs.with_position(winit::dpi::PhysicalPosition::new(
                        p.x + (s.width as i32 - w) / 2,
                        p.y + (s.height as i32 - h) / 2,
                    ));
                }
            }
        }
        #[cfg(not(windows))]
        {
            attrs = attrs.with_inner_size(winit::dpi::LogicalSize::new(1280.0, 720.0));
        }

        let window = match event_loop.create_window(attrs) {
            Ok(w) => Arc::new(w),
            Err(e) => {
                eprintln!("[main] create window: {e}");
                return;
            }
        };
        self.window = Some(window.clone());
        #[cfg(windows)]
        if let (false, Some(h)) = (self.attach(), self.own_hwnd()) {
            win::dark_title_bar(h);
        }
        self.renderer = Some(self.create_renderer(&window));
        // A fresh egui context per window: egui uploads its font atlas once per context, and
        // the new renderer starts with no textures, so reusing the old context would leave the
        // menu and controls undrawn (only their glass blur showed) after a mode switch.
        self.egui_ctx = egui::Context::default();
        ui::Panel::style(&self.egui_ctx);
        self.egui_state = Some(egui_winit::State::new(
            self.egui_ctx.clone(),
            egui::ViewportId::ROOT,
            &window,
            Some(window.scale_factor() as f32),
            None,
            None,
        ));
        if self.visible {
            window.set_visible(true);
        }
        // winit rewrites the extended style when it shows the window, so mark it as a tool
        // window (no taskbar button, no Alt+Tab entry) only now.
        #[cfg(windows)]
        if let (true, Some(h)) = (self.attach(), self.own_hwnd()) {
            win::make_tool_window(h);
        }
        window.request_redraw();
    }

    fn create_renderer(&self, window: &Arc<Window>) -> Renderer {
        #[cfg(windows)]
        if let (Some(gpu), Some(h)) = (&self.gpu, self.own_hwnd()) {
            let size = window.inner_size();
            match hw::Renderer::new(gpu.clone(), win::hwnd(h), size.width, size.height) {
                Ok(r) => return Renderer::Hardware(r),
                Err(e) => panic!("D3D11 renderer failed after the decoder was set up: {e}"),
            }
        }
        Renderer::Software(render::Renderer::new(window.clone()))
    }

    fn is_fullscreen(&self) -> bool {
        if self.attach() {
            self.attached_fullscreen
        } else {
            self.window.as_ref().is_some_and(|w| w.fullscreen().is_some())
        }
    }

    /// Fullscreen differs per mode, as in `OverlayForm_FullscreenStateChanged`.
    fn toggle_fullscreen(&mut self) {
        #[cfg(windows)]
        if self.attach() {
            let (Some(h), Some(discord)) = (self.own_hwnd(), self.discord) else { return };
            if self.attached_fullscreen {
                win::leave_attached_fullscreen(h, discord);
                self.attached_fullscreen = false;
                // Discord did not move meanwhile, so force the tick to re-place us.
                self.last_discord_rect = None;
            } else {
                win::enter_attached_fullscreen(h, discord);
                self.attached_fullscreen = true;
            }
            return;
        }
        if let Some(w) = &self.window {
            let fs = w.fullscreen().is_none().then_some(Fullscreen::Borderless(None));
            w.set_fullscreen(fs);
        }
    }

    /// `LoopTimer_Tick()`'s attached-mode tracking.
    #[cfg(windows)]
    fn tick(&mut self, event_loop: &ActiveEventLoop) {
        if !self.attach() {
            return;
        }
        let discord = match self.discord {
            Some(d) if win::is_window(d) => d,
            _ => {
                // Discord closed (or never found): look again, drop the overlay meanwhile.
                self.discord = win::find_discord();
                if self.discord.is_none() && self.window.is_some() {
                    self.close_window();
                }
                return;
            }
        };
        let Some(own) = self.own_hwnd() else {
            if !win::is_iconic(discord) && win::is_visible(discord) {
                self.start_cycle(event_loop);
            }
            return;
        };
        if self.attached_fullscreen {
            return;
        }
        if win::is_iconic(discord) {
            // Minimized: Windows hides owned windows itself; hiding them here would break
            // the restore.
        } else if !win::is_visible(discord) {
            // Hidden to the tray: Windows does not hide owned windows then, so we must.
            if win::is_visible(own) {
                win::show(own, false);
            }
            self.last_discord_rect = None;
        } else if self.visible {
            if let Some(d) = win::window_rect(discord) {
                let key = (d.x, d.y, d.w, d.h);
                if self.last_discord_rect != Some(key) {
                    self.last_discord_rect = Some(key);
                    win::place(own, win::overlay_rect(d, self.store.config.placement));
                }
            }
        } else if win::is_visible(own) {
            win::show(own, false);
        }
    }

    #[cfg(windows)]
    fn on_hotkey(&mut self, hotkey: win::Hotkey, event_loop: &ActiveEventLoop) {
        match hotkey {
            win::Hotkey::ToggleStream => {
                self.visible = !self.visible;
                if let Some(h) = self.own_hwnd() {
                    win::show(h, self.visible);
                    if self.visible {
                        self.last_discord_rect = None;
                    }
                } else if !self.attach() && self.visible {
                    self.start_cycle(event_loop);
                }
            }
            win::Hotkey::ToggleMode => {
                self.store.config.attach_to_window = !self.store.config.attach_to_window;
                let _ = self.store.save();
                self.panel.reload(&self.store.config);
                self.recreate = true;
            }
            win::Hotkey::OpenSettings => {
                if !self.visible {
                    self.on_hotkey(win::Hotkey::ToggleStream, event_loop);
                }
                self.panel.menu_open = true;
                self.panel.activity();
                if let Some(w) = &self.window {
                    w.focus_window();
                    w.request_redraw();
                }
            }
            win::Hotkey::Exit => event_loop.exit(),
        }
        win::TRAY_VISIBLE.store(self.visible, Ordering::Relaxed);
        win::TRAY_ATTACHED.store(self.store.config.attach_to_window, Ordering::Relaxed);
    }

    fn apply_hotkeys(&self) {
        #[cfg(windows)]
        win::set_hotkeys(&self.store.config.hotkey_toggle_stream, &self.store.config.hotkey_toggle_mode);
    }

    fn redraw(&mut self, event_loop: &ActiveEventLoop) {
        let Some(window) = self.window.clone() else { return };
        match self.renderer.as_mut() {
            None => {}
            Some(Renderer::Software(r)) => {
                // Take the picture out so the decoder never waits on the GPU upload.
                let picture = self.slot.picture.lock().unwrap().take();
                if let Some(p) = &picture {
                    r.upload(p);
                    self.presented.fetch_add(1, Ordering::Relaxed);
                }
                r.draw();
            }
            #[cfg(windows)]
            Some(Renderer::Hardware(_)) => {
                if self.slot.fresh.swap(false, Ordering::AcqRel) {
                    self.presented.fetch_add(1, Ordering::Relaxed);
                }
                let fullscreen = self.is_fullscreen();
                let Some(state) = self.egui_state.as_mut() else { return };
                let input = state.take_egui_input(&window);
                let (panel, shared, store) = (&mut self.panel, &self.shared, &self.store);
                let mut actions = Vec::new();
                let mut glass = Vec::new();
                let output = self.egui_ctx.run_ui(input, |ui| {
                    (actions, glass) = panel.ui(ui.ctx(), shared, &store.config, fullscreen);
                    // Clipboard output belongs to this pass, so copy here rather than later.
                    if actions.iter().any(|a| matches!(a, ui::Action::CopyConfig)) {
                        ui.ctx().copy_text(store.to_json());
                    }
                });
                state.handle_platform_output(&window, output.platform_output);
                let ppp = output.pixels_per_point;
                let primitives = self.egui_ctx.tessellate(output.shapes, ppp);
                let glass: Vec<_> = glass
                    .iter()
                    .map(|g| hw_blur::GlassRect {
                        x0: g.rect.min.x * ppp,
                        y0: g.rect.min.y * ppp,
                        x1: g.rect.max.x * ppp,
                        y1: g.rect.max.y * ppp,
                        radius: g.radius * ppp,
                        opacity: g.opacity,
                    })
                    .collect();
                let Some(Renderer::Hardware(r)) = self.renderer.as_mut() else { return };
                r.set_textures(&output.textures_delta);
                r.draw(Some((&primitives, ppp)), &glass);
                r.free_textures(&output.textures_delta);

                self.next_repaint = None;
                if let Some(vp) = output.viewport_output.get(&egui::ViewportId::ROOT) {
                    if vp.repaint_delay.is_zero() {
                        window.request_redraw();
                    } else if vp.repaint_delay < Duration::from_secs(60) {
                        self.next_repaint = Some(Instant::now() + vp.repaint_delay);
                    }
                }
                for action in actions {
                    self.handle(action, event_loop);
                }
            }
        }
    }

    fn handle(&mut self, action: ui::Action, event_loop: &ActiveEventLoop) {
        match action {
            ui::Action::SaveAndRestart(config) => {
                // SAVE_AND_RESTART → RequestRestart: save, reload hotkeys, rebuild, reconnect.
                let url = config.stream_url.clone();
                self.store.config = config;
                if let Err(e) = self.store.save() {
                    self.panel.status(format!("Could not save config: {e}"), true);
                }
                self.panel.reload(&self.store.config);
                self.apply_hotkeys();
                self.shared.restart(url);
                self.recreate = true;
                #[cfg(windows)]
                win::TRAY_ATTACHED.store(self.store.config.attach_to_window, Ordering::Relaxed);
            }
            ui::Action::SavePreset(i, placement) => {
                self.store.config.presets[i] = placement;
                if let Err(e) = self.store.save() {
                    self.panel.status(format!("Could not save config: {e}"), true);
                }
            }
            ui::Action::LoadPreset(i) => {
                // LOAD_PRESET: copy the preset into the live offsets, save, restart.
                self.store.config.placement = self.store.config.presets[i];
                self.panel.reload(&self.store.config);
                if let Err(e) = self.store.save() {
                    self.panel.status(format!("Could not save config: {e}"), true);
                }
                self.shared.restart(self.store.config.stream_url.clone());
                self.recreate = true;
            }
            ui::Action::CopyConfig => self.panel.status("Config copied to clipboard", false),
            ui::Action::OpenConfigFolder => {
                let path = config::path();
                let result = if path.exists() {
                    std::process::Command::new("explorer").arg(format!("/select,{}", path.display())).spawn()
                } else {
                    let dir = path.parent().unwrap_or(&path).to_path_buf();
                    let _ = std::fs::create_dir_all(&dir);
                    std::process::Command::new("explorer").arg(dir).spawn()
                };
                if let Err(e) = result {
                    self.panel.status(format!("Could not open Explorer: {e}"), true);
                }
            }
            ui::Action::ToggleFullscreen => self.toggle_fullscreen(),
            ui::Action::Exit => event_loop.exit(),
        }
        if let Some(w) = &self.window {
            w.request_redraw();
        }
    }

    /// Keyboard shortcuts while the window has focus and no text field is being edited.
    fn shortcut(&mut self, key: &Key) {
        let typing = self.egui_ctx.egui_wants_keyboard_input();
        match key {
            Key::Named(NamedKey::F11) => self.toggle_fullscreen(),
            Key::Named(NamedKey::Escape) => {
                if self.panel.menu_open {
                    self.panel.menu_open = false;
                } else if self.is_fullscreen() {
                    self.toggle_fullscreen();
                }
            }
            Key::Named(NamedKey::Space) if !typing => {
                let paused = self.shared.paused.load(Ordering::Relaxed);
                self.shared.paused.store(!paused, Ordering::Relaxed);
            }
            Key::Character(c) if !typing && c.eq_ignore_ascii_case("m") => {
                let muted = self.shared.muted.load(Ordering::Relaxed);
                self.shared.muted.store(!muted, Ordering::Relaxed);
            }
            _ => return,
        }
        self.panel.activity();
    }
}

impl ApplicationHandler<UserEvent> for App {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.window.is_none() {
            self.tick_interval = tick_interval(event_loop);
            eprintln!("[main] tracking tick every {} ms", self.tick_interval.as_millis());
            self.start_cycle(event_loop);
            self.next_tick = Instant::now() + self.tick_interval;
        }
    }

    fn new_events(&mut self, event_loop: &ActiveEventLoop, cause: StartCause) {
        if !matches!(cause, StartCause::ResumeTimeReached { .. }) {
            return;
        }
        let now = Instant::now();
        if now >= self.next_tick {
            self.next_tick = now + self.tick_interval;
            if self.recreate {
                self.recreate = false;
                self.start_cycle(event_loop);
            } else {
                #[cfg(windows)]
                self.tick(event_loop);
            }
        }
        if self.next_repaint.is_some_and(|t| now >= t) {
            self.next_repaint = None;
            if let Some(w) = &self.window {
                w.request_redraw();
            }
        }
    }

    fn user_event(&mut self, event_loop: &ActiveEventLoop, event: UserEvent) {
        match event {
            UserEvent::NewPicture => {
                if let Some(w) = &self.window {
                    w.request_redraw();
                }
            }
            #[cfg(windows)]
            UserEvent::Hotkey(h) => self.on_hotkey(h, event_loop),
        }
        let _ = event_loop;
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        // Wake for the tracking tick (attached mode, or a pending rebuild) and for egui.
        let mut wake = self.next_repaint;
        if self.attach() || self.recreate {
            wake = Some(wake.map_or(self.next_tick, |t| t.min(self.next_tick)));
        }
        event_loop.set_control_flow(match wake {
            Some(t) => ControlFlow::WaitUntil(t),
            None => ControlFlow::Wait,
        });
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, id: WindowId, event: WindowEvent) {
        let Some(window) = self.window.clone() else { return };
        if window.id() != id {
            return;
        }
        if !matches!(event, WindowEvent::RedrawRequested) {
            if let Some(state) = self.egui_state.as_mut() {
                let response = state.on_window_event(&window, &event);
                if response.repaint {
                    window.request_redraw();
                }
            }
        }
        match event {
            // Closing the window is closing the app (OnFormClosing → RequestExit).
            WindowEvent::CloseRequested => event_loop.exit(),
            WindowEvent::Resized(size) => {
                match self.renderer.as_mut() {
                    Some(Renderer::Software(r)) => r.resize(size.width, size.height),
                    #[cfg(windows)]
                    Some(Renderer::Hardware(r)) => r.resize(size.width, size.height),
                    None => {}
                }
                window.request_redraw();
            }
            WindowEvent::CursorMoved { .. } => {
                self.panel.activity();
                window.request_redraw();
            }
            WindowEvent::KeyboardInput { event, .. } => {
                // Global hotkeys while our own window has focus (see `win::feed_key`).
                #[cfg(windows)]
                {
                    use winit::platform::scancode::PhysicalKeyExtScancode;
                    if let Some(vk) = event.physical_key.to_scancode().and_then(win::scancode_to_vk) {
                        win::feed_key(win::KeySource::Window, vk, event.state == ElementState::Pressed);
                    }
                }
                if let KeyEvent { logical_key, state: ElementState::Pressed, repeat: false, .. } = &event {
                    self.shortcut(logical_key);
                    window.request_redraw();
                }
            }
            WindowEvent::RedrawRequested => self.redraw(event_loop),
            _ => {}
        }
    }
}

fn spawn_network(shared: Arc<Shared>, sinks: whep::Sinks) {
    thread::Builder::new()
        .name("network".into())
        .spawn(move || loop {
            shared.take_restart();
            match whep::run(&shared, sinks.clone()) {
                Ok(()) => eprintln!("[whep] session ended, reconnecting"),
                Err(e) => eprintln!("[whep] {e}, retrying in 2 s"),
            }
            shared.connected.store(false, Ordering::Relaxed);
            // Wait before retrying, but reconnect at once when the user asks for a restart.
            for _ in 0..20 {
                if shared.restart_requested() {
                    break;
                }
                thread::sleep(Duration::from_millis(100));
            }
        })
        .expect("spawn network thread");
}

fn spawn_decoder(
    rx: std::sync::mpsc::Receiver<whep::AccessUnit>,
    slot: Arc<Slot>,
    shared: Arc<Shared>,
    proxy: EventLoopProxy<UserEvent>,
    #[cfg(windows)] gpu: Option<Arc<hw::Gpu>>,
) {
    thread::Builder::new()
        .name("decoder".into())
        .spawn(move || {
            let wake = || {
                let _ = proxy.send_event(UserEvent::NewPicture);
            };
            #[cfg(windows)]
            if let Some(gpu) = gpu {
                if let Err(e) = decode::run_hw(rx, &slot, &shared, &gpu, wake) {
                    eprintln!("[hw] fatal: {e}");
                }
                return;
            }
            if let Err(e) = decode::run(rx, &slot, &shared, wake) {
                eprintln!("[decode] fatal: {e}");
            }
        })
        .expect("spawn decoder thread");
}

/// Sets up D3D11 + Media Foundation; `None` means use the software path.
#[cfg(windows)]
fn hardware_gpu() -> Option<Arc<hw::Gpu>> {
    if std::env::var_os("WHIPCAST_SOFTWARE").is_some() {
        eprintln!("[main] WHIPCAST_SOFTWARE set: OpenH264 + wgpu");
        return None;
    }
    let gpu = match hw::Gpu::new() {
        Ok(g) => Arc::new(g),
        Err(e) => {
            eprintln!("[main] no D3D11 video device ({e}): OpenH264 + wgpu");
            return None;
        }
    };
    // Probe the decoder on a scratch thread: it initializes COM as MTA, while the UI thread
    // must stay free for winit's STA (drag and drop).
    let probe = gpu.clone();
    match thread::spawn(move || hw::Decoder::new(&probe).map(drop)).join() {
        Ok(Ok(())) => {
            eprintln!("[main] hardware decoding (Media Foundation) on {}", gpu.adapter_name());
            Some(gpu)
        }
        Ok(Err(e)) => {
            eprintln!("[main] hardware H.264 decoder unavailable ({e}): OpenH264 + wgpu");
            None
        }
        Err(_) => None,
    }
}

/// Prints throughput once every two seconds: decoded/presented fps and mean decode time.
fn spawn_stats(slot: Arc<Slot>, presented: Arc<AtomicU64>, shared: Arc<Shared>) {
    thread::spawn(move || {
        let mut last = (0u64, 0u64, 0u64, 0u64, 0u64);
        let mut t = Instant::now();
        loop {
            thread::sleep(Duration::from_secs(2));
            let s = slot.stats.lock().unwrap();
            let (dec, us, over, bad) = (s.decoded, s.decode_micros, s.overwritten, s.concealed + s.errors);
            drop(s);
            let shown = presented.load(Ordering::Relaxed);
            let secs = t.elapsed().as_secs_f64();
            t = Instant::now();
            let d = dec - last.0;
            if shared.connected.load(Ordering::Relaxed) || d > 0 {
                eprintln!(
                    "[stats] decoded {:.1} fps, shown {:.1} fps, skipped {}, damaged {}, decode {:.2} ms avg",
                    d as f64 / secs,
                    (shown - last.1) as f64 / secs,
                    over - last.3,
                    bad - last.4,
                    if d > 0 { (us - last.2) as f64 / d as f64 / 1000.0 } else { 0.0 },
                );
            }
            last = (dec, shown, us, over, bad);
        }
    });
}

/// The fastest refresh interval among the monitors (`GetFastestMonitorRefreshRate`), at least
/// 60 Hz: the attached overlay follows Discord at that rate.
fn tick_interval(event_loop: &ActiveEventLoop) -> Duration {
    let hz = event_loop
        .available_monitors()
        .filter_map(|m| m.refresh_rate_millihertz())
        .map(|mhz| mhz / 1000)
        .max()
        .unwrap_or(60)
        .max(60);
    Duration::from_millis((1000 / u64::from(hz)).max(1))
}

fn main() {
    #[cfg(windows)]
    if !win::claim_single_instance() {
        return;
    }
    let mut store = config::Store::load();
    // A URL on the command line wins for this run, without being written to the config.
    if let Some(url) = std::env::args().nth(1) {
        store.config.stream_url = url;
    }
    let url = store.config.stream_url.clone();
    eprintln!("[main] stream {url} (config {})", config::path().display());

    #[cfg(windows)]
    let gpu = hardware_gpu();
    let event_loop = EventLoop::<UserEvent>::with_user_event().build().expect("event loop");
    #[cfg(windows)]
    {
        let proxy = event_loop.create_proxy();
        win::install_hotkeys(move |h| {
            let _ = proxy.send_event(UserEvent::Hotkey(h));
        });
        win::set_hotkeys(&store.config.hotkey_toggle_stream, &store.config.hotkey_toggle_mode);
        win::TRAY_ATTACHED.store(store.config.attach_to_window, Ordering::Relaxed);
    }
    let shared = Arc::new(Shared::new(url));
    let slot = Arc::new(Slot {
        picture: Mutex::new(None),
        fresh: AtomicBool::new(false),
        stats: Mutex::new(Stats::default()),
    });
    let presented = Arc::new(AtomicU64::new(0));
    // A few access units of slack; beyond that the network thread drops and asks for an IDR.
    let (tx, rx) = sync_channel(8);

    spawn_decoder(
        rx,
        slot.clone(),
        shared.clone(),
        event_loop.create_proxy(),
        #[cfg(windows)]
        gpu.clone(),
    );
    // Opus packets are 20 ms; 50 of them is a second of slack before anything is dropped.
    let (audio_tx, audio_rx) = sync_channel(50);
    let audio_shared = shared.clone();
    thread::Builder::new()
        .name("audio".into())
        .spawn(move || audio::run(audio_rx, audio_shared))
        .expect("spawn audio thread");
    spawn_network(shared.clone(), whep::Sinks { video: tx, audio: audio_tx });
    spawn_stats(slot.clone(), presented.clone(), shared.clone());


    let egui_ctx = egui::Context::default();
    ui::Panel::style(&egui_ctx);
    let panel = ui::Panel::new(&store.config);
    let mut app = App {
        slot,
        shared,
        presented,
        window: None,
        renderer: None,
        #[cfg(windows)]
        gpu,
        store,
        panel,
        egui_ctx,
        egui_state: None,
        next_repaint: None,
        recreate: false,
        visible: true,
        discord: None,
        attached_fullscreen: false,
        last_discord_rect: None,
        tick_interval: Duration::from_millis(16),
        next_tick: Instant::now(),
    };
    event_loop.run_app(&mut app).expect("event loop");
    #[cfg(windows)]
    win::remove_tray();
}
