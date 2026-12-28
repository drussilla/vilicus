use std::{
    path::Path,
    time::{Duration, Instant},
};

use eframe::egui;
use vilicus_client::{
    Client, Uuid,
    download::{Download, FileTarget, Progress},
};

use crate::uploads::Uploads;

const CARD_DELAY: Duration = Duration::from_millis(400);

#[derive(Default)]
pub struct Downloads {
    jobs: Vec<Job>,
}

struct Job {
    id: Uuid,
    machine: String,
    member_id: Option<Uuid>,
    target: FileTarget,
    transfer: Option<Download>,
    started: Instant,
    edited_base: Option<String>,
    opened: bool,
    focus: bool,
    message: Option<String>,
}

impl Downloads {
    pub fn start(&mut self, client: &Client, machine: usize, name: &str, target: FileTarget) {
        let member_id = client.lock(machine).config.id;
        if let Some(job) = self.jobs.iter_mut().find(|j| {
            j.member_id == member_id
                && j.target.local == target.local
                && j.target.session == target.session
                && j.target.path == target.path
                && j.target.project == target.project
                && j.target.task == target.task
                && j.transfer.as_ref().is_some_and(|t| {
                    matches!(
                        t.progress(),
                        Progress::Requesting
                            | Progress::NeedsDirectory { .. }
                            | Progress::Receiving { .. }
                    )
                })
        }) {
            job.focus = true;
            return;
        }
        let transfer = client.download(machine, target.clone(), None);
        self.jobs.push(Job {
            id: Uuid::new_v4(),
            machine: name.into(),
            member_id,
            target,
            transfer: Some(transfer),
            started: Instant::now(),
            edited_base: None,
            opened: false,
            focus: true,
            message: None,
        });
    }

    /// Whether a card is still up: a transfer runs, or its result waits to be seen.
    pub fn is_open(&self) -> bool {
        !self.jobs.is_empty()
    }

    pub fn client_reset(&mut self) {
        for job in &mut self.jobs {
            if job.transfer.as_ref().is_some_and(|t| {
                matches!(
                    t.progress(),
                    Progress::NeedsDirectory { .. }
                        | Progress::Requesting
                        | Progress::Receiving { .. }
                )
            }) {
                job.transfer = None;
            }
        }
    }

    /// The cards at the bottom right, those of `uploads` below the downloads.
    pub fn show(&mut self, ctx: &egui::Context, client: Option<&Client>, uploads: &mut Uploads) {
        if self.jobs.is_empty() && uploads.is_empty() {
            return;
        }
        egui::Area::new(egui::Id::unique("terminal-file-downloads"))
            .anchor(egui::Align2::RIGHT_BOTTOM, [-12., -12.])
            .movable(false)
            .order(egui::Order::Foreground)
            .show(ctx, |ui| {
                let max_height = ctx.content_rect().height() * 0.8;
                // Allow the stack to grow past its previous frame; auto-shrink fits short stacks.
                egui::ScrollArea::vertical()
                    .min_scrolled_height(max_height)
                    .max_height(max_height)
                    .show(ui, |ui| {
                        self.jobs.retain_mut(|job| job.show(ui, client));
                        uploads.show(ui, client);
                    });
            });
    }
}

impl Job {
    fn show(&mut self, ui: &mut egui::Ui, client: Option<&Client>) -> bool {
        let state = self
            .transfer
            .as_ref()
            .map(Download::progress)
            .unwrap_or_else(|| Progress::Failed("Machine connection was reset".into()));
        let age = self.started.elapsed();
        if let Progress::Finished(path) = &state
            && !self.opened
        {
            self.opened = true;
            if viewer_supported(path) {
                match open::that_detached(path) {
                    Ok(()) if age < CARD_DELAY => return false,
                    Ok(()) => {}
                    Err(e) => self.message = Some(format!("Couldn't open the file: {e}")),
                }
            }
        }
        if matches!(state, Progress::Requesting | Progress::Receiving { .. }) && age < CARD_DELAY {
            ui.ctx().request_repaint_after(CARD_DELAY - age);
            return true;
        }
        let card = ui.push_id(self.id, |ui| {
            egui::Frame::popup(ui.style())
                .show(ui, |ui| {
                    ui.set_width(305.);
                    let filename = self
                        .target
                        .path
                        .rsplit(['/', '\\'])
                        .next()
                        .unwrap_or(&self.target.path);
                    ui.add(egui::Label::new(egui::RichText::new(filename).strong()).truncate())
                        .on_hover_text(format!("{} · {}", self.machine, self.target.path));
                    self.controls(ui, state, client)
                })
                .inner
        });
        if std::mem::take(&mut self.focus) {
            card.response.scroll_to_me(None);
        }
        card.inner
    }

