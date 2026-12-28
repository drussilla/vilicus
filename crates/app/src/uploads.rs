//! Files dropped on the shown session: uploaded to its computer, their paths there copied and
//! typed into the session. winit doesn't say where in the window they are dropped, so the whole
//! window stands for the shown session.

use std::path::PathBuf;

use eframe::egui::{self, Align, Layout, Rect, RichText};
use vilicus_client::{
    Client, ConnState, SessionStatus, Uuid,
    upload::{Stage, Upload},
};

use crate::{
    header, privacy, terminal,
    theme::{self, color},
};

/// The width of a card's contents.
const WIDTH: f32 = 380.0;

/// The session that files are dropped on.
#[derive(Clone, Debug, PartialEq)]
pub struct Target {
    pub session: Uuid,
    pub machine: String,
    /// The machine's id in the network: its place in the client's list can change.
    pub member: Option<Uuid>,
    /// A session of this computer: nothing is uploaded, the files are already here.
    pub local: bool,
    /// The session's project, or its name without one.
    pub place: String,
    /// The session's program asked for pastes to be marked.
    pub bracketed: bool,
}

#[derive(Default)]
pub struct Uploads {
    jobs: Vec<Job>,
}

struct Job {
    id: Uuid,
    /// Why nothing could be dropped, without a target.
    target: Option<Target>,
    files: Vec<PathBuf>,
    /// The paths on the target's computer of the files that are there.
    stored: Vec<String>,
    state: State,
}

enum State {
    Running(Upload),
    Failed(String),
    /// All there and copied. The error: why the paths weren't typed into the session.
    Done(Result<(), &'static str>),
}

impl Uploads {
    /// Files dragged over the window (see [`dragging`]): shows over `pane` what dropping does,
    /// and takes dropped ones. `target`: the session they go to, or why there is none.
    pub fn drag(
        &mut self,
        ctx: &egui::Context,
        client: Option<&Client>,
        pane: Rect,
        target: Result<Target, String>,
    ) {
        hover(ctx, pane, &target);
        let files: Vec<PathBuf> = ctx.input(|i| {
            let files = i.raw.dropped_files.iter();
            files.map(|f| f.path().to_owned()).collect()
        });
        if files.is_empty() {
            return;
        }
        // A refused drop leaves the keyboard where it is, such as in a dialog's text field.
        if target.is_ok() {
            terminal::focus(ctx);
        }
        self.dropped(ctx, client, target, files);
    }

    /// Takes files dropped on `target`, or says why it can't.
    fn dropped(
        &mut self,
        ctx: &egui::Context,
        client: Option<&Client>,
        target: Result<Target, String>,
        files: Vec<PathBuf>,
    ) {
        self.jobs
            .retain(|job| matches!(job.state, State::Running(_)));
        let mut job = Job {
            id: Uuid::new_v4(),
            target: None,
            files,
            stored: Vec::new(),
            state: State::Failed(String::new()),
        };
        match target {
            Err(reason) => job.state = State::Failed(reason),
            Ok(target) if target.local => {
                let paths = job.files.iter().map(|p| p.to_str().map(str::to_owned));
                match paths.collect() {
                    Some(paths) => {
                        job.stored = paths;
                        job.target = Some(target);
                        job.settle(ctx, client);
                    }
                    None => job.state = State::Failed("The file's name isn't readable".into()),
                }
            }
            Ok(target) => {
                job.target = Some(target);
                job.start(client);
            }
        }
        self.jobs.push(job);
    }

    /// Finishes what has arrived. Not part of drawing: it goes on while the window is minimized
    /// or shows another session.
    pub fn poll(&mut self, ctx: &egui::Context, client: Option<&Client>) {
        for job in &mut self.jobs {
            job.poll(ctx, client);
        }
    }

    /// Whether files are on their way, or a failure waits to be seen.
    pub fn is_busy(&self) -> bool {
        (self.jobs.iter()).any(|job| !matches!(job.state, State::Done(_)))
    }

    pub fn is_empty(&self) -> bool {
        self.jobs.is_empty()
    }

