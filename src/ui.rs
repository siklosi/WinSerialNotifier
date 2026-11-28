//! The settings window: `eframe`/`egui`, created lazily.
//!
//! Lifecycle rule: no window exists until the user asks for one from the tray.
//! The GUI thread is spawned on the first request, the window is shown at once,
//! and closing it is intercepted (`ViewportCommand::CancelClose`) and turned
//! into "hide", so the daemon keeps running. Asking again only needs
//! `ViewportCommand::Visible(true)` because the thread and its context stay
//! alive.
//!
//! The UI never mutates shared state directly. It reads an immutable snapshot of
//! [`crate::AppState`] and sends [`crate::CoreCmd`] values to the daemon, which
//! is the only writer.
//!
//! ## Visual language
//!
//! Windows 11 *Settings*: a left navigation rail, one quiet neutral ramp, card
//! surfaces with hairline borders, toggle switches instead of checkboxes, and a
//! single accent used only for the selected page, the primary action and the
//! live port indicator. Typography is Segoe UI (loaded from the system) with
//! Consolas for port names and paths, on a 4 px grid. The signature detail is
//! the status dot next to a port name: filled and green while the device is
//! attached, hollow once it is only remembered.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use crossbeam_channel::Sender;
use eframe::egui;

use crate::config::{AliasBind, General, Launcher, PortAlias, ToastDuration, APP_NAME, APP_VERSION};
use crate::device_monitor::ComPortInfo;
use crate::{CoreCmd, Shared, Waker};

// ---------------------------------------------------------------------------
// Bridge between the daemon and the GUI thread
// ---------------------------------------------------------------------------

/// Handles the tray uses to talk to the (possibly not yet existing) window.
#[derive(Default)]
pub struct UiBridge {
    context: Mutex<Option<egui::Context>>,
    show_requested: AtomicBool,
    rename_request: Mutex<Option<String>>,
}

impl UiBridge {
    pub fn attach(&self, context: egui::Context) {
        if let Ok(mut slot) = self.context.lock() {
            *slot = Some(context);
        }
    }

    /// Whether `eframe` managed to create a context (used by `--ui-selftest`).
    pub fn has_context(&self) -> bool {
        self.context
            .lock()
            .map(|slot| slot.is_some())
            .unwrap_or(false)
    }

    /// Ask the window to appear (spawning the thread if this is the first time).
    pub fn request_show(&self, rename_port: Option<String>) {
        if let Some(port) = rename_port {
            if let Ok(mut slot) = self.rename_request.lock() {
                *slot = Some(port);
            }
        }
        self.show_requested.store(true, Ordering::SeqCst);
        if let Some(context) = self.context.lock().ok().and_then(|slot| slot.clone()) {
            context.request_repaint();
        }
    }

    fn take_request(&self) -> (bool, Option<String>) {
        let show = self.show_requested.swap(false, Ordering::SeqCst);
        let rename = self
            .rename_request
            .lock()
            .map(|mut slot| slot.take())
            .unwrap_or(None);
        (show, rename)
    }
}

/// Start the GUI thread. Called once, the first time the window is needed.
pub fn spawn_ui_thread(
    shared: Shared,
    bridge: Arc<UiBridge>,
    commands: Sender<CoreCmd>,
    waker: Waker,
) {
    std::thread::Builder::new()
        .name("wsn-gui".to_string())
        .spawn(move || {
            // The window, taskbar and Alt-Tab entry use the product mark, drawn
            // in code: a connector tile, the same shape family as the tray glyph.
            let icon = egui::IconData {
                rgba: crate::icon_art::render_app_icon_rgba(64),
                width: 64,
                height: 64,
            };
            let mut options = eframe::NativeOptions {
                viewport: egui::ViewportBuilder::default()
                    .with_title(APP_NAME)
                    .with_icon(std::sync::Arc::new(icon))
                    .with_inner_size([1000.0, 680.0])
                    .with_min_inner_size([820.0, 560.0]),
                ..Default::default()
            };
            // The tray owns the main thread and its message loop, so the
            // settings window lives on this thread instead. winit requires an
            // explicit opt-in for that on Windows (it is the documented escape
            // hatch, and the Windows backend has no main-thread-only state).
            options.event_loop_builder = Some(Box::new(|builder| {
                use winit::platform::windows::EventLoopBuilderExtWindows;
                builder.with_any_thread(true);
            }));
            let result = eframe::run_native(
                APP_NAME,
                options,
                Box::new(move |cc| {
                    install_fonts(&cc.egui_ctx);
                    configure_style(&cc.egui_ctx, true);
                    bridge.attach(cc.egui_ctx.clone());
                    Ok(Box::new(SettingsApp::new(shared, bridge, commands, waker)))
                }),
            );
            if let Err(err) = result {
                crate::config::log_error(format!("the settings window failed: {err}"));
            }
        })
        .expect("cannot spawn the settings window thread");
}

// ---------------------------------------------------------------------------
// Design tokens
// ---------------------------------------------------------------------------

/// One neutral ramp per theme, three text roles, one accent.
#[derive(Clone, Copy)]
struct Palette {
    /// Window background behind the cards.
    canvas: egui::Color32,
    /// Navigation rail.
    rail: egui::Color32,
    /// Card and input surface.
    surface: egui::Color32,
    /// Hover state for quiet rows.
    hover: egui::Color32,
    /// Hairline borders.
    hairline: egui::Color32,
    text: egui::Color32,
    text_secondary: egui::Color32,
    text_muted: egui::Color32,
    accent: egui::Color32,
    on_accent: egui::Color32,
    /// "Attached" indicator.
    live: egui::Color32,
    danger: egui::Color32,
}

const LIGHT: Palette = Palette {
    canvas: egui::Color32::from_rgb(0xF3, 0xF3, 0xF3),
    rail: egui::Color32::from_rgb(0xEA, 0xEA, 0xEA),
    surface: egui::Color32::from_rgb(0xFF, 0xFF, 0xFF),
    hover: egui::Color32::from_rgb(0xED, 0xED, 0xED),
    hairline: egui::Color32::from_rgb(0xDF, 0xDF, 0xDF),
    text: egui::Color32::from_rgb(0x1B, 0x1B, 0x1B),
    text_secondary: egui::Color32::from_rgb(0x5C, 0x5C, 0x5C),
    text_muted: egui::Color32::from_rgb(0x8A, 0x8A, 0x8A),
    accent: egui::Color32::from_rgb(0x00, 0x67, 0xC0),
    on_accent: egui::Color32::from_rgb(0xFF, 0xFF, 0xFF),
    live: egui::Color32::from_rgb(0x0F, 0x7B, 0x0F),
    danger: egui::Color32::from_rgb(0xC4, 0x2B, 0x1C),
};

const DARK: Palette = Palette {
    canvas: egui::Color32::from_rgb(0x20, 0x20, 0x20),
    rail: egui::Color32::from_rgb(0x27, 0x27, 0x27),
    surface: egui::Color32::from_rgb(0x2B, 0x2B, 0x2B),
    hover: egui::Color32::from_rgb(0x33, 0x33, 0x33),
    hairline: egui::Color32::from_rgb(0x3A, 0x3A, 0x3A),
    text: egui::Color32::from_rgb(0xF2, 0xF2, 0xF2),
    text_secondary: egui::Color32::from_rgb(0xB0, 0xB0, 0xB0),
    text_muted: egui::Color32::from_rgb(0x86, 0x86, 0x86),
    accent: egui::Color32::from_rgb(0x4C, 0xC2, 0xFF),
    on_accent: egui::Color32::from_rgb(0x0A, 0x1A, 0x24),
    live: egui::Color32::from_rgb(0x6C, 0xCB, 0x5F),
    danger: egui::Color32::from_rgb(0xFF, 0x99, 0xA4),
};

