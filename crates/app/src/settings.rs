//! Preferences for this computer. The helper owns background work and installation.
use std::sync::mpsc;

use eframe::egui::{self, Align, Button, Color32, Frame, Layout, RichText, Stroke, Ui, vec2};
use vilicus_build::{Build, BuildId};
use vilicus_helper::{autostart, update};

use crate::{
    theme::{self, color},
    web_ui::{self, Status},
};

const LILAC: Color32 = Color32::from_rgb(180, 168, 255);
const BORDER: Color32 = Color32::from_rgb(51, 52, 63);
const RELEASES: &str = "https://github.com/drussilla/vilicus/releases/latest";

#[derive(Default)]
pub(super) struct Settings {
    pub open: bool,
    startup: Option<Result<bool, String>>,
    web: web_ui::Controls,
    check: Option<mpsc::Receiver<Result<BuildId, String>>>,
    latest: Option<Result<BuildId, String>>,
    #[cfg(windows)]
    install: Option<Result<(), &'static str>>,
}

// The symbols come from the bundled Cascadia Mono NF, including on Linux.
fn icon(glyph: &str) -> RichText {
    RichText::new(glyph).monospace().size(22.0).color(LILAC)
}

pub(super) fn hint(ui: &mut Ui, text: &str) {
    ui.label(
        RichText::new(text)
            .size(13.0)
            .color(Color32::from_rgb(169, 171, 185)),
    );
}

pub(super) fn button(text: &str, primary: bool) -> Button<'_> {
    let fill = if primary {
        [99, 83, 211]
    } else {
        theme::ITEM_SELECTED
    };
    Button::new(RichText::new(text).size(13.5).color(Color32::WHITE))
        .min_size(vec2(0.0, 30.0))
        .corner_radius(7)
        .fill(color(fill))
}

fn card(ui: &mut Ui, contents: impl FnOnce(&mut Ui)) {
    Frame::new()
        .fill(color(theme::SIDEBAR_BG))
        .stroke(Stroke::new(1.0, BORDER))
        .corner_radius(12)
        .inner_margin(16)
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.spacing_mut().item_spacing.y = 7.0;
            contents(ui);
        });
}

fn heading(ui: &mut Ui, glyph: &str, title: &str) {
    ui.label(icon(glyph));
    ui.label(RichText::new(title).size(17.0).strong());
}

/// A focusable button with checkbox semantics. The switch is drawn inside its hit area.
fn toggle(ui: &mut Ui, title: &str, detail: &str, on: bool) -> bool {
    ui.horizontal(|ui| {
        ui.vertical(|ui| {
            ui.set_width((ui.available_width() - 54.0).max(64.0));
            ui.spacing_mut().item_spacing.y = 2.0;
            ui.label(RichText::new(title).size(14.5));
            hint(ui, detail);
        });
        let r = ui
            .add(Button::new("").frame(false).min_size(vec2(44.0, 32.0)))
            .accessible_name(title);
        r.widget_info(|| egui::WidgetInfo::selected(egui::Role::CheckBox, true, on, title));
        let rect = egui::Rect::from_center_size(r.rect.center(), vec2(38.0, 22.0));
        let fill = if on {
            color(theme::ACCENT)
        } else {
            color([74, 77, 91])
        };
        let t = ui.ctx().animate_bool(r.id, on);
        ui.painter().rect_filled(rect, 11, fill);
        ui.painter().circle_filled(
            rect.center() + vec2(16.0 * t - 8.0, 0.0),
            8.0,
            Color32::WHITE,
        );
        if r.hovered() || r.has_focus() {
            ui.painter().rect_stroke(
                rect.expand(2.0),
                13,
                Stroke::new(1.0, LILAC),
                egui::StrokeKind::Outside,
            );
        }
        r.on_hover_cursor(egui::CursorIcon::PointingHand).clicked()
    })
    .inner
}