    /// The client goes, and the connections with it.
    pub fn client_reset(&mut self) {
        for job in &mut self.jobs {
            if let State::Running(upload) = &job.state {
                job.stored.extend(upload.progress().stored);
                job.state = State::Failed("Machine connection was reset".into());
            }
        }
    }

    pub fn show(&mut self, ui: &mut egui::Ui, client: Option<&Client>) {
        self.jobs.retain_mut(|job| job.show(ui, client));
    }
}

impl Job {
    /// Uploads the files that aren't there yet.
    fn start(&mut self, client: Option<&Client>) {
        let place = self
            .target
            .as_ref()
            .and_then(|t| Some((t, find(client?, t)?)));
        self.state = match (client, place) {
            (Some(client), Some((target, m))) => {
                let left = self.files[self.stored.len()..].to_vec();
                State::Running(client.upload(m, target.session, left))
            }
            _ => State::Failed("The session is no longer available".into()),
        };
    }

    fn poll(&mut self, ctx: &egui::Context, client: Option<&Client>) {
        let State::Running(upload) = &self.state else {
            return;
        };
        let progress = upload.progress();
        match progress.stage {
            Stage::Connecting | Stage::Sending { .. } => {}
            Stage::Failed(reason) => {
                self.stored.extend(progress.stored);
                self.state = State::Failed(reason);
            }
            Stage::Finished => {
                self.stored.extend(progress.stored);
                self.settle(ctx, client);
            }
        }
    }

    /// All files are there: copies their paths and types them into the session.
    fn settle(&mut self, ctx: &egui::Context, client: Option<&Client>) {
        ctx.copy_text(self.stored.join("\n"));
        self.state = State::Done(self.insert(ctx, client));
    }

    /// Types the paths into the session the files were dropped on, without Enter.
    fn insert(&self, ctx: &egui::Context, client: Option<&Client>) -> Result<(), &'static str> {
        let text = typed(&self.stored)?;
        let target = self.target.as_ref().ok_or("no session")?;
        let client = client.ok_or("its computer isn't connected")?;
        let m = find(client, target).ok_or("the session is closed")?;
        let bracketed = {
            let mut state = client.lock(m);
            if !matches!(state.conn, ConnState::Connected { .. }) {
                return Err("its computer isn't connected");
            }
            let running = (state.sessions.iter())
                .any(|s| s.id == target.session && s.status == SessionStatus::Running);
            if !running {
                return Err("the session has ended");
            }
            match state.screens.get_mut(&target.session) {
                Some(screen) => {
                    screen.set_scroll(0);
                    terminal::input_sent(ctx);
                    screen.vt().bracketed_paste()
                }
                // Another session is shown by now.
                None => target.bracketed,
            }
        };
        let bytes = vilicus_term::encode_paste(&text, bracketed);
        client.input_without_resize(m, target.session, bytes);
        Ok(())
    }

    /// Draws the card; false when it is dismissed, which cancels what is on its way.
    fn show(&mut self, ui: &mut egui::Ui, client: Option<&Client>) -> bool {
        ui.push_id(self.id, |ui| {
            egui::Frame::popup(ui.style())
                .show(ui, |ui| {
                    ui.set_width(WIDTH);
                    self.contents(ui, client)
                })
                .inner
        })
        .inner
    }