/// Which palette is active. Kept beside the widget code so every helper can
/// reach it without threading a context parameter through everything.
fn palette(light: bool) -> Palette {
    if light {
        LIGHT
    } else {
        DARK
    }
}

/// Segoe UI and Consolas, straight from the system, so the window reads as a
/// Windows application rather than as an egui program.
fn install_fonts(ctx: &egui::Context) {
    let mut fonts = egui::FontDefinitions::default();
    let mut changed = false;

    let faces: [(&str, &str); 1] = [("segoe", r"C:\Windows\Fonts\segoeui.ttf")];
    for (name, path) in faces {
        if let Ok(bytes) = std::fs::read(path) {
            fonts
                .font_data
                .insert(name.to_string(), Arc::new(egui::FontData::from_owned(bytes)));
            fonts
                .families
                .entry(egui::FontFamily::Proportional)
                .or_default()
                .insert(0, name.to_string());
            changed = true;
        }
    }
    if let Ok(bytes) = std::fs::read(r"C:\Windows\Fonts\consola.ttf") {
        fonts.font_data.insert(
            "consola".to_string(),
            Arc::new(egui::FontData::from_owned(bytes)),
        );
        fonts
            .families
            .entry(egui::FontFamily::Monospace)
            .or_default()
            .insert(0, "consola".to_string());
    }
    if changed {
        ctx.set_fonts(fonts);
    }
}

/// Spacing, radii, colours and the type scale: one place, one set of values.
fn configure_style(ctx: &egui::Context, light: bool) {
    let palette = if light { LIGHT } else { DARK };
    let mut visuals = if light {
        egui::Visuals::light()
    } else {
        egui::Visuals::dark()
    };

    visuals.panel_fill = palette.canvas;
    visuals.window_fill = palette.surface;
    visuals.window_stroke = egui::Stroke::new(1.0, palette.hairline);
    visuals.extreme_bg_color = if light {
        egui::Color32::from_rgb(0xFF, 0xFF, 0xFF)
    } else {
        egui::Color32::from_rgb(0x1F, 0x1F, 0x1F)
    };
    visuals.faint_bg_color = palette.hover;
    visuals.selection.bg_fill = palette.accent;
    visuals.selection.stroke = egui::Stroke::new(1.0, palette.on_accent);
    visuals.hyperlink_color = palette.accent;
    visuals.warn_fg_color = if light {
        egui::Color32::from_rgb(0x9D, 0x5D, 0x00)
    } else {
        egui::Color32::from_rgb(0xF2, 0xB8, 0x5C)
    };
    visuals.error_fg_color = palette.danger;

    visuals.window_corner_radius = egui::CornerRadius::same(10);
    visuals.menu_corner_radius = egui::CornerRadius::same(8);

    for widget in [
        &mut visuals.widgets.inactive,
        &mut visuals.widgets.hovered,
        &mut visuals.widgets.active,
        &mut visuals.widgets.open,
        &mut visuals.widgets.noninteractive,
    ] {
        widget.corner_radius = egui::CornerRadius::same(6);
    }
    visuals.widgets.inactive.weak_bg_fill = palette.surface;
    visuals.widgets.inactive.bg_stroke = egui::Stroke::new(1.0, palette.hairline);
    visuals.widgets.inactive.fg_stroke = egui::Stroke::new(1.0, palette.text);
    visuals.widgets.hovered.weak_bg_fill = palette.hover;
    visuals.widgets.hovered.bg_stroke = egui::Stroke::new(1.0, palette.hairline);
    visuals.widgets.hovered.fg_stroke = egui::Stroke::new(1.0, palette.text);
    visuals.widgets.active.weak_bg_fill = palette.hover;
    visuals.widgets.active.bg_stroke = egui::Stroke::new(1.0, palette.accent);
    visuals.widgets.noninteractive.bg_fill = palette.surface;
    visuals.widgets.noninteractive.fg_stroke = egui::Stroke::new(1.0, palette.text_secondary);
    ctx.set_visuals(visuals);

    ctx.all_styles_mut(|style| {
        style.spacing.item_spacing = egui::vec2(8.0, 8.0);
        style.spacing.button_padding = egui::vec2(12.0, 6.0);
        style.spacing.interact_size.y = 28.0;
        style.spacing.scroll.bar_width = 10.0;
        style.spacing.scroll.floating = false;
        style.text_styles = [
            (
                egui::TextStyle::Heading,
                egui::FontId::new(20.0, egui::FontFamily::Proportional),
            ),
            (
                egui::TextStyle::Body,
                egui::FontId::new(13.5, egui::FontFamily::Proportional),
            ),
            (
                egui::TextStyle::Button,
                egui::FontId::new(13.5, egui::FontFamily::Proportional),
            ),
            (
                egui::TextStyle::Small,
                egui::FontId::new(11.5, egui::FontFamily::Proportional),
            ),
            (
                egui::TextStyle::Monospace,
                egui::FontId::new(12.5, egui::FontFamily::Monospace),
            ),
        ]
        .into();
    });
}