    /// Returns false when this card is dismissed. Dropping its handle cancels the worker.
    fn controls(&mut self, ui: &mut egui::Ui, state: Progress, client: Option<&Client>) -> bool {
        match state {
            Progress::Requesting => {
                ui.horizontal(|ui| {
                    let keep = !ui.button("Cancel").clicked();
                    ui.label("Requesting…");
                    keep
                })
                .inner
            }
            Progress::Receiving { written, total, .. } => {
                let fraction = if total == 0 {
                    1.
                } else {
                    (written as f64 / total as f64) as f32
                };
                ui.horizontal(|ui| {
                    let keep = !ui.button("Cancel").clicked();
                    ui.add(
                        egui::ProgressBar::new(fraction)
                            .show_percentage()
                            .desired_width(ui.available_width()),
                    );
                    keep
                })
                .inner
            }
            Progress::NeedsDirectory { base, error } => {
                ui.label("Check the source folder.").on_hover_text(error);
                let edit = self.edited_base.get_or_insert(base);
                ui.text_edit_singleline(edit);
                ui.horizontal(|ui| {
                    if ui
                        .add_enabled(!edit.trim().is_empty(), egui::Button::new("Retry"))
                        .clicked()
                        && let Some(transfer) = &self.transfer
                    {
                        self.started = Instant::now();
                        transfer.retry_from(edit.clone());
                    }
                    !ui.button("Cancel").clicked()
                })
                .inner
            }
            Progress::Failed(reason) => {
                ui.add(egui::Label::new(&reason).truncate())
                    .on_hover_text(reason);
                let source = client.and_then(|client| {
                    let index = (0..client.machine_count()).find(|&m| {
                        let state = client.lock(m);
                        (m == 0) == self.target.local
                            && state.config.id == self.member_id
                            && state.sessions.iter().any(|s| s.id == self.target.session)
                    })?;
                    Some((client, index))
                });
                ui.horizontal(|ui| {
                    if ui
                        .add_enabled(source.is_some(), egui::Button::new("Retry"))
                        .clicked()
                        && let Some((client, m)) = source
                    {
                        self.transfer = Some(client.download(m, self.target.clone(), None));
                        self.started = Instant::now();
                        self.edited_base = None;
                    }
                    !ui.button("Dismiss").clicked()
                })
                .inner
            }
            Progress::Finished(path) => {
                if let Some(message) = &self.message {
                    ui.add(egui::Label::new(message).truncate())
                        .on_hover_text(message);
                }
                ui.horizontal(|ui| {
                    if ui
                        .button("Show in folder")
                        .on_hover_text(path.display().to_string())
                        .clicked()
                        && let Some(parent) = path.parent()
                        && let Err(e) = open::that_detached(parent)
                    {
                        self.message = Some(e.to_string());
                    }
                    !ui.button("Dismiss").clicked()
                })
                .inner
            }
        }
    }
}

fn viewer_supported(path: &Path) -> bool {
    let ext = path
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    matches!(
        ext.as_str(),
        "pdf"
            | "txt"
            | "md"
            | "log"
            | "csv"
            | "tsv"
            | "json"
            | "toml"
            | "yaml"
            | "yml"
            | "rs"
            | "c"
            | "h"
            | "cpp"
            | "hpp"
            | "go"
            | "java"
            | "png"
            | "jpg"
            | "jpeg"
            | "gif"
            | "webp"
            | "bmp"
            | "docx"
            | "xlsx"
            | "pptx"
            | "odt"
            | "ods"
            | "odp"
            | "mp3"
            | "wav"
            | "mp4"
            | "webm"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn failed_job() -> Job {
        Job {
            id: Uuid::new_v4(),
            machine: "Office".into(),
            member_id: None,
            target: FileTarget {
                session: Uuid::new_v4(),
                path: "out/report.pdf".into(),
                project: None,
                task: None,
                local: false,
            },
            transfer: None,
            started: Instant::now(),
            edited_base: None,
            opened: false,
            focus: false,
            message: None,
        }
    }

    #[test]
    fn download_stack_fits_content_and_keeps_actions_on_one_row() {
        let ctx = egui::Context::default();
        let mut downloads = Downloads::default();
        let draw = |downloads: &mut Downloads| {
            let mut action_positions = Vec::new();
            for _ in 0..4 {
                let raw = egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(800., 600.),
                    )),
                    ..Default::default()
                };
                let out = ctx.run_ui(raw, |ui| {
                    downloads.show(ui.ctx(), None, &mut Uploads::default())
                });
                action_positions = out
                    .shapes
                    .iter()
                    .filter_map(|s| match &s.shape {
                        egui::Shape::Text(t) if matches!(t.galley.text(), "Retry" | "Dismiss") => {
                            Some(t.pos)
                        }
                        _ => None,
                    })
                    .collect();
                out.drop_without_applying_deltas();
            }
            let rect = ctx.memory(|m| {
                m.area_rect(egui::Id::unique("terminal-file-downloads"))
                    .unwrap()
            });
            (rect, action_positions)
        };

        downloads.jobs.push(failed_job());
        let (single, actions) = draw(&mut downloads);
        assert_eq!(actions.len(), 2);
        assert_eq!(actions[0].y, actions[1].y);
        assert!(actions[0].x < actions[1].x);
        assert!(
            (single.bottom() - actions[0].y) < 35.,
            "{single:?} {actions:?}"
        );
        downloads.jobs.push(failed_job());
        let (two, _) = draw(&mut downloads);
        assert!((two.height() - 2. * single.height()).abs() < 10.);
        downloads.jobs.extend((0..12).map(|_| failed_job()));
        let (many, _) = draw(&mut downloads);
        assert!((many.height() - 480.).abs() < 2., "{many:?}");
        downloads.jobs.truncate(1);
        assert_eq!(draw(&mut downloads).0, single);
    }
}