    fn contents(&mut self, ui: &mut egui::Ui, client: Option<&Client>) -> bool {
        let ctx = ui.ctx().clone();
        let machine = self.target.as_ref().map_or("", |t| t.machine.as_str());
        let local = self.target.as_ref().is_some_and(|t| t.local);
        let count = match self.files.len() {
            1 => String::new(),
            n => format!("{n} files "),
        };
        let paths = if self.stored.len() == 1 {
            "path"
        } else {
            "paths"
        };
        let title = match &self.state {
            State::Running(_) => format!("Uploading {count}to {machine}"),
            State::Failed(_) => "Not uploaded".to_owned(),
            State::Done(_) if local && self.stored.len() == 1 => "Path copied".to_owned(),
            State::Done(_) if local => "Paths copied".to_owned(),
            State::Done(_) => format!("Uploaded {count}to {machine} · {paths} copied"),
        };
        let tint = match &self.state {
            State::Failed(_) => header::DANGER,
            _ => color(theme::TEXT),
        };
        let mut keep = true;
        ui.horizontal(|ui| {
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if !matches!(self.state, State::Running(_)) {
                    let close = ui.add(egui::Button::new("×").frame(false));
                    keep = !close.on_hover_text("Dismiss").clicked();
                }
                ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                    let title = RichText::new(title).strong().color(tint);
                    ui.add(egui::Label::new(title).truncate());
                });
            });
        });
        match &self.state {
            State::Running(upload) => {
                let (name, part) = match upload.progress().stage {
                    Stage::Sending { name, sent, total } if total > 0 => {
                        (name, (sent as f64 / total as f64) as f32)
                    }
                    Stage::Sending { name, .. } => (name, 1.0),
                    _ => ("Connecting…".to_owned(), 0.0),
                };
                let name = privacy::text(&ctx, &name).into_owned();
                ui.add(egui::Label::new(RichText::new(name).weak()).truncate());
                ui.horizontal(|ui| {
                    if ui.button("Cancel").clicked() {
                        keep = false;
                        terminal::focus(&ctx);
                    }
                    let width = ui.available_width();
                    let bar = egui::ProgressBar::new(part).show_percentage();
                    ui.add(bar.desired_width(width));
                });
            }
            State::Failed(reason) => {
                let reason = privacy::text(&ctx, reason).into_owned();
                ui.add(egui::Label::new(reason).wrap());
                if !self.stored.is_empty() {
                    let (done, all) = (self.stored.len(), self.files.len());
                    ui.label(RichText::new(format!("{done} of {all} files are uploaded.")).weak());
                }
                let again = (self.target.as_ref()).is_some_and(|t| {
                    !t.local && client.is_some_and(|client| find(client, t).is_some())
                });
                if self.target.as_ref().is_some_and(|t| !t.local)
                    && ui.add_enabled(again, egui::Button::new("Retry")).clicked()
                {
                    self.start(client);
                    terminal::focus(&ctx);
                }
            }
            State::Done(inserted) => {
                egui::ScrollArea::vertical()
                    .max_height(110.0)
                    .show(ui, |ui| {
                        for path in &self.stored {
                            let path = RichText::new(privacy::text(&ctx, path)).monospace();
                            ui.add(egui::Label::new(path).wrap());
                        }
                    });
                if let Err(reason) = inserted {
                    let note = format!("Not inserted: {reason}.");
                    ui.label(RichText::new(note).color(color(theme::WARNING)));
                }
                ui.horizontal(|ui| {
                    if ui.button("Copy").clicked() {
                        ctx.copy_text(self.stored.join("\n"));
                        terminal::focus(&ctx);
                    }
                    if ui.button("Insert").clicked() {
                        self.state = State::Done(self.insert(&ctx, client));
                        terminal::focus(&ctx);
                    }
                });
            }
        }
        if !keep {
            terminal::focus(&ctx);
        }
        keep
    }
}

/// Where the client has the target's machine now, if it lists the session.
fn find(client: &Client, target: &Target) -> Option<usize> {
    (0..client.machine_count()).find(|&m| {
        let state = client.lock(m);
        (m == 0) == target.local
            && state.config.id == target.member
            && state.sessions.iter().any(|s| s.id == target.session)
    })
}

/// The paths as one piece of a command line or prompt, a space after them.
fn typed(paths: &[String]) -> Result<String, &'static str> {
    // A line break would be an Enter.
    if paths.iter().flat_map(|p| p.chars()).any(char::is_control) {
        return Err("the path has a line break or another control character");
    }
    Ok(paths.iter().map(|p| quoted(p) + " ").collect())
}