// ---------------------------------------------------------------------------
// Application state
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tab {
    Ports,
    Launchers,
    General,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NavIcon {
    Port,
    Terminal,
    Sliders,
}

/// A destructive action waiting for confirmation.
struct Confirm {
    title: String,
    message: String,
    confirm_label: String,
    action: ConfirmAction,
}

enum ConfirmAction {
    ForgetAlias { key: String },
}

struct RenameDialog {
    port: String,
    device_key: String,
    com_port: String,
    friendly_name: String,
    vid_pid: String,
    instance_id: String,
    label: String,
    bind: AliasBind,
    /// Baud rate as typed, so intermediate values do not fight the user.
    baud: String,
    /// Chosen launcher id; `None` means "the notification default".
    launcher_id: Option<String>,
    /// Set when the dialog edits an existing saved entry.
    existing_key: Option<String>,
}

struct Snapshot {
    revision: u64,
    ports: Vec<ComPortInfo>,
    aliases: Vec<PortAlias>,
    launchers: Vec<Launcher>,
    general: General,
    startup_enabled: bool,
    toast: crate::notifications::ToastStatus,
    last_error: Option<String>,
}

impl Snapshot {
    fn alias_for(&self, info: &ComPortInfo) -> Option<&PortAlias> {
        self.aliases.iter().find(|a| {
            (a.bind == AliasBind::Device && !a.device_key.is_empty() && a.device_key == info.device_key)
                || (a.bind == AliasBind::Port && a.com_port.eq_ignore_ascii_case(&info.port))
        })
    }

    fn label_for(&self, info: &ComPortInfo) -> String {
        self.alias_for(info)
            .map(|a| a.label.clone())
            .unwrap_or_default()
    }

    fn baud_for(&self, info: &ComPortInfo) -> u32 {
        self.alias_for(info)
            .and_then(|a| a.baud)
            .unwrap_or(crate::config::AppConfig::DEFAULT_BAUD)
    }

    fn launcher_name_for(&self, info: &ComPortInfo) -> String {
        let chosen = self
            .alias_for(info)
            .and_then(|a| a.launcher_id.as_deref())
            .and_then(|id| self.launchers.iter().find(|l| l.id == id))
            .map(|l| l.name.clone());
        chosen
            .or_else(|| self.launchers.iter().find(|l| l.default_on_toast && l.enabled).map(|l| l.name.clone()))
            .unwrap_or_else(|| "no launcher".to_string())
    }

    fn connected_by_alias(&self, alias: &PortAlias) -> bool {
        self.ports.iter().any(|port| match alias.bind {
            AliasBind::Device => !alias.device_key.is_empty() && port.device_key == alias.device_key,
            AliasBind::Port => port.port.eq_ignore_ascii_case(&alias.com_port),
        })
    }
}

struct SettingsApp {
    shared: Shared,
    bridge: Arc<UiBridge>,
    commands: Sender<CoreCmd>,
    waker: Waker,
    tab: Tab,
    snapshot: Snapshot,
    rename: Option<RenameDialog>,
    draft: Drafts,
    confirm: Option<Confirm>,
    visible: bool,
    light_theme: bool,
}

/// Editable copies, refreshed whenever the daemon's revision changes.
#[derive(Default)]
struct Drafts {
    revision: u64,
    launchers: Vec<Launcher>,
}

impl SettingsApp {
    fn new(
        shared: Shared,
        bridge: Arc<UiBridge>,
        commands: Sender<CoreCmd>,
        waker: Waker,
    ) -> Self {
        let mut app = Self {
            shared,
            bridge,
            commands,
            waker,
            tab: Tab::Ports,
            snapshot: Snapshot {
                revision: 0,
                ports: Vec::new(),
                aliases: Vec::new(),
                launchers: Vec::new(),
                general: General::default(),
                startup_enabled: false,
                toast: crate::notifications::ToastStatus::default(),
                last_error: None,
            },
            rename: None,
            confirm: None,
            draft: Drafts::default(),
            visible: true,
            light_theme: true,
        };
        app.refresh();
        app
    }

    fn refresh(&mut self) {
        let guard = match self.shared.read() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        let mut ports = guard.ports.clone();
        ports.sort_by_key(|port| std::cmp::Reverse(port.seq));
        self.snapshot = Snapshot {
            revision: guard.revision,
            ports,
            aliases: guard.config.aliases.clone(),
            launchers: guard.config.launchers.clone(),
            general: guard.config.general.clone(),
            startup_enabled: guard.startup_enabled,
            toast: guard.toast.clone(),
            last_error: guard.last_error.clone(),
        };
        drop(guard);

        if self.draft.revision != self.snapshot.revision {
            self.draft.revision = self.snapshot.revision;
            self.draft.launchers = self.snapshot.launchers.clone();
        }
    }

    fn send(&self, command: CoreCmd) {
        if self.commands.send(command).is_ok() {
            self.waker.wake();
        }
    }

    fn open_rename(&mut self, port_name: &str) {
        let info = self
            .snapshot
            .ports
            .iter()
            .find(|p| p.port.eq_ignore_ascii_case(port_name))
            .cloned();
        let Some(info) = info else {
            // A port that is no longer connected: edit its saved entry instead.
            if let Some(alias) = self
                .snapshot
                .aliases
                .iter()
                .find(|a| a.com_port.eq_ignore_ascii_case(port_name))
                .cloned()
            {
                self.rename = Some(RenameDialog {
                    port: alias.com_port.clone(),
                    device_key: alias.device_key.clone(),
                    com_port: alias.com_port.clone(),
                    friendly_name: alias.friendly_name.clone(),
                    vid_pid: alias.vid_pid.clone(),
                    instance_id: alias.instance_id.clone(),
                    label: alias.label.clone(),
                    bind: alias.bind,
                    baud: alias
                        .baud
                        .unwrap_or(crate::config::AppConfig::DEFAULT_BAUD)
                        .to_string(),
                    launcher_id: alias.launcher_id.clone(),
                    existing_key: Some(alias.key()),
                });
            }
            return;
        };

        let existing = self.snapshot.alias_for(&info).cloned();
        let bind = existing.as_ref().map(|a| a.bind).unwrap_or(AliasBind::Device);
        let label = existing
            .as_ref()
            .map(|a| a.label.clone())
            .unwrap_or_default();
        self.rename = Some(RenameDialog {
            port: info.port.clone(),
            device_key: info.device_key.clone(),
            com_port: info.port.clone(),
            friendly_name: info.friendly_name.clone(),
            vid_pid: info.vid_pid.clone(),
            instance_id: info.instance_id.clone(),
            label,
            bind,
            baud: existing
                .as_ref()
                .and_then(|a| a.baud)
                .unwrap_or(crate::config::AppConfig::DEFAULT_BAUD)
                .to_string(),
            launcher_id: existing.as_ref().and_then(|a| a.launcher_id.clone()),
            existing_key: existing.map(|a| a.key()),
        });
    }

    /// Open the settings dialog for a saved entry, attached or not.
    fn open_alias_edit(&mut self, alias: &PortAlias) {
        self.rename = Some(RenameDialog {
            port: if alias.com_port.is_empty() {
                alias.friendly_name.clone()
            } else {
                alias.com_port.clone()
            },
            device_key: alias.device_key.clone(),
            com_port: alias.com_port.clone(),
            friendly_name: alias.friendly_name.clone(),
            vid_pid: alias.vid_pid.clone(),
            instance_id: alias.instance_id.clone(),
            label: alias.label.clone(),
            bind: alias.bind,
            baud: alias
                .baud
                .unwrap_or(crate::config::AppConfig::DEFAULT_BAUD)
                .to_string(),
            launcher_id: alias.launcher_id.clone(),
            existing_key: Some(alias.key()),
        });
    }

    /// Lifecycle that must run even when no egui pass happens (the window is
    /// hidden): show requests, close interception and the theme.
    fn lifecycle(&mut self, ctx: &egui::Context) {
        let (show, rename) = self.bridge.take_request();
        if show {
            self.visible = true;
            ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
            ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
            ctx.request_repaint();
        }
        if let Some(port) = rename {
            self.tab = Tab::Ports;
            self.refresh();
            self.open_rename(&port);
        }

        if ctx.input(|input| input.viewport().close_requested()) {
            // Never destroy the window: cancel the close and hide instead, so
            // the daemon and this thread keep running.
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            if self.visible {
                ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
                self.visible = false;
                crate::config::log_info("settings window hidden to the tray");
            }
        }

        let system_light = ctx
            .input(|input| input.raw.system_theme)
            .map(|theme| theme == egui::Theme::Light)
            .unwrap_or(self.light_theme);
        if system_light != self.light_theme {
            self.light_theme = system_light;
            configure_style(ctx, system_light);
        }
    }
}

// ---------------------------------------------------------------------------
// eframe::App
// ---------------------------------------------------------------------------

impl eframe::App for SettingsApp {
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.lifecycle(ctx);
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        self.refresh();
        let palette = palette(self.light_theme);

        egui::Panel::left("navigation")
            .exact_size(232.0)
            .resizable(false)
            .frame(
                egui::Frame::default()
                    .fill(palette.rail)
                    .inner_margin(egui::Margin::symmetric(12, 16)),
            )
            .show(ui, |ui| self.navigation(ui, &palette));

        egui::CentralPanel::default()
            .frame(
                egui::Frame::default()
                    .fill(palette.canvas)
                    .inner_margin(egui::Margin::symmetric(32, 24)),
            )
            .show(ui, |ui| {
                egui::ScrollArea::vertical()
                    .auto_shrink([false, false])
                    .scroll_bar_visibility(
                        egui::scroll_area::ScrollBarVisibility::VisibleWhenNeeded,
                    )
                    .show(ui, |ui| {
                        // Readable line length on wide monitors, but never wider
                        // than the panel: a fixed cap clips the right column.
                        ui.set_max_width(760.0_f32.min(ui.available_width()));
                        match self.tab {
                            Tab::Ports => self.ports_page(ui, &palette),
                            Tab::Launchers => self.launchers_page(ui, &palette),
                            Tab::General => self.general_page(ui, &palette),
                        }
                        ui.add_space(24.0);
                    });
            });

        self.rename_window(&ctx, &palette);
        self.confirm_window(&ctx, &palette);
    }
}

// ---------------------------------------------------------------------------
// Navigation rail
// ---------------------------------------------------------------------------