impl Settings {
    pub fn launcher(&mut self, ui: &mut Ui, folded: bool, web: &Status) {
        let gear = icon("\u{f013}");
        let button = if folded {
            Button::new(gear)
        } else {
            Button::new((gear, RichText::new("Settings").size(14.0)))
        };
        let r = ui
            .add(
                button
                    .frame_when_inactive(false)
                    .min_size(vec2(ui.available_width(), 34.0))
                    .corner_radius(8),
            )
            .accessible_name("Settings")
            .on_hover_text(format!("Settings  ·  Web UI {}", web.label()));
        if web.running() {
            ui.painter().circle_filled(
                r.rect.right_top() + vec2(-5.0, 6.0),
                3.0,
                color(theme::RUNNING),
            );
        }
        if r.clicked() {
            self.open = true;
            self.startup = None;
            self.web = Default::default();
        }
    }

    /// Returns whether to use the same validated restart as the sidebar prompt.
    pub fn show(
        &mut self,
        ctx: &egui::Context,
        web: &Status,
        hidden: &mut bool,
        build: Option<&Build>,
        restart: bool,
    ) -> bool {
        if !self.open {
            return false;
        }
        let mut close = false;
        let mut restart_clicked = false;
        let size = ctx.content_rect().size();
        let response = egui::Modal::new(egui::Id::unique("desktop-settings"))
            .backdrop_color(Color32::from_black_alpha(155))
            .frame(
                Frame::window(&ctx.global_style())
                    .fill(color(theme::WINDOW_BG))
                    .stroke(Stroke::new(1.0, BORDER))
                    .corner_radius(16)
                    .inner_margin(20),
            )
            .show(ctx, |ui| {
                ui.set_width((size.x - 64.0).clamp(200.0, 504.0));
                ui.set_max_height((size.y - 64.0).max(130.0));
                ui.visuals_mut().hyperlink_color = LILAC;
                ui.spacing_mut().button_padding = vec2(11.0, 5.0);
                ui.horizontal(|ui| {
                    ui.label(RichText::new("Settings").size(23.0).strong());
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        close = ui
                            .add(
                                Button::new(RichText::new("×").size(19.0))
                                    .frame_when_inactive(false),
                            )
                            .accessible_name("Close settings")
                            .clicked();
                    });
                });
                ui.add_space(12.0);
                egui::ScrollArea::vertical()
                    .max_height((size.y - 116.0).max(80.0))
                    .auto_shrink([false, true])
                    .show(ui, |ui| {
                        card(ui, |ui| self.general(ui, hidden));
                        ui.add_space(8.0);
                        card(ui, |ui| {
                            ui.horizontal_wrapped(|ui| {
                                heading(ui, "\u{f0ac}", "Web UI");
                                self.web.badge(ui, web);
                            });
                            self.web.show(ui, web);
                        });
                        ui.add_space(8.0);
                        card(ui, |ui| restart_clicked = self.updates(ui, build, restart));
                    });
            });
        if close || response.should_close() {
            self.open = false;
        }
        restart_clicked
    }

    fn general(&mut self, ui: &mut Ui, hidden: &mut bool) {
        ui.horizontal(|ui| heading(ui, "\u{f108}", "This computer"));
        let startup = self.startup.get_or_insert_with(read_startup);
        match startup {
            Ok(on) => {
                if toggle(
                    ui,
                    "Start at login",
                    "Run Vilicus in the background when you sign in.",
                    *on,
                ) {
                    let result = if *on {
                        autostart::uninstall()
                    } else {
                        std::env::current_exe()
                            .and_then(|exe| autostart::install(&exe))
                            .map(|_| ())
                    };
                    *startup = result
                        .map(|()| !*on)
                        .map_err(|e| format!("Couldn’t change startup: {e}"));
                }
            }
            Err(error) => {
                ui.colored_label(crate::sidebar::ERROR, error.as_str());
                if ui.button("Reload startup setting").clicked() {
                    *startup = read_startup();
                }
            }
        }
        ui.separator();
        if toggle(
            ui,
            "Hide project names",
            "Hide names in the app and alerts. Terminal text stays visible.",
            *hidden,
        ) {
            *hidden = !*hidden;
        }
    }

    fn check_now(&mut self, ctx: &egui::Context) {
        let (tx, rx) = mpsc::channel();
        let ctx = ctx.clone();
        let task = std::thread::Builder::new()
            .name("settings-release".into())
            .spawn(move || {
                let _ = tx.send(update::latest_build().map_err(|e| format!("{e:#}")));
                ctx.request_repaint();
            });
        match task {
            Ok(_) => {
                self.check = Some(rx);
                self.latest = None;
                #[cfg(windows)]
                {
                    self.install = None;
                }
            }
            Err(e) => self.latest = Some(Err(e.to_string())),
        }
    }

    fn updates(&mut self, ui: &mut Ui, build: Option<&Build>, restart: bool) -> bool {
        ui.horizontal_wrapped(|ui| {
            heading(ui, "\u{f0ab}", "Updates");
            hint(ui, concat!("Vilicus ", env!("CARGO_PKG_VERSION")));
        });
        if restart {
            ui.label("Vilicus was updated. Restart the window to finish.");
            return ui.add(button("Restart", true)).clicked();
        }
        if let Some(rx) = &self.check {
            let result = match rx.try_recv() {
                Ok(value) => Some(value),
                Err(mpsc::TryRecvError::Disconnected) => Some(Err("Check interrupted".into())),
                Err(mpsc::TryRecvError::Empty) => None,
            };
            if result.is_some() {
                self.latest = result;
                self.check = None;
            }
        }
        if let Some(current) = build {
            ui.label(
                RichText::new(current.id.as_str())
                    .monospace()
                    .size(12.0)
                    .color(LILAC),
            );
            if cfg!(windows) {
                hint(ui, "Checks GitHub at startup and every six hours.");
            } else if cfg!(target_os = "macos") {
                hint(ui, "Download and install macOS updates manually.");
            } else {
                hint(ui, "Download and install Linux updates manually.");
            }
        } else {
            hint(ui, "Development build. Automatic updates are off.");
        }
        if let Some(result) = &self.latest {
            match result {
                Err(e) => {
                    ui.colored_label(
                        crate::sidebar::ERROR,
                        format!("Couldn’t check for updates: {e}"),
                    );
                }
                Ok(id) if build.is_some_and(|b| b.id >= *id) => {
                    ui.colored_label(color(theme::RUNNING), "You’re up to date.");
                }
                Ok(id) => {
                    ui.label(format!("Latest stable build  ·  {}", id.short()));
                    #[cfg(windows)]
                    if build.is_some() {
                        match self.install {
                            Some(Ok(())) => hint(
                                ui,
                                "Update requested. Installation waits for 30 seconds without session input.",
                            ),
                            Some(Err(e)) => {
                                ui.colored_label(crate::sidebar::ERROR, e);
                            }
                            None => {
                                if ui.add(button("Install update", true)).clicked() {
                                    self.install = Some(request_install(id));
                                }
                            }
                        }
                    }
                }
            }
        }
        ui.horizontal_wrapped(|ui| {
            if self.check.is_some() {
                ui.spinner();
                ui.label("Checking GitHub…");
            } else if ui.add(button("Check for updates", false)).clicked() {
                self.check_now(ui.ctx());
            }
            ui.hyperlink_to("GitHub Releases", RELEASES);
        });
        false
    }
}