/// `path` in quotes if a shell of its computer (told by the path's form) or an agent could take
/// it for something else than one word.
fn quoted(path: &str) -> String {
    let windows = path.starts_with(r"\\")
        || matches!(path.as_bytes(), [drive, b':', ..] if drive.is_ascii_alphabetic());
    let plain = if windows { r"\/:._-+~" } else { "/:._-+@%=" };
    if path
        .chars()
        .all(|c| c.is_alphanumeric() || plain.contains(c))
    {
        return path.to_owned();
    }
    if !windows {
        return format!("'{}'", path.replace('\'', r"'\''"));
    }
    // PowerShell takes typographic quotes for plain ones, and fills in `$` between double ones.
    if !path.contains(['$', '`', '“', '”', '„']) {
        return format!("\"{path}\"");
    }
    let mut text = String::from("'");
    for c in path.chars() {
        if matches!(c, '\'' | '‘' | '’' | '‚' | '‛') {
            text.push(c);
        }
        text.push(c);
    }
    text + "'"
}

/// Whether files are dragged over the window, or were dropped on it in this frame.
pub fn dragging(ctx: &egui::Context) -> bool {
    ctx.input(|i| !i.raw.hovered_files.is_empty() || !i.raw.dropped_files.is_empty())
}

/// What dropping would do, over `pane` while files are dragged over the window.
fn hover(ctx: &egui::Context, pane: Rect, target: &Result<Target, String>) {
    if ctx.input(|i| i.raw.hovered_files.is_empty()) {
        return;
    }
    let (text, tint) = match target {
        Ok(t) if t.local => ("Drop to insert the path".to_owned(), color(theme::ACCENT)),
        Ok(t) => {
            let place = privacy::text(ctx, &t.place);
            let text = format!("Drop to upload to {} · {place}", t.machine);
            (text, color(theme::ACCENT))
        }
        Err(reason) => (reason.clone(), color(theme::WARNING)),
    };
    let layer = egui::LayerId::new(egui::Order::Tooltip, egui::Id::unique("file-drop"));
    let painter = ctx.layer_painter(layer);
    let area = pane.shrink(8.0);
    let corner = theme::CORNER_RADIUS;
    painter.rect_filled(area, corner, color(theme::WINDOW_BG).gamma_multiply(0.85));
    let stroke = egui::Stroke::new(2.0, tint);
    painter.rect_stroke(area, corner, stroke, egui::StrokeKind::Inside);
    let font = egui::FontId::proportional(18.0);
    let width = (area.width() - 32.0).max(0.0);
    let text = painter.layout(text, font, color(theme::TEXT), width);
    let at = area.center() - text.size() / 2.0;
    painter.galley(at, text, color(theme::TEXT));
}

#[cfg(test)]
mod tests {
    use std::{
        sync::Arc,
        time::{Duration, Instant},
    };

    use eframe::egui::vec2;
    use vilicus_client::{MachineConfig, NetworkKey};
    use vilicus_helper::{Hub, HubConfig, network::NetworkConfig, shell::default_shell};

    use super::*;

    const TOKEN: &str = "test-token-0123456789abcdef";