impl SettingsApp {
    fn navigation(&mut self, ui: &mut egui::Ui, palette: &Palette) {
        ui.label(
            egui::RichText::new(APP_NAME)
                .size(15.0)
                .color(palette.text),
        );
        ui.label(
            egui::RichText::new(format!("Version {APP_VERSION}"))
                .size(11.5)
                .color(palette.text_muted),
        );
        ui.add_space(20.0);

        nav_row(ui, palette, &mut self.tab, Tab::Ports, NavIcon::Port, "Ports");
        nav_row(
            ui,
            palette,
            &mut self.tab,
            Tab::Launchers,
            NavIcon::Terminal,
            "Launchers",
        );
        nav_row(
            ui,
            palette,
            &mut self.tab,
            Tab::General,
            NavIcon::Sliders,
            "General",
        );

        ui.with_layout(egui::Layout::bottom_up(egui::Align::LEFT), |ui| {
            if ui
                .add(
                    egui::Button::new(
                        egui::RichText::new("Hide to tray").color(palette.text_secondary),
                    )
                    .frame(false),
                )
                .clicked()
            {
                ui.ctx()
                    .send_viewport_cmd(egui::ViewportCommand::Visible(false));
                self.visible = false;
            }
            ui.add_space(4.0);
            let attached = self.snapshot.ports.len();
            ui.label(
                egui::RichText::new(match attached {
                    0 => "No serial ports".to_string(),
                    1 => "1 serial port attached".to_string(),
                    n => format!("{n} serial ports attached"),
                })
                .size(11.5)
                .color(palette.text_muted),
            );
        });
    }

    // -- page header ------------------------------------------------------

    fn page_header(&self, ui: &mut egui::Ui, palette: &Palette, title: &str, subtitle: &str) {
        ui.label(egui::RichText::new(title).size(20.0).color(palette.text));
        ui.label(
            egui::RichText::new(subtitle)
                .size(12.5)
                .color(palette.text_secondary),
        );
        ui.add_space(16.0);
    }

    // -----------------------------------------------------------------------
    // Ports
    // -----------------------------------------------------------------------

    fn ports_page(&mut self, ui: &mut egui::Ui, palette: &Palette) {
        self.page_header(
            ui,
            palette,
            "Ports",
            "Devices appear here as they are attached. Click a port to name it, set its baud rate or pick its launcher.",
        );

        if self.snapshot.ports.is_empty() {
            card(ui, palette, |ui| {
                ui.label(
                    egui::RichText::new("No serial ports are attached")
                        .color(palette.text),
                );
                ui.label(
                    egui::RichText::new(
                        "Plug in a USB-UART adapter, a microcontroller or a Bluetooth SPP device",
                    )
                    .size(11.5)
                    .color(palette.text_secondary),
                );
            });
        } else {
            let ports = self.snapshot.ports.clone();
            card(ui, palette, |ui| {
                for (index, port) in ports.iter().enumerate() {
                    if index > 0 {
                        separator(ui, palette);
                    }
                    let alias = self.snapshot.alias_for(port).cloned();
                    let label = self.snapshot.label_for(port);
                    let baud = self.snapshot.baud_for(port);
                    let launcher = self.snapshot.launcher_name_for(port);
                    let clicked = port_row(ui, palette, port, &label, baud, &launcher);
                    let _ = alias;
                    if clicked {
                        self.open_rename(&port.port);
                    }
                }
            });
        }

        ui.add_space(24.0);
        ui.label(
            egui::RichText::new("Remembered devices")
                .size(14.0)
                .color(palette.text),
        );
        ui.label(
            egui::RichText::new(
                "Names and settings kept for when the hardware is not attached. A name follows its device to a new COM number, or its port. Click one to edit it",
            )
            .size(12.5)
            .color(palette.text_secondary),
        );
        ui.add_space(8.0);

        let remembered: Vec<PortAlias> = self
            .snapshot
            .aliases
            .iter()
            .filter(|alias| !self.snapshot.connected_by_alias(alias))
            .cloned()
            .collect();

        if remembered.is_empty() {
            card(ui, palette, |ui| {
                ui.label(
                    egui::RichText::new("Nothing remembered yet")
                        .color(palette.text_secondary),
                );
            });
        } else {
            let mut ask_forget: Option<Confirm> = None;
            let mut edit_alias: Option<PortAlias> = None;
            card(ui, palette, |ui| {
                for (index, alias) in remembered.iter().enumerate() {
                    if index > 0 {
                        separator(ui, palette);
                    }
                    let (clicked, row_rect) = remembered_row(ui, palette, alias);
                    if clicked {
                        edit_alias = Some(alias.clone());
                    }
                    // The Forget control is placed after the row, so it wins the
                    // pointer on its own rectangle and does not open the editor.
                    let forget_rect = egui::Rect::from_min_size(
                        egui::pos2(row_rect.right() - 78.0, row_rect.center().y - 12.0),
                        egui::vec2(70.0, 24.0),
                    );
                    let clicked = ui
                        .put(
                            forget_rect,
                            egui::Button::new(
                                egui::RichText::new("Forget")
                                    .size(11.5)
                                    .color(palette.danger),
                            )
                            .frame(false),
                        )
                        .clicked();
                    if clicked {
                        ask_forget = Some(Confirm {
                            title: "Forget this port".to_string(),
                            message: format!(
                                "“{}” will no longer be recognised when this device is attached. Its name, baud rate and launcher choice are removed.",
                                alias.label
                            ),
                            confirm_label: "Forget".to_string(),
                            action: ConfirmAction::ForgetAlias { key: alias.key() },
                        });
                    }
                }
            });
            if let Some(confirm) = ask_forget {
                self.confirm = Some(confirm);
            }
            if let Some(alias) = edit_alias {
                self.open_alias_edit(&alias);
            }
        }

        if let Some(error) = self.snapshot.last_error.as_deref() {
            ui.add_space(16.0);
            ui.label(
                egui::RichText::new(error)
                    .size(11.5)
                    .color(palette.danger),
            );
        }
    }

    // -----------------------------------------------------------------------
    // Launchers
    // -----------------------------------------------------------------------

