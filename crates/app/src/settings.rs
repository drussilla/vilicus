//! Preferences for this computer. The helper owns background work and installation.
use std::{path::PathBuf, sync::mpsc};

use eframe::egui::{self, Align, Button, Layout, RichText, Ui, vec2};
use vilicus_build::{Build, BuildId};
use vilicus_helper::{autostart, config, update};

use crate::{
    dialog::{self, LILAC, button, card, hint, toggle},
    theme::{self, color},
    web_ui::{self, Status},
};

const RELEASES: &str = "https://github.com/drussilla/vilicus/releases/latest";

#[derive(Default)]
pub(super) struct Settings {
    pub open: bool,
    startup: Option<Result<bool, String>>,
    restore: Option<Result<bool, String>>,
    web: web_ui::Controls,
    check: Option<mpsc::Receiver<Result<BuildId, String>>>,
    latest: Option<Result<BuildId, String>>,
    #[cfg(any(windows, target_os = "macos"))]
    install: Option<Result<(), &'static str>>,
    /// "Update automatically", read when Settings opens.
    automatic: Option<Result<bool, String>>,
    /// The `helper.toml` that keeps it; `None`: this computer's.
    file: Option<PathBuf>,
}

// The symbols come from the bundled Cascadia Mono NF, including on Linux.
fn icon(glyph: &str) -> RichText {
    RichText::new(glyph).monospace().size(22.0).color(LILAC)
}