    #[test]
    fn paths_are_quoted_for_the_shell_of_their_computer() {
        for (path, typed) in [
            (r"C:\work\log.txt", r"C:\work\log.txt"),
            (r"\\nas\share\žluť.png", r"\\nas\share\žluť.png"),
            (r"C:\a b\log (1).txt", r#""C:\a b\log (1).txt""#),
            (r"C:\a,b;c&d", r#""C:\a,b;c&d""#),
            (r"C:\it's.txt", r#""C:\it's.txt""#),
            (r"C:\$x\it's `n.txt", r"'C:\$x\it''s `n.txt'"),
            ("C:\\a” b’.txt", "'C:\\a” b’’.txt'"),
            ("/home/me/log.txt", "/home/me/log.txt"),
            ("/home/me/a b.txt", "'/home/me/a b.txt'"),
            ("/home/me/it's $x", r"'/home/me/it'\''s $x'"),
            (r"/home/me/a\b", r"'/home/me/a\b'"),
        ] {
            assert_eq!(quoted(path), typed, "{path}");
        }
        let several = [r"C:\a.txt".to_owned(), r"C:\b c.txt".to_owned()];
        assert_eq!(
            super::typed(&several).unwrap(),
            "C:\\a.txt \"C:\\b c.txt\" "
        );
    }

    #[test]
    fn a_path_that_would_press_enter_is_never_typed() {
        for path in ["/a\nrm -rf x", "/a\r", "/a\u{1b}[201~", "/a\u{85}"] {
            assert!(typed(&["/fine".into(), path.into()]).is_err(), "{path:?}");
        }
    }

    fn target(session: Uuid, local: bool) -> Target {
        Target {
            session,
            machine: "Office".into(),
            member: None,
            local,
            place: "Atlas".into(),
            bracketed: false,
        }
    }

    /// Three frames: the texts of the last one, and all that was put on the clipboard.
    fn frames(
        ctx: &egui::Context,
        mut draw: impl FnMut(&mut egui::Ui),
        hovered: bool,
    ) -> (Vec<String>, Vec<String>) {
        let (mut drawn, mut copied) = (Vec::new(), Vec::new());
        for _ in 0..3 {
            let mut raw = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, vec2(900.0, 600.0))),
                ..Default::default()
            };
            if hovered {
                raw.hovered_files.push(Default::default());
            }
            let out = ctx.run_ui(raw, |ui| draw(ui));
            let texts = out.shapes.iter().filter_map(|s| match &s.shape {
                egui::Shape::Text(t) => Some(t.galley.text().to_owned()),
                _ => None,
            });
            drawn = texts.collect();
            let commands = out.platform_output.commands.iter();
            copied.extend(commands.filter_map(|c| match c {
                egui::OutputCommand::CopyText(text) => Some(text.clone()),
                _ => None,
            }));
            out.drop_without_applying_deltas();
        }
        (drawn, copied)
    }

    #[test]
    fn a_file_for_this_computer_is_not_copied_anywhere() {
        let ctx = egui::Context::default();
        let mut uploads = Uploads::default();
        let file = PathBuf::from(r"C:\here\a b.txt");
        let mut files = Some(vec![file.clone()]);
        let (drawn, copied) = frames(
            &ctx,
            |ui| {
                if let Some(files) = files.take() {
                    let target = Ok(target(Uuid::new_v4(), true));
                    uploads.dropped(ui.ctx(), None, target, files);
                }
                uploads.show(ui, None);
            },
            false,
        );
        assert_eq!(copied, [file.to_str().unwrap()]);
        assert!(drawn.contains(&"Path copied".to_owned()), "{drawn:?}");
        assert!(drawn.contains(&"Insert".to_owned()), "{drawn:?}");
        let note = "Not inserted: its computer isn't connected.".to_owned();
        assert!(drawn.contains(&note), "{drawn:?}");
        // The card leaves the keyboard to the session, and doesn't hold up a restart.
        assert!(!terminal::covered(&ctx) && !uploads.is_busy());
    }

    #[test]
    fn a_refused_drop_says_why_until_the_next_one() {
        let ctx = egui::Context::default();
        let mut uploads = Uploads::default();
        let refused = || Err("Office is offline".to_owned());
        uploads.dropped(&ctx, None, refused(), vec!["a".into()]);
        uploads.dropped(&ctx, None, refused(), vec!["b".into()]);
        assert!(uploads.is_busy());
        let (drawn, copied) = frames(&ctx, |ui| uploads.show(ui, None), false);
        assert_eq!(drawn, ["×", "Not uploaded", "Office is offline"]);
        assert!(copied.is_empty());
    }

    #[test]
    fn dragging_files_over_the_window_says_where_they_go() {
        let ctx = egui::Context::default();
        let pane = Rect::from_min_size(egui::Pos2::ZERO, vec2(900.0, 600.0));
        let says = |target: Result<Target, String>, hovered| {
            frames(&ctx, |ui| hover(ui.ctx(), pane, &target), hovered).0
        };
        let office = target(Uuid::new_v4(), false);
        assert!(says(Ok(office.clone()), false).is_empty());
        assert_eq!(says(Ok(office), true), ["Drop to upload to Office · Atlas"]);
        let here = target(Uuid::new_v4(), true);
        assert_eq!(says(Ok(here), true), ["Drop to insert the path"]);
        assert_eq!(says(Err("Too old".into()), true), ["Too old"]);
    }