    fn launchers_page(&mut self, ui: &mut egui::Ui, palette: &Palette) {
        ui.horizontal(|ui| {
            ui.vertical(|ui| {
                ui.label(
                    egui::RichText::new("Launchers")
                        .size(20.0)
                        .color(palette.text),
                );
                ui.label(
                    egui::RichText::new(
                        "Programs offered for every port. The default opens when a notification is clicked",
                    )
                    .size(12.5)
                    .color(palette.text_secondary),
                );
            });
            ui.with_layout(egui::Layout::right_to_left(egui::Align::TOP), |ui| {
                if primary_button(ui, palette, "Add launcher").clicked() {
                    self.send(CoreCmd::AddLauncher);
                }
            });
        });
        ui.add_space(16.0);

        let mut remove: Option<String> = None;
        let mut make_default: Option<String> = None;
        let launchers = self.draft.launchers.clone();
        for (index, launcher) in launchers.iter().enumerate() {
            let mut edited = launcher.clone();
            let mut changed = false;

            card(ui, palette, |ui| {
                ui.horizontal(|ui| {
                    ui.label(
                        egui::RichText::new(if launcher.name.trim().is_empty() {
                            format!("Launcher {}", index + 1)
                        } else {
                            launcher.name.clone()
                        })
                        .size(14.0)
                        .color(palette.text),
                    );
                    if launcher.default_on_toast {
                        ui.label(
                            egui::RichText::new("Default for notifications")
                                .size(11.5)
                                .color(palette.accent),
                        );
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui
                            .add(
                                egui::Button::new(
                                    egui::RichText::new("Delete").color(palette.danger),
                                )
                                .frame(false),
                            )
                            .clicked()
                        {
                            remove = Some(launcher.id.clone());
                        }
                        if ui.button("Test").clicked() {
                            if let Some(port) = self.snapshot.ports.first() {
                                self.send(CoreCmd::LaunchNow {
                                    port: port.port.clone(),
                                    launcher_id: launcher.id.clone(),
                                });
                            } else {
                                self.send(CoreCmd::ReportError(
                                    "Attach a port first, then use Test".to_string(),
                                ));
                            }
                        }
                    });
                });
                ui.add_space(12.0);

                field(ui, palette, "Name", |ui| {
                    changed |= ui
                        .add(
                            egui::TextEdit::singleline(&mut edited.name)
                                .desired_width(f32::INFINITY),
                        )
                        .changed();
                });
                field(ui, palette, "Executable", |ui| {
                    ui.horizontal(|ui| {
                        changed |= ui
                            .add(
                                egui::TextEdit::singleline(&mut edited.path)
                                    .hint_text(r"C:\Program Files\PuTTY\putty.exe")
                                    .desired_width(ui.available_width() - 96.0),
                            )
                            .changed();
                        if ui.button("Browse").clicked() {
                            if let Some(path) = rfd::FileDialog::new()
                                .add_filter("Programs", &["exe", "bat", "cmd", "com"])
                                .set_title("Choose an executable")
                                .pick_file()
                            {
                                edited.path = path.display().to_string();
                                changed = true;
                            }
                        }
                    });
                });
                field(ui, palette, "Arguments", |ui| {
                    changed |= ui
                        .add(
                            egui::TextEdit::multiline(&mut edited.args)
                                .desired_rows(2)
                                .desired_width(f32::INFINITY)
                                .code_editor(),
                        )
                        .changed();
                    ui.label(
                        egui::RichText::new(
                            "{port}  {port_num}  {baud}  {label}  {title}  {friendly_name}  {vid_pid}  {device_key}",
                        )
                        .size(11.5)
                        .color(palette.text_muted),
                    );
                });
                field(ui, palette, "Working folder", |ui| {
                    ui.horizontal(|ui| {
                        changed |= ui
                            .add(
                                egui::TextEdit::singleline(&mut edited.workdir)
                                    .hint_text("Optional")
                                    .desired_width(ui.available_width() - 96.0),
                            )
                            .changed();
                        if ui.button("Browse").clicked() {
                            if let Some(path) = rfd::FileDialog::new()
                                .set_title("Choose a working folder")
                                .pick_folder()
                            {
                                edited.workdir = path.display().to_string();
                                changed = true;
                            }
                        }
                    });
                });

                ui.add_space(4.0);
                separator(ui, palette);
                let mut enabled = edited.enabled;
                if toggle_row(ui, palette, "Enabled", &mut enabled) {
                    edited.enabled = enabled;
                    changed = true;
                }
                let mut is_default = edited.default_on_toast;
                if toggle_row(
                    ui,
                    palette,
                    "Open when a notification is clicked",
                    &mut is_default,
                ) {
                    edited.default_on_toast = is_default;
                    changed = true;
                    if is_default {
                        make_default = Some(edited.id.clone());
                    }
                }
            });
            ui.add_space(12.0);

            if changed {
                if let Some(slot) = self.draft.launchers.get_mut(index) {
                    *slot = edited.clone();
                }
                self.send(CoreCmd::UpsertLauncher(edited));
            }
        }

        if let Some(id) = make_default {
            let mut updates = Vec::new();
            for other in self.draft.launchers.iter_mut() {
                if other.id != id && other.default_on_toast {
                    other.default_on_toast = false;
                    updates.push(other.clone());
                }
            }
            for launcher in updates {
                self.send(CoreCmd::UpsertLauncher(launcher));
            }
        }
        if let Some(id) = remove {
            self.draft.launchers.retain(|l| l.id != id);
            self.send(CoreCmd::DeleteLauncher(id));
        }