fn heading(ui: &mut Ui, glyph: &str, title: &str) {
    ui.label(icon(glyph));
    ui.label(RichText::new(title).size(17.0).strong());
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
            self.restore = None;
            self.automatic = None;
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
        let response = dialog::modal(ctx, "desktop-settings").show(ctx, |ui| {
            ui.set_width((size.x - 64.0).clamp(200.0, 504.0));
            ui.set_max_height((size.y - 64.0).max(130.0));
            ui.visuals_mut().hyperlink_color = LILAC;
            ui.spacing_mut().button_padding = vec2(11.0, 5.0);
            ui.horizontal(|ui| {
                ui.label(RichText::new("Settings").size(23.0).strong());
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    close = ui
                        .add(Button::new(RichText::new("×").size(19.0)).frame_when_inactive(false))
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
        self.restore_switch(ui);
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

    fn restore_switch(&mut self, ui: &mut Ui) {
        let file = self.file.clone().unwrap_or_else(config::config_file);
        let restore = self.restore.get_or_insert_with(|| {
            config::auto_restore(&file).map_err(|e| format!("Automatic restore is off: {e}"))
        });
        let on = matches!(restore, Ok(true));
        if toggle(
            ui,
            "Restore sessions at startup",
            "Reopen shells and resume chats with normal permissions. Turn off to ask first.",
            on,
        ) {
            *restore = config::set_auto_restore(&file, !on)
                .map(|()| !on)
                .map_err(|e| format!("Couldn’t change session restore: {e}"));
        }
        if let Err(error) = restore {
            ui.colored_label(crate::sidebar::ERROR, error.as_str());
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
                #[cfg(any(windows, target_os = "macos"))]
                {
                    self.install = None;
                }
            }
            Err(e) => self.latest = Some(Err(e.to_string())),
        }
    }

    /// The "Update automatically" switch; returns whether it is on.
    fn automatic_switch(&mut self, ui: &mut Ui) -> bool {
        let file = self.file.clone().unwrap_or_else(config::config_file);
        let read =
            || config::auto_update(&file).map_err(|e| format!("Automatic updates are off: {e}"));
        let automatic = self.automatic.get_or_insert_with(read);
        // A value that can't be read shows as off, which is how the updater takes it.
        let on = matches!(automatic, Ok(true));
        if toggle(
            ui,
            "Update automatically",
            "Check every minute. Install and restart after 30 seconds without input.",
            on,
        ) {
            *automatic = config::set_auto_update(&file, !on)
                .map(|()| !on)
                .map_err(|e| format!("Couldn’t change automatic updates: {e}"));
        }
        if let Err(error) = automatic {
            ui.colored_label(crate::sidebar::ERROR, error.as_str());
        }
        matches!(automatic, Ok(true))
    }

    fn updates(&mut self, ui: &mut Ui, build: Option<&Build>, restart: bool) -> bool {
        ui.horizontal_wrapped(|ui| {
            heading(ui, "\u{f0ab}", "Updates");
            hint(ui, concat!("Vilicus ", env!("CARGO_PKG_VERSION")));
        });
        // Only where Vilicus can update itself. Above the restart note: it applies to that too.
        let automatic =
            cfg!(any(windows, target_os = "macos")) && build.is_some() && self.automatic_switch(ui);
        if restart {
            ui.label(if automatic {
                "Vilicus was updated. The window restarts by itself once Settings is closed and it had no input for 30 seconds."
            } else {
                "Vilicus was updated. Restart the window to finish."
            });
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
            if cfg!(not(any(windows, target_os = "macos"))) {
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
                    #[cfg(any(windows, target_os = "macos"))]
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

#[cfg(any(windows, target_os = "macos"))]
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
            s.restore = Some(Ok(true));
            s.automatic = Some(Ok(true));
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
                "Restore sessions at startup",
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
    fn restore_defaults_on_and_remembers_the_local_choice() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("helper.toml");
        let ctx = egui::Context::default();
        let mut s = Settings {
            file: Some(file.clone()),
            ..Default::default()
        };
        let draw = |s: &mut Settings, events| frame(500.0, &ctx, events, |ui| s.restore_switch(ui));
        let pos = draw(&mut s, vec![])["Restore sessions at startup"];
        assert_eq!(s.restore, Some(Ok(true)));
        assert!(!file.exists());
        config::set_auto_update(&file, false).unwrap();
        let token = config::read_token(&file).unwrap();
        for on in [false, true] {
            draw(&mut s, click(pos));
            s.restore = None;
            draw(&mut s, vec![]);
            assert_eq!(s.restore, Some(Ok(on)));
            assert!(!config::auto_update(&file).unwrap());
            assert_eq!(config::read_token(&file).unwrap(), token);
        }
    }

    #[test]
    fn the_automatic_switch_is_on_until_turned_off_and_is_kept() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("helper.toml");
        let ctx = egui::Context::default();
        let mut s = Settings {
            file: Some(file.clone()),
            ..Default::default()
        };
        let press = |key| {
            let event = |pressed| Event::Key {
                key,
                physical_key: None,
                pressed,
                repeat: false,
                modifiers: Default::default(),
            };
            vec![event(true), event(false)]
        };
        let render = |s: &mut Settings, events, current: Option<&Build>, restart| {
            frame(720.0, &ctx, events, |ui| {
                s.updates(ui, current, restart);
            })
        };
        let supported = cfg!(any(windows, target_os = "macos"));
        let shown = render(&mut s, vec![], Some(&build()), false);
        assert_eq!(shown.contains_key("Update automatically"), supported);
        let dev = render(&mut s, vec![], None, false);
        assert!(!dev.contains_key("Update automatically"));
        if !supported {
            return;
        }
        assert_eq!(s.automatic, Some(Ok(true)), "on by default");
        assert!(!file.exists(), "looking writes nothing");
        // The switch is the first thing Tab reaches, also while a restart is waiting.
        render(&mut s, press(egui::Key::Tab), Some(&build()), true);
        for on in [false, true, false] {
            render(&mut s, press(egui::Key::Space), Some(&build()), true);
            assert_eq!(s.automatic, Some(Ok(on)));
            assert_eq!(config::auto_update(&file).unwrap(), on);
            let note = render(&mut s, vec![], Some(&build()), true);
            assert!(note.contains_key("Restart"));
            let by_hand = "Vilicus was updated. Restart the window to finish.";
            assert_eq!(note.contains_key(by_hand), !on);
        }
        // Read again when Settings opens the next time; unreadable counts as off.
        std::fs::write(&file, "auto_update = 1").unwrap();
        s.automatic = None;
        render(&mut s, vec![], Some(&build()), false);
        assert!(matches!(s.automatic, Some(Err(_))));
    }

    #[test]
    fn manual_check_reports_progress_results_and_restart() {
        let ctx = egui::Context::default();
        let (tx, rx) = mpsc::channel();
        let mut s = Settings {
            check: Some(rx),
            automatic: Some(Ok(false)),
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
        // By hand, also with automatic updates off.
        let newer = render(&mut s, Some(&build()), false);
        assert_eq!(
            newer.contains_key("Install update"),
            cfg!(any(windows, target_os = "macos"))
        );
        let ready = render(&mut s, Some(&build()), true);
        assert!(ready.contains_key("Restart"));
        assert!(!ready.contains_key("Install update"));
        s.latest = Some(Err("offline".into()));
        let failed = render(&mut s, Some(&build()), false);
        assert!(failed.contains_key("Couldn’t check for updates: offline"));
        assert!(failed.contains_key("Check for updates"));
    }
}