    #[derive(Debug)]
    struct File(PathBuf);

    impl egui::DroppedFile for File {
        fn path(&self) -> &std::path::Path {
            &self.0
        }
        fn bytes(&self) -> Result<Vec<u8>, String> {
            Err("not read".into())
        }
    }

    /// The window's own order: the terminal, the drop, then the form. What is typed after a
    /// drop: into the form's field, and into the terminal.
    fn typed_after_a_drop(in_dialog: bool, refused: bool) -> (String, Vec<u8>) {
        let ctx = egui::Context::default();
        let mut screen = vilicus_term::Screen::new(80, 24, 0);
        let mut uploads = Uploads::default();
        let mut draft = "dra".to_owned();
        let field = egui::Id::unique("draft");
        let mut input = Vec::new();
        let mut frame = |text: &str, dropped: bool, draft: &mut String| {
            let mut raw = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, vec2(900.0, 600.0))),
                ..Default::default()
            };
            if !text.is_empty() {
                raw.events.push(egui::Event::Text(text.into()));
            }
            if dropped {
                let file = File(PathBuf::from(r"C:\here\a.txt"));
                raw.dropped_files.push(Arc::new(file));
            }
            terminal::before_frame(&ctx);
            ctx.run_ui(raw, |ui| {
                let id = egui::Id::unique("session");
                let pane = ui.max_rect();
                let term = terminal::show(ui, id, Some(&mut screen), false, Ok("Open"));
                input.extend(term.input);
                if dragging(ui.ctx()) {
                    assert_eq!(terminal::covered(ui.ctx()), in_dialog);
                    let target = match refused {
                        true => Err("Close the open dialog or menu to drop files".into()),
                        false => Ok(target(Uuid::new_v4(), true)),
                    };
                    uploads.drag(ui.ctx(), None, pane, target);
                }
                let mut form = |ui: &mut egui::Ui| {
                    ui.add(egui::TextEdit::singleline(draft).id(field));
                };
                if in_dialog {
                    crate::dialog::modal(ui.ctx(), "form").show(ui.ctx(), form);
                } else {
                    egui::Area::new(egui::Id::unique("form")).show(ui.ctx(), |ui| form(ui));
                }
                uploads.show(ui, None);
            })
            .drop_without_applying_deltas();
        };
        frame("", false, &mut draft);
        ctx.memory_mut(|m| m.request_focus(field));
        frame("", false, &mut draft);
        frame("f", false, &mut draft);
        assert_eq!(draft, "draf", "the field has the keyboard");
        frame("", true, &mut draft);
        let kept = ctx.memory(|m| m.has_focus(field));
        assert_eq!(kept, refused, "in a dialog: {in_dialog}");
        frame("", false, &mut draft);
        frame("t", false, &mut draft);
        (draft, input)
    }

    #[test]
    fn a_refused_drop_leaves_the_keyboard_and_the_draft_in_the_text_field() {
        for in_dialog in [true, false] {
            let (draft, input) = typed_after_a_drop(in_dialog, true);
            assert_eq!(draft, "draft", "in a dialog: {in_dialog}");
            assert!(input.is_empty(), "in a dialog: {in_dialog}");
        }
        // A drop that is taken gives the session the keyboard.
        let (draft, input) = typed_after_a_drop(false, false);
        assert_eq!((draft.as_str(), input.as_slice()), ("draf", &b"t"[..]));
    }

    /// Ends its sessions when dropped: they outlive the hub.
    struct Office {
        hub: Arc<Hub>,
        client: Client,
        _runtime: tokio::runtime::Runtime,
        _dir: tempfile::TempDir,
    }

    impl Drop for Office {
        fn drop(&mut self) {
            self.hub.end_all();
        }
    }

    /// A member "Office" as machine 1 of a client; machine 0, this computer, is away.
    fn office() -> (Office, Uuid) {
        let dir = tempfile::tempdir().unwrap();
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let bind = tokio::net::TcpListener::bind("127.0.0.1:0");
        let listener = runtime.block_on(bind).unwrap();
        let address = listener.local_addr().unwrap();
        let network = NetworkConfig {
            discovery: None,
            addresses: Some(vec![address.to_string()]),
            ..NetworkConfig::new(dir.path().join("network.toml"), address.port())
        };
        let hub = Hub::new(HubConfig {
            token: TOKEN.into(),
            hostname: "office".into(),
            shell: default_shell(),
            network: Some(network),
            ..Default::default()
        });
        runtime.spawn(vilicus_helper::serve(listener, hub.clone()));
        let info = hub.network_info(true).unwrap();
        let member = MachineConfig {
            name: "Office".into(),
            address: address.to_string(),
            key: Some(NetworkKey::from_hex(info.key.as_deref().unwrap()).unwrap()),
            id: Some(info.machine_id),
            ..Default::default()
        };
        let here = MachineConfig {
            address: "127.0.0.1:0".into(),
            ..Default::default()
        };
        let client = Client::new(vec![here, member], Arc::new(|| {}));
        let office = Office {
            hub,
            client,
            _runtime: runtime,
            _dir: dir,
        };
        (office, info.machine_id)
    }

    fn eventually(what: &str, mut check: impl FnMut() -> bool) {
        let start = Instant::now();
        while !check() {
            assert!(start.elapsed() < Duration::from_secs(30), "no {what}");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// The whole way: uploaded, copied, and typed into the session it was dropped on, which
    /// isn't the shown one any more (no screen of it here).
    #[test]
    fn an_uploaded_files_path_is_copied_and_typed_into_its_session() {
        let (office, member) = office();
        let client = &office.client;
        let there = tempfile::tempdir().unwrap();
        eventually("connection", || {
            matches!(client.lock(1).conn, ConnState::Connected { .. })
        });
        client.spawn(1, "", there.path().to_str(), 200, 30);
        eventually("session", || client.lock(1).spawned.is_some());
        let session = client.lock(1).spawned.unwrap();
        let here = tempfile::tempdir().unwrap();
        let file = here.path().join("dropped file.txt");
        std::fs::write(&file, b"dropped").unwrap();

        let ctx = egui::Context::default();
        let mut uploads = Uploads::default();
        let mut on = target(session, false);
        on.member = Some(member);
        uploads.dropped(&ctx, Some(client), Ok(on), vec![file]);
        // Before it ends the client goes: the card can go on with the next one.
        uploads.client_reset();
        assert!(matches!(uploads.jobs[0].state, State::Failed(_)));
        uploads.jobs[0].stored.clear();
        uploads.jobs[0].start(Some(client));
        let mut copied = Vec::new();
        eventually("end of the upload", || {
            let poll = |ui: &mut egui::Ui| uploads.poll(ui.ctx(), Some(client));
            copied.extend(frames(&ctx, poll, false).1);
            !matches!(uploads.jobs[0].state, State::Running(_))
        });
        assert!(matches!(uploads.jobs[0].state, State::Done(Ok(()))));
        let path = uploads.jobs[0].stored[0].clone();
        assert_eq!(std::fs::read(&path).unwrap(), b"dropped");
        assert_eq!(copied, [path]);
        let (drawn, _) = frames(&ctx, |ui| uploads.show(ui, Some(client)), false);
        let title = "Uploaded to Office · path copied".to_owned();
        assert!(drawn.contains(&title), "{drawn:?}");

        client.attach(1, session, 200, 30);
        eventually("path in the session", || {
            let state = client.lock(1);
            let screen = state.screens.get(&session);
            screen.is_some_and(|s| s.vt().contents().replace('\n', "").contains("dropped file"))
        });
    }
}