        if self.draft.launchers.is_empty() {
            card(ui, palette, |ui| {
                ui.label(
                    egui::RichText::new("No launchers configured")
                        .color(palette.text_secondary),
                );
            });
        }
    }

    // -----------------------------------------------------------------------
    // General
    // -----------------------------------------------------------------------

    fn general_page(&mut self, ui: &mut egui::Ui, palette: &Palette) {
        self.page_header(
            ui,
            palette,
            "General",
            "Notifications, Windows integration and the files this application keeps",
        );

        let mut general = self.snapshot.general.clone();
        let mut changed = false;

        card(ui, palette, |ui| {
            ui.label(
                egui::RichText::new("Notifications")
                    .size(14.0)
                    .color(palette.text),
            );
            ui.add_space(4.0);
            changed |= toggle_row(ui, palette, "Notify when a port is attached", &mut general.notify_connect);
            changed |= toggle_row(ui, palette, "Notify when a port is detached", &mut general.notify_disconnect);
            changed |= toggle_row(ui, palette, "Play the notification sound", &mut general.play_sound);
            changed |= toggle_row(ui, palette, "Pause all notifications", &mut general.paused);

            separator(ui, palette);
            ui.allocate_ui_with_layout(
                egui::vec2(ui.available_width(), 36.0),
                egui::Layout::left_to_right(egui::Align::Center),
                |ui| {
                    ui.label(egui::RichText::new("Banner duration").color(palette.text));
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        egui::ComboBox::from_id_salt("toast_duration")
                            .selected_text(general.toast_duration.label())
                            .width(230.0)
                            .show_ui(ui, |ui| {
                                for option in [
                                    ToastDuration::Short,
                                    ToastDuration::Medium,
                                    ToastDuration::Long,
                                ] {
                                    if ui
                                        .selectable_value(
                                            &mut general.toast_duration,
                                            option,
                                            option.label(),
                                        )
                                        .changed()
                                    {
                                        changed = true;
                                    }
                                }
                            });
                    });
                },
            );

            ui.add_space(4.0);
            ui.horizontal(|ui| {
                if ui.button("Send test notification").clicked() {
                    self.send(CoreCmd::TestNotification);
                }

            });
            ui.add_space(4.0);
            if self.snapshot.toast.available {
                ui.label(
                    egui::RichText::new("Windows is delivering toast notifications")
                        .size(11.5)
                        .color(palette.text_muted),
                );
            } else {
                ui.label(
                    egui::RichText::new(format!(
                        "Toasts unavailable: {}",
                        self.snapshot.toast.reason
                    ))
                    .size(11.5)
                    .color(palette.danger),
                );
            }
        });

        ui.add_space(16.0);
        card(ui, palette, |ui| {
            ui.label(
                egui::RichText::new("Windows")
                    .size(14.0)
                    .color(palette.text),
            );
            ui.add_space(4.0);
            let mut startup = self.snapshot.startup_enabled;
            if toggle_row(ui, palette, "Run at Windows startup", &mut startup) {
                self.send(CoreCmd::SetStartup(startup));
            }
            ui.label(
                egui::RichText::new("Adds a value under HKCU\\Software\\Microsoft\\Windows\\CurrentVersion\\Run")
                    .size(11.5)
                    .color(palette.text_muted),
            );
        });

        ui.add_space(16.0);
        card(ui, palette, |ui| {
            ui.label(
                egui::RichText::new("Diagnostics")
                    .size(14.0)
                    .color(palette.text),
            );
            ui.add_space(4.0);
            let mut log_enabled = general.log_enabled;
            if toggle_row(ui, palette, "Write a log file", &mut log_enabled) {
                general.log_enabled = log_enabled;
                changed = true;
            }
            ui.label(
                egui::RichText::new(
                    "Off by default. Turn it on when reporting a problem, then use the log button below",
                )
                .size(11.5)
                .color(palette.text_muted),
            );
        });

        ui.add_space(16.0);
        let mut open_config = false;
        let mut open_log = false;
        card(ui, palette, |ui| {
            ui.label(
                egui::RichText::new("Files")
                    .size(14.0)
                    .color(palette.text),
            );
            ui.add_space(8.0);
            open_config = file_row(
                ui,
                palette,
                "Configuration",
                &crate::config::config_path().display().to_string(),
                "Open folder",
            );
            separator(ui, palette);
            open_log = file_row(
                ui,
                palette,
                "Log",
                &crate::config::log_path().display().to_string(),
                "Open log",
            );
        });
        if open_config {
            self.send(CoreCmd::OpenConfigFolder);
        }
        if open_log {
            self.send(CoreCmd::OpenLogFile);
        }

        if changed {
            self.send(CoreCmd::SetGeneral(general));
        }
    }

    // -----------------------------------------------------------------------
    // Confirmation
    // -----------------------------------------------------------------------

    fn confirm_window(&mut self, ctx: &egui::Context, palette: &Palette) {
        let Some(confirm) = self.confirm.take() else {
            return;
        };
        let mut open = true;
        let mut confirmed = false;
        let mut dismissed = false;

        egui::Window::new(&confirm.title)
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, egui::vec2(0.0, 0.0))
            .frame(
                egui::Frame::default()
                    .fill(palette.surface)
                    .stroke(egui::Stroke::new(1.0, palette.hairline))
                    .corner_radius(egui::CornerRadius::same(12))
                    .inner_margin(egui::Margin::same(20)),
            )
            .open(&mut open)
            .show(ctx, |ui| {
                ui.set_min_width(420.0);
                ui.label(
                    egui::RichText::new(&confirm.message)
                        .size(12.5)
                        .color(palette.text_secondary),
                );
                ui.add_space(20.0);
                ui.horizontal(|ui| {
                    if ui.button("Cancel").clicked() {
                        dismissed = true;
                    }
                    if danger_button(ui, palette, &confirm.confirm_label).clicked() {
                        confirmed = true;
                    }
                });
            });

        if confirmed {
            match confirm.action {
                ConfirmAction::ForgetAlias { key } => self.send(CoreCmd::DeleteAlias(key)),
            }
        } else if !dismissed && open {
            self.confirm = Some(confirm);
        }
    }

    // -----------------------------------------------------------------------
    // Port settings dialog
    // -----------------------------------------------------------------------

    fn rename_window(&mut self, ctx: &egui::Context, palette: &Palette) {
        let Some(mut dialog) = self.rename.take() else {
            return;
        };
        let mut open = true;
        let mut apply = false;
        let mut cancel = false;

        egui::Window::new("Port settings")
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, egui::vec2(0.0, 0.0))
            .frame(
                egui::Frame::default()
                    .fill(palette.surface)
                    .stroke(egui::Stroke::new(1.0, palette.hairline))
                    .corner_radius(egui::CornerRadius::same(12))
                    .inner_margin(egui::Margin::same(20)),
            )
            .open(&mut open)
            .show(ctx, |ui| {
                ui.set_min_width(460.0);
                ui.horizontal(|ui| {
                    ui.label(
                        egui::RichText::new(&dialog.port)
                            .monospace()
                            .size(16.0)
                            .color(palette.text),
                    );
                    ui.label(
                        egui::RichText::new(&dialog.friendly_name)
                            .size(12.5)
                            .color(palette.text_secondary),
                    );
                });
                if !dialog.vid_pid.is_empty() {
                    ui.label(
                        egui::RichText::new(&dialog.vid_pid)
                            .monospace()
                            .size(11.5)
                            .color(palette.text_muted),
                    );
                }
                let attached = self
                    .snapshot
                    .ports
                    .iter()
                    .any(|port| port.port.eq_ignore_ascii_case(&dialog.com_port));
                if !attached && dialog.existing_key.is_some() {
                    ui.label(
                        egui::RichText::new(
                            "Not attached right now: these settings are stored for when it returns",
                        )
                        .size(11.5)
                        .color(palette.text_muted),
                    );
                }
                ui.add_space(16.0);

                field(ui, palette, "Name", |ui| {
                    let response = ui.add(
                        egui::TextEdit::singleline(&mut dialog.label)
                            .hint_text("Bench scope")
                            .desired_width(f32::INFINITY),
                    );
                    response.request_focus();
                });
                field(ui, palette, "Baud rate", |ui| {
                    ui.add(
                        egui::TextEdit::singleline(&mut dialog.baud)
                            .hint_text(format!("{}", crate::config::AppConfig::DEFAULT_BAUD))
                            .desired_width(120.0),
                    );
                });
                field(ui, palette, "Launcher", |ui| {
                    let default_name = self
                        .snapshot
                        .launchers
                        .iter()
                        .find(|launcher| launcher.default_on_toast && launcher.enabled)
                        .map(|launcher| launcher.name.clone())
                        .unwrap_or_else(|| "none configured".to_string());
                    let selected = dialog
                        .launcher_id
                        .as_ref()
                        .and_then(|id| self.snapshot.launchers.iter().find(|l| &l.id == id))
                        .map(|launcher| launcher.name.clone())
                        .unwrap_or_else(|| format!("Default ({default_name})"));
                    egui::ComboBox::from_id_salt("launcher_choice")
                        .selected_text(selected)
                        .width(260.0)
                        .show_ui(ui, |ui| {
                            ui.selectable_value(
                                &mut dialog.launcher_id,
                                None,
                                format!("Default ({default_name})"),
                            );
                            for launcher in &self.snapshot.launchers {
                                if !launcher.enabled {
                                    continue;
                                }
                                ui.selectable_value(
                                    &mut dialog.launcher_id,
                                    Some(launcher.id.clone()),
                                    launcher.name.clone(),
                                );
                            }
                        });
                });

                ui.add_space(4.0);
                separator(ui, palette);
                ui.label(
                    egui::RichText::new("Bind this name to")
                        .size(12.5)
                        .color(palette.text_secondary),
                );
                ui.radio_value(
                    &mut dialog.bind,
                    AliasBind::Device,
                    "This physical device, so the name survives a COM number change",
                );
                ui.radio_value(
                    &mut dialog.bind,
                    AliasBind::Port,
                    "This COM port number",
                );
                if dialog.bind == AliasBind::Device {
                    ui.label(
                        egui::RichText::new(&dialog.device_key)
                            .monospace()
                            .size(11.0)
                            .color(palette.text_muted),
                    );
                }

                ui.add_space(16.0);
                ui.horizontal(|ui| {
                    if primary_button(ui, palette, "Save").clicked() {
                        apply = true;
                    }
                    if ui.button("Cancel").clicked() {
                        cancel = true;
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if dialog.existing_key.is_some()
                            && ui
                                .add(
                                    egui::Button::new(
                                        egui::RichText::new("Forget").color(palette.danger),
                                    )
                                    .frame(false),
                                )
                                .clicked()
                        {
                            if let Some(key) = dialog.existing_key.clone() {
                                self.confirm = Some(Confirm {
                                    title: "Forget this port".to_string(),
                                    message: format!(
                                        "“{}” will no longer be recognised when this device is attached.",
                                        dialog.label.trim()
                                    ),
                                    confirm_label: "Forget".to_string(),
                                    action: ConfirmAction::ForgetAlias { key },
                                });
                            }
                            cancel = true;
                        }
                    });
                });
            });

        if apply {
            let label = dialog.label.trim().to_string();
            if label.is_empty() {
                self.send(CoreCmd::ClearLabel {
                    device_key: dialog.device_key.clone(),
                    com_port: dialog.com_port.clone(),
                });
            } else {
                self.send(CoreCmd::SetLabel {
                    port: dialog.port.clone(),
                    device_key: dialog.device_key.clone(),
                    com_port: dialog.com_port.clone(),
                    friendly_name: dialog.friendly_name.clone(),
                    vid_pid: dialog.vid_pid.clone(),
                    instance_id: dialog.instance_id.clone(),
                    label,
                    bind: dialog.bind,
                    baud: dialog.baud.trim().parse::<u32>().ok(),
                    launcher_id: dialog.launcher_id.clone(),
                });
            }
        } else if !cancel && open {
            self.rename = Some(dialog);
        }
    }
}