fn read_startup() -> Result<bool, String> {
    autostart::is_installed().map_err(|e| format!("Couldn’t read startup setting: {e}"))
}

#[cfg(windows)]
fn request_install(id: &BuildId) -> Result<(), &'static str> {
    use vilicus_helper::{config, signal};
    if update::read_failed(&config::config_dir().join("update-failed.toml"))
        .iter()
        .any(|f| f.build == id.as_str())
    {
        return Err("This update previously failed on this computer. Vilicus will skip it.");
    }
    signal::request_check(signal::PREFIX).map_err(
        |_| "The background updater is unavailable. Use GitHub Releases to upgrade manually.",
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::{Event, Pos2};
    use std::collections::HashMap;
    use vilicus_protocol::WebUiStatus;

    fn build() -> Build {
        Build {
            id: BuildId::parse("20261220T104803Z-d96384a").unwrap(),
            published: true,
        }
    }

    fn click(pos: Pos2) -> Vec<Event> {
        let mut events = vec![Event::PointerMoved(pos)];
        for pressed in [true, false] {
            events.push(Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed,
                modifiers: Default::default(),
            });
        }
        events
    }

    fn frame(
        width: f32,
        ctx: &egui::Context,
        events: Vec<Event>,
        draw: impl FnMut(&mut Ui),
    ) -> HashMap<String, Pos2> {
        let raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(Pos2::ZERO, vec2(width, 800.0))),
            events,
            ..Default::default()
        };
        let mut out = ctx.run_ui(raw, draw);
        let shapes = std::mem::take(&mut out.shapes);
        out.drop_without_applying_deltas();
        shapes
            .into_iter()
            .filter_map(|s| match s.shape {
                egui::Shape::Text(t) => {
                    let pos = t.visual_bounding_rect().center();
                    s.clip_rect
                        .contains(pos)
                        .then(|| (t.galley.job.text.clone(), pos))
                }
                _ => None,
            })
            .collect()
    }

    #[test]
    fn sidebar_opens_local_settings_and_escape_closes_them() {
        for width in [380.0, 800.0] {
            let ctx = egui::Context::default();
            let status = Status::Live(WebUiStatus::Running {
                listen: "127.0.0.1:7780".parse().unwrap(),
                origin: None,
            });
            let mut s = Settings::default();
            let folded = width < 500.0;
            let mut launcher =
                |events| frame(width, &ctx, events, |ui| s.launcher(ui, folded, &status));
            let pos = launcher(vec![])[if folded { "\u{f013}" } else { "Settings" }];
            launcher(click(pos));
            assert!(s.open);
            // Supply a local snapshot without querying the user's login entry.
            s.startup = Some(Ok(false));
            let mut hidden = false;
            let mut show = |events| {
                frame(width, &ctx, events, |ui| {
                    s.show(ui.ctx(), &status, &mut hidden, Some(&build()), false);
                })
            };
            show(vec![]);
            show(vec![]);
            let controls = show(vec![]);
            for label in [
                "Start at login",
                "Hide project names",
                "Running",
                "https://127.0.0.1:7780",
                "Open pairing card",
                "Apply address",
                "Disable",
                "Check for updates",
                "GitHub Releases",
            ] {
                assert!(controls.contains_key(label), "missing {label} at {width}");
            }
            show(vec![Event::Key {
                key: egui::Key::Escape,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: Default::default(),
            }]);
            assert!(!s.open);
        }
    }

    #[test]
    fn manual_check_reports_progress_results_and_restart() {
        let ctx = egui::Context::default();
        let (tx, rx) = mpsc::channel();
        let mut s = Settings {
            check: Some(rx),
            ..Default::default()
        };
        let render = |s: &mut Settings, current: Option<&Build>, restart| {
            frame(720.0, &ctx, vec![], |ui| {
                s.updates(ui, current, restart);
            })
        };
        let busy = render(&mut s, Some(&build()), false);
        assert!(busy.contains_key("Checking GitHub…"));
        assert!(!busy.contains_key("Check for updates"));
        tx.send(Ok(build().id)).unwrap();
        assert!(render(&mut s, Some(&build()), false).contains_key("You’re up to date."));
        let dev = render(&mut s, None, false);
        assert!(!dev.contains_key("Install update"));
        assert!(!dev.contains_key("You’re up to date."));
        s.latest = Some(Ok(BuildId::parse("20261221T111143Z-a6cb32b").unwrap()));
        let newer = render(&mut s, Some(&build()), false);
        assert_eq!(newer.contains_key("Install update"), cfg!(windows));
        let ready = render(&mut s, Some(&build()), true);
        assert!(ready.contains_key("Restart"));
        assert!(!ready.contains_key("Install update"));
        s.latest = Some(Err("offline".into()));
        let failed = render(&mut s, Some(&build()), false);
        assert!(failed.contains_key("Couldn’t check for updates: offline"));
        assert!(failed.contains_key("Check for updates"));
    }
}