// ---------------------------------------------------------------------------
// Widgets
// ---------------------------------------------------------------------------

/// A card: the only raised surface in the window.
fn card<R>(ui: &mut egui::Ui, palette: &Palette, add: impl FnOnce(&mut egui::Ui) -> R) -> R {
    egui::Frame::default()
        .fill(palette.surface)
        .stroke(egui::Stroke::new(1.0, palette.hairline))
        .corner_radius(egui::CornerRadius::same(12))
        .inner_margin(egui::Margin::same(16))
        .show(ui, add)
        .inner
}

fn separator(ui: &mut egui::Ui, palette: &Palette) {
    ui.add_space(8.0);
    let rect = ui.available_rect_before_wrap();
    let y = rect.top();
    ui.painter().hline(
        rect.left()..=rect.right(),
        y,
        egui::Stroke::new(1.0, palette.hairline),
    );
    ui.add_space(8.0);
}

/// Label column plus control, the layout every settings row uses.
fn field(ui: &mut egui::Ui, palette: &Palette, label: &str, add: impl FnOnce(&mut egui::Ui)) {
    ui.allocate_ui_with_layout(
        egui::vec2(ui.available_width(), 0.0),
        egui::Layout::left_to_right(egui::Align::Min),
        |ui| {
            ui.allocate_ui_with_layout(
                egui::vec2(120.0, 20.0),
                egui::Layout::left_to_right(egui::Align::Center),
                |ui| {
                    ui.label(
                        egui::RichText::new(label)
                            .size(12.5)
                            .color(palette.text_secondary),
                    );
                },
            );
            ui.vertical(|ui| add(ui));
        },
    );
    ui.add_space(8.0);
}

/// A Windows 11 switch. Returns true when the user flipped it.
fn toggle_row(ui: &mut egui::Ui, palette: &Palette, label: &str, value: &mut bool) -> bool {
    let mut changed = false;
    ui.allocate_ui_with_layout(
        egui::vec2(ui.available_width(), 36.0),
        egui::Layout::left_to_right(egui::Align::Center),
        |ui| {
            ui.label(egui::RichText::new(label).color(palette.text));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                changed = toggle(ui, palette, value);
            });
        },
    );
    changed
}

fn toggle(ui: &mut egui::Ui, palette: &Palette, value: &mut bool) -> bool {
    let size = egui::vec2(40.0, 20.0);
    let (rect, mut response) = ui.allocate_exact_size(size, egui::Sense::click());
    if response.clicked() {
        *value = !*value;
        response.mark_changed();
    }
    let t = ui.ctx().animate_bool(response.id, *value);
    let track = if *value {
        palette.accent
    } else {
        palette.hairline
    };
    ui.painter()
        .rect_filled(rect, egui::CornerRadius::same(10), track);
    let x = egui::lerp((rect.left() + 10.0)..=(rect.right() - 10.0), t);
    ui.painter()
        .circle_filled(egui::pos2(x, rect.center().y), 7.0, palette.on_accent);
    if response.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    response.changed()
}

fn danger_button(ui: &mut egui::Ui, palette: &Palette, text: &str) -> egui::Response {
    // Dark theme danger is a light red, so its label needs dark ink.
    let ink = if palette.danger.r() > 180 {
        palette.on_accent
    } else {
        egui::Color32::WHITE
    };
    ui.add(
        egui::Button::new(egui::RichText::new(text).color(ink))
        .fill(palette.danger)
        .stroke(egui::Stroke::NONE)
        .corner_radius(egui::CornerRadius::same(6))
        .min_size(egui::vec2(0.0, 30.0)),
    )
}

fn primary_button(ui: &mut egui::Ui, palette: &Palette, text: &str) -> egui::Response {
    ui.add(
        egui::Button::new(egui::RichText::new(text).color(palette.on_accent))
            .fill(palette.accent)
            .stroke(egui::Stroke::NONE)
            .corner_radius(egui::CornerRadius::same(6))
            .min_size(egui::vec2(0.0, 30.0)),
    )
}

fn elide(painter: &egui::Painter, text: &str, font: &egui::FontId, max: f32) -> String {
    if max <= 8.0 {
        return String::new();
    }
    let width = |value: &str| {
        painter
            .layout_no_wrap(value.to_string(), font.clone(), egui::Color32::WHITE)
            .size()
            .x
    };
    if width(text) <= max {
        return text.to_string();
    }
    let mut kept = String::new();
    for ch in text.chars() {
        let candidate = format!("{kept}{ch}…");
        if width(&candidate) > max {
            break;
        }
        kept.push(ch);
    }
    format!("{kept}…")
}

/// One line per attached port: identity on the left, settings summary on the
/// right, whole row clickable.
///
/// Positions are computed from measured text widths, so a long device name is
/// shortened instead of running into the right-hand column, and that column
/// disappears entirely when the window is too narrow to hold both.
fn port_row(
    ui: &mut egui::Ui,
    palette: &Palette,
    port: &ComPortInfo,
    label: &str,
    baud: u32,
    launcher: &str,
) -> bool {
    let (rect, response) = ui.allocate_exact_size(
        egui::vec2(ui.available_width(), 60.0),
        egui::Sense::click(),
    );
    if response.hovered() {
        ui.painter()
            .rect_filled(rect, egui::CornerRadius::same(8), palette.hover);
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }

    let painter = ui.painter().with_clip_rect(rect);
    let port_font = egui::FontId::monospace(13.5);
    let label_font = egui::FontId::proportional(13.0);
    let secondary_font = egui::FontId::proportional(11.5);
    let meta_font = egui::FontId::monospace(11.0);
    let small_font = egui::FontId::proportional(11.0);

    let meta = if port.vid_pid.is_empty() {
        format!("{baud} baud")
    } else {
        format!("{}  ·  {baud} baud", port.vid_pid)
    };
    let measure = |text: &str, font: &egui::FontId| {
        painter
            .layout_no_wrap(text.to_string(), font.clone(), egui::Color32::WHITE)
            .size()
            .x
    };

    let left = rect.left() + 34.0;
    let port_width = measure(&port.port, &port_font);
    let meta_width = measure(&meta, &meta_font);
    let launcher_width = measure(launcher, &small_font).min(170.0);
    let right_column = meta_width.max(launcher_width);

    // Only keep the right-hand column when it leaves the port name room to
    // breathe; otherwise it is dropped and the identity gets the whole row.
    let keep_meta = rect.width() > port_width + right_column + 240.0;
    let identity_limit = if keep_meta {
        rect.right() - 20.0 - right_column - 16.0
    } else {
        rect.right() - 14.0
    };

    painter.circle_filled(egui::pos2(rect.left() + 14.0, rect.center().y), 4.0, palette.live);
    painter.text(
        egui::pos2(left, rect.top() + 22.0),
        egui::Align2::LEFT_CENTER,
        &port.port,
        port_font,
        palette.text,
    );
    if !label.is_empty() {
        let label_left = left + port_width + 10.0;
        painter.text(
            egui::pos2(label_left, rect.top() + 22.0),
            egui::Align2::LEFT_CENTER,
            elide(&painter, label, &label_font, identity_limit - label_left),
            label_font,
            palette.text_secondary,
        );
    }
    painter.text(
        egui::pos2(left, rect.top() + 42.0),
        egui::Align2::LEFT_CENTER,
        elide(
            &painter,
            &port.friendly_name,
            &secondary_font,
            identity_limit - left,
        ),
        secondary_font,
        palette.text_secondary,
    );

    if keep_meta {
        painter.text(
            egui::pos2(rect.right() - 14.0, rect.top() + 22.0),
            egui::Align2::RIGHT_CENTER,
            &meta,
            meta_font,
            palette.text_muted,
        );
        painter.text(
            egui::pos2(rect.right() - 14.0, rect.top() + 42.0),
            egui::Align2::RIGHT_CENTER,
            elide(&painter, launcher, &small_font, 170.0),
            small_font,
            palette.text_muted,
        );
    }

    response.clicked()
}
/// One remembered (not attached) entry. Painted, not built from widgets, so the
/// whole row is one hover-and-click target exactly like an attached port; only
/// the Forget button is a real widget and takes the pointer on its own rect.
fn remembered_row(
    ui: &mut egui::Ui,
    palette: &Palette,
    alias: &PortAlias,
) -> (bool, egui::Rect) {
    let (rect, response) = ui.allocate_exact_size(
        egui::vec2(ui.available_width(), 52.0),
        egui::Sense::click(),
    );
    if response.hovered() {
        ui.painter()
            .rect_filled(rect, egui::CornerRadius::same(8), palette.hover);
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    let painter = ui.painter().with_clip_rect(rect);
    let label_font = egui::FontId::proportional(13.5);
    let port_font = egui::FontId::monospace(12.0);
    let small_font = egui::FontId::proportional(11.0);

    let left = rect.left() + 34.0;
    let port = if alias.com_port.is_empty() {
        "—".to_string()
    } else {
        alias.com_port.clone()
    };
    let label_width = painter
        .layout_no_wrap(alias.label.clone(), label_font.clone(), egui::Color32::WHITE)
        .size()
        .x;

    painter.circle_stroke(
        egui::pos2(rect.left() + 14.0, rect.center().y),
        3.5,
        egui::Stroke::new(1.5, palette.text_muted),
    );
    painter.text(
        egui::pos2(left, rect.top() + 22.0),
        egui::Align2::LEFT_CENTER,
        &alias.label,
        label_font,
        palette.text,
    );
    painter.text(
        egui::pos2(left + label_width + 12.0, rect.top() + 22.0),
        egui::Align2::LEFT_CENTER,
        &port,
        port_font,
        palette.text_secondary,
    );
    painter.text(
        egui::pos2(rect.right() - 88.0, rect.top() + 22.0),
        egui::Align2::RIGHT_CENTER,
        match alias.bind {
            AliasBind::Device => "bound to device",
            AliasBind::Port => "bound to port",
        },
        small_font,
        palette.text_muted,
    );
    painter.text(
        egui::pos2(left, rect.top() + 42.0),
        egui::Align2::LEFT_CENTER,
        elide(
            &painter,
            &alias.friendly_name,
            &egui::FontId::proportional(11.5),
            rect.right() - 96.0 - left,
        ),
        egui::FontId::proportional(11.5),
        palette.text_secondary,
    );

    (response.clicked(), rect)
}

fn nav_row(
    ui: &mut egui::Ui,
    palette: &Palette,
    current: &mut Tab,
    tab: Tab,
    icon: NavIcon,
    label: &str,
) {
    let selected = *current == tab;
    let (rect, response) = ui.allocate_exact_size(
        egui::vec2(ui.available_width(), 36.0),
        egui::Sense::click(),
    );
    if selected {
        ui.painter()
            .rect_filled(rect, egui::CornerRadius::same(6), palette.surface);
        ui.painter().rect_filled(
            egui::Rect::from_min_size(
                egui::pos2(rect.left() + 1.0, rect.top() + 9.0),
                egui::vec2(3.0, 18.0),
            ),
            egui::CornerRadius::same(2),
            palette.accent,
        );
    } else if response.hovered() {
        ui.painter()
            .rect_filled(rect, egui::CornerRadius::same(6), palette.hover);
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }

    let color = if selected {
        palette.text
    } else {
        palette.text_secondary
    };
    draw_nav_icon(
        ui.painter(),
        egui::Rect::from_center_size(
            egui::pos2(rect.left() + 22.0, rect.center().y),
            egui::vec2(16.0, 16.0),
        ),
        icon,
        color,
    );
    ui.painter().text(
        egui::pos2(rect.left() + 42.0, rect.center().y),
        egui::Align2::LEFT_CENTER,
        label,
        egui::FontId::proportional(13.5),
        color,
    );

    if response.clicked() {
        *current = tab;
    }
}

/// Three line glyphs at one stroke width, drawn rather than font icons so they
/// stay crisp and match the text colour exactly.
fn draw_nav_icon(painter: &egui::Painter, rect: egui::Rect, icon: NavIcon, color: egui::Color32) {
    let stroke = egui::Stroke::new(1.4, color);
    match icon {
        NavIcon::Port => {
            painter.rect_stroke(
                rect.shrink(2.0),
                egui::CornerRadius::same(3),
                stroke,
                egui::StrokeKind::Inside,
            );
            painter.hline(
                (rect.left() + 5.0)..=(rect.right() - 5.0),
                rect.center().y,
                egui::Stroke::new(2.0, color),
            );
        }
        NavIcon::Terminal => {
            painter.add(egui::Shape::line(
                vec![
                    egui::pos2(rect.left() + 3.0, rect.top() + 4.0),
                    egui::pos2(rect.left() + 7.5, rect.center().y),
                    egui::pos2(rect.left() + 3.0, rect.bottom() - 4.0),
                ],
                stroke,
            ));
            painter.hline(
                (rect.left() + 9.0)..=(rect.right() - 3.0),
                rect.bottom() - 4.0,
                stroke,
            );
        }
        NavIcon::Sliders => {
            for (index, knob) in [0.25_f32, 0.7, 0.45].into_iter().enumerate() {
                let y = rect.top() + 3.0 + index as f32 * 5.0;
                painter.hline((rect.left() + 1.0)..=(rect.right() - 1.0), y, stroke);
                painter.circle_filled(
                    egui::pos2(rect.left() + 1.0 + knob * (rect.width() - 2.0), y),
                    2.0,
                    color,
                );
            }
        }
    }
}

fn file_row(ui: &mut egui::Ui, palette: &Palette, label: &str, value: &str, action: &str) -> bool {
    let mut clicked = false;
    ui.allocate_ui_with_layout(
        egui::vec2(ui.available_width(), 32.0),
        egui::Layout::left_to_right(egui::Align::Center),
        |ui| {
            ui.label(
                egui::RichText::new(label)
                    .size(12.5)
                    .color(palette.text_secondary),
            );
            ui.label(
                egui::RichText::new(value)
                    .monospace()
                    .size(11.0)
                    .color(palette.text_muted),
            );
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui
                    .add(egui::Button::new(egui::RichText::new(action).size(12.0)).frame(false))
                    .clicked()
                {
                    clicked = true;
                }
            });
        },
    );
    clicked
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn palettes_have_contrasting_text() {
        for palette in [LIGHT, DARK] {
            // Text on surface must differ strongly; a quick luminance check is
            // enough to catch a token swapped by mistake.
            let text = palette.text.to_array();
            let surface = palette.surface.to_array();
            let diff: i32 = text
                .iter()
                .zip(surface.iter())
                .map(|(a, b)| i32::from(*a) - i32::from(*b))
                .map(i32::abs)
                .sum();
            assert!(diff > 300, "text and surface are too close: {diff}");
        }
    }

    #[test]
    fn accent_contrasts_with_its_label() {
        for palette in [LIGHT, DARK] {
            let accent = palette.accent.to_array();
            let on_accent = palette.on_accent.to_array();
            let diff: i32 = accent
                .iter()
                .zip(on_accent.iter())
                .map(|(a, b)| i32::from(*a) - i32::from(*b))
                .map(i32::abs)
                .sum();
            assert!(diff > 300, "accent label is unreadable: {diff}");
        }
    }
}
