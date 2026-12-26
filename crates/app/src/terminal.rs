//! The terminal pane: draws the selected session's screen, turns keys into bytes and scrolls
//! back through history.

use std::{
    ops::Range,
    time::{Duration, Instant},
};

use eframe::egui::{
    self, Align2, Color32, Event, EventFilter, FontId, Id, MouseWheelUnit, PointerButton, Pos2,
    Rect, RichText, Sense, Stroke, StrokeKind, Vec2, pos2, vec2,
};
use vilicus_protocol::performance::PaneTiming;
use vilicus_term::Link;
use vilicus_term::{
    Key, Mods, MouseAction, MouseButton, Pos, Rgb, Screen, cursor, encode_ctrl, encode_key,
    encode_mouse, encode_paste, line_at, link_at, text_between, vt100, word_at,
};

use crate::theme::{self, color};

/// What the pane produced this frame.
pub struct TermOutput {
    /// Bytes typed or pasted into the pane, for the session.
    pub input: Vec<u8>,
    /// `input` is more than mouse motion: the session takes this pane's size.
    pub takes_size: bool,
    /// The grid (cols, rows) that fits the pane.
    pub pane: (u16, u16),
    /// "Fit to my window" was pressed.
    pub fit: bool,
    pub copied_selection: bool,
    /// The file path Ctrl+clicked, as the screen shows it.
    pub open_file: Option<String>,
    /// The file path Ctrl+Shift+clicked, as the screen shows it, and where: its full path is
    /// to be copied.
    pub copy_path: Option<(String, Pos2)>,
    pub timing: PaneTiming,
}

mod rows;
use rows::DrawRows;

/// Lines scrolled per wheel notch.
const LINES_PER_NOTCH: f32 = 3.0;
/// Space between the pane's edge and the grid.
const GRID_MARGIN: f32 = 8.0;

/// The pane's widget id, so the app can hand it the keyboard back.
fn pane_id() -> Id {
    Id::unique("vilicus-terminal-pane")
}

/// Gives the pane keyboard focus (after a click on a header button or a dialog, so keys such
/// as Tab go to the session instead of moving the focus).
pub fn focus(ctx: &egui::Context) {
    ctx.memory_mut(|m| m.request_focus(pane_id()));
}

/// Tells the pane that bytes reached the session from elsewhere (the header's key buttons),
/// which drops the selection as input typed into the pane does.
pub fn input_sent(ctx: &egui::Context) {
    ctx.data_mut(|d| d.insert_temp::<Option<Selection>>(selection_id(), None));
}

/// How things were when the frame began (see [`before_frame`]).
#[derive(Clone, Copy, Default)]
struct Before {
    /// A dialog, menu or popup was open.
    covered: bool,
    /// The keys held; the frame's events say what changes (`Event::ModifiersChanged`).
    modifiers: egui::Modifiers,
}

/// Call before each frame, with the state the frame before left (eframe's `raw_input_hook`):
/// the key or click that closes a menu or dialog does so before the pane is drawn.
pub fn before_frame(ctx: &egui::Context) {
    let before = Before {
        covered: overlay_open(ctx),
        modifiers: ctx.input(|i| i.modifiers),
    };
    ctx.data_mut(|d| d.insert_temp(before_id(), before));
}

fn before(ctx: &egui::Context) -> Before {
    ctx.data(|d| d.get_temp(before_id())).unwrap_or_default()
}

/// egui-winit reports Ctrl+Insert on Windows as Ctrl+C: puts the Insert key before such a copy,
/// so the pane can tell them apart. `insert_down`: the key is down now.
#[cfg(any(windows, test))]
pub fn mark_insert_copies(events: &mut Vec<Event>, insert_down: bool) {
    let is_insert = |i: usize| {
        if events[i] != Event::Copy {
            return false;
        }
        // A key released since tells which one it was.
        let released = events[i..].iter().find_map(|ev| match ev {
            Event::Key {
                key: key @ (egui::Key::Insert | egui::Key::C),
                pressed: false,
                ..
            } => Some(*key == egui::Key::Insert),
            _ => None,
        });
        released.unwrap_or(insert_down)
    };
    let inserts: Vec<usize> = (0..events.len()).filter(|&i| is_insert(i)).collect();
    for &i in inserts.iter().rev() {
        let insert = Event::Key {
            key: egui::Key::Insert,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::CTRL | egui::Modifiers::COMMAND,
        };
        events.insert(i, insert);
    }
}

/// Whether a dialog, menu or popup is open, or was when this frame began: what is typed,
/// pasted or clicked is its, never the session's.
pub fn covered(ctx: &egui::Context) -> bool {
    overlay_open(ctx) || before(ctx).covered
}

fn overlay_open(ctx: &egui::Context) -> bool {
    egui::Popup::is_any_open(ctx) || ctx.memory(|m| m.top_modal_layer().is_some())
}

fn before_id() -> Id {
    pane_id().with("before")
}

/// Where the pane keeps its [`Selection`].
fn selection_id() -> Id {
    pane_id().with("selection")
}

/// Draws `screen` (none yet: an empty pane) of the session named `key` and collects input for
/// it. While `offline`, the screen is dimmed under a "reconnecting…" note and input is ignored.
pub fn show(
    ui: &mut egui::Ui,
    key: Id,
    screen: Option<&mut Screen>,
    offline: bool,
    file_action: Result<&str, &str>,
) -> TermOutput {
    let start = Instant::now();
    let outer = ui.available_rect_before_wrap().shrink(theme::TERM_PADDING);
    let resp = ui.interact(outer, pane_id(), Sense::click());
    let painter = ui.painter_at(outer);
    let shade = |rgb: Rgb| shaded(rgb, offline);
    painter.rect_filled(outer, theme::CORNER_RADIUS, shade(theme::TERM_BG));

    let font = FontId::monospace(theme::TERM_FONT_SIZE);
    let cell = cell_size(ui);
    let inner = outer.shrink(GRID_MARGIN);
    let pane = pane_grid(inner, cell);
    let mut out = TermOutput {
        input: Vec::new(),
        takes_size: false,
        pane,
        fit: false,
        copied_selection: false,
        open_file: None,
        copy_path: None,
        timing: PaneTiming::default(),
    };

    // Take focus on the press. A held press or a selection drag may never become a click.
    let pressed = resp.is_pointer_button_down_on() && ui.input(|i| i.pointer.primary_pressed());
    if pressed || resp.clicked() || ui.memory(|m| m.focused().is_none()) {
        resp.request_focus();
    }
    let focused = resp.has_focus();
    // Keys count only if the pane had the keyboard before this frame or was clicked now:
    // the Enter or Esc that leaves a text field elsewhere frees the focus in this same frame,
    // and must not reach the session as well.
    let typing = focused && (resp.clicked() || ui.memory(|m| m.had_focus_last_frame(resp.id)));
    if focused {
        // Tab, arrows and Esc go to the session instead of moving egui's focus.
        ui.memory_mut(|m| {
            m.set_focus_lock_filter(
                resp.id,
                EventFilter {
                    tab: true,
                    horizontal_arrows: true,
                    vertical_arrows: true,
                    escape: true,
                },
            )
        });
    }

    let Some(screen) = screen else {
        if offline {
            reconnecting(&painter, outer);
        }
        out.timing.input_us = start.elapsed().as_micros() as u64;
        return out;
    };
    let (cols, rows) = screen.size();

    // Input and wheel.
    let (app_cursor, bracketed) = (
        screen.vt().application_cursor(),
        screen.vt().bracketed_paste(),
    );
    let hovered = resp.hovered();
    let mut wheel = 0.0;
    // Mouse reports go to the program when it asked for them (Claude Code does) and the live
    // screen is shown; Shift keeps the pane's own behaviour (Shift+wheel scrolls history).
    let (mode, encoding) = (
        screen.vt().mouse_protocol_mode(),
        screen.vt().mouse_protocol_encoding(),
    );
    let reporting = mode != vt100::MouseProtocolMode::None && !offline && screen.scroll() == 0;
    let shown = view_range(screen.vt(), rows, pane.1);
    let mut grid = Grid {
        origin: inner.min,
        cell,
        rows: shown,
        cols,
    };
    let mouse_id = pane_id().with("mouse");
    let mut mouse: MouseState = ui.data(|d| d.get_temp(mouse_id)).unwrap_or_default();
    // A selection made in another session, or before a resize, is gone before anything uses it.
    let mut selection = ui
        .data(|d| d.get_temp::<Option<Selection>>(selection_id()))
        .flatten()
        .filter(|s| !s.is_stale(key, screen));
    let mut copy = None;
    let mut open = None;
    // The link the last Ctrl+press opened, and when: a double click must not open it twice.
    let opened_id = key.with("opened-link");
    let mut last_open = ui
        .data(|d| d.get_temp::<Option<(String, f64)>>(opened_id))
        .flatten();
    let double_click = ui.ctx().options(|o| o.input_options.max_double_click_delay);
    let hover_pos = ui.input(|i| i.pointer.hover_pos());
    // A character carries no modifiers: the ones held when it came.
    let mut mods = before(ui.ctx()).modifiers;
    // The event before was Ctrl+Insert: the copy after it is the same key press.
    let mut inserted = false;
    // Bytes of `out.input` that only report the pointer moving.
    let mut motion = 0;
    ui.input(|i| {
        let report = |out: &mut Vec<u8>, action, at: (u16, u16), m: &egui::Modifiers| {
            let mods = Mods {
                shift: m.shift,
                ctrl: m.ctrl,
                alt: m.alt,
            };
            if let Some(bytes) = encode_mouse(action, at.0, at.1, mods, mode, encoding) {
                out.extend(bytes);
            }
        };
        for ev in &i.events {
            match ev {
                Event::ModifiersChanged(m) => mods = *m,
                Event::Key { modifiers, .. } => mods = *modifiers,
                Event::WindowFocused(false) => mods = Default::default(),
                _ => {}
            }
            let file = match ev {
                Event::PointerButton {
                    pos,
                    button: PointerButton::Primary,
                    pressed: true,
                    modifiers,
                } if hovered && link_modifier(modifiers) && file_action.is_ok() => grid
                    .pos_at(*pos, false)
                    .and_then(|at| {
                        selected_file(selection.as_ref(), at)
                            .or_else(|| vilicus_term::file_at(screen.vt(), at))
                    })
                    .map(|l| (l.url, *pos, modifiers.shift)),
                _ => None,
            };
            if let Event::PointerButton {
                pos, pressed: true, ..
            } = ev
                && hovered
                && outer.contains(*pos)
            {
                // A press in the pane drops the selection shown.
                selection = None;
            }
            // A release can be lost (focus leaves, the pointer goes): any new press, and those
            // events, end the wait for it, so it can never swallow a later click's release.
            if matches!(
                ev,
                Event::PointerButton { pressed: true, .. }
                    | Event::PointerGone
                    | Event::WindowFocused(false)
            ) {
                mouse.opened = false;
            }
            // A dragging selection whose release can no longer come ends with the window focus
            // (later button-less moves must not extend it or be kept from the program). Not on
            // PointerGone: a captured drag past the window edge reports it, and the release still
            // comes.
            if matches!(ev, Event::WindowFocused(false))
                && selection.as_ref().is_some_and(|s| s.dragging)
            {
                selection = None;
            }
            let link = match ev {
                Event::PointerButton {
                    pos,
                    button: PointerButton::Primary,
                    pressed: true,
                    modifiers,
                } if hovered => ctrl_link(&grid, screen.vt(), *pos, modifiers),
                _ => None,
            };
            let after_insert = std::mem::take(&mut inserted);
            // Order matters, first match wins: the Ctrl+link arm comes first, so a Ctrl+press on a
            // link is neither the program's nor a selection's; the selection arms (guarded on
            // `dragging`, or Shift while the program has the mouse) come before the
            // mouse-reporting arms, so a selection's moves and release never reach the program;
            // the keyboard arm is last, as the catch-all for events no arm above took.
            match ev {
                // Ctrl+press on a link opens it: not the program's, not a selection's.
                Event::PointerButton { .. } if link.is_some() => {
                    if let Some(l) = link {
                        let again = last_open
                            .as_ref()
                            .is_some_and(|(u, t)| *u == l.url && i.time - t <= double_click);
                        if !again {
                            last_open = Some((l.url.clone(), i.time));
                            open = Some(l.url);
                        }
                    }
                    mouse.opened = true;
                }
                Event::PointerButton {
                    button: PointerButton::Primary,
                    pressed: false,
                    ..
                } if mouse.opened => mouse.opened = false,
                Event::PointerButton { .. } if file.is_some() => {
                    let (path, at, shift) = file.unwrap();
                    if !last_open
                        .as_ref()
                        .is_some_and(|(p, t)| *p == path && i.time - t <= double_click)
                    {
                        last_open = Some((path.clone(), i.time));
                        if shift {
                            out.copy_path = Some((path, at));
                        } else {
                            out.open_file = Some(path);
                        }
                    }
                    mouse.opened = true;
                }
                Event::PointerMoved(_) if mouse.opened => {}
                // A left press on the grid starts a selection (with Shift while the program
                // has the mouse); its moves and release are the selection's, not the program's.
                Event::PointerButton {
                    pos,
                    button: PointerButton::Primary,
                    pressed: true,
                    modifiers,
                } if hovered && (!reporting || modifiers.shift) => {
                    selection = grid
                        .pos_at(*pos, false)
                        .map(|at| Selection::start(key, screen, at, modifiers.shift));
                }
                Event::PointerMoved(pos) if selection.as_ref().is_some_and(|s| s.dragging) => {
                    if let (Some(s), Some(at)) = (&mut selection, grid.pos_at(*pos, true)) {
                        s.head = at;
                    }
                }
                Event::PointerButton {
                    pos,
                    button: PointerButton::Primary,
                    pressed: false,
                    ..
                } if selection.as_ref().is_some_and(|s| s.dragging) => {
                    let (at, clicks) = (grid.pos_at(*pos, true), primary_clicks(&i.pointer));
                    let start = std::time::Instant::now();
                    copy = finish_selection(&mut selection, at, clicks, screen.vt())
                        .map(|text| (text, start));
                }
                Event::MouseWheel {
                    unit,
                    delta,
                    modifiers,
                    ..
                } if hovered && reporting && !modifiers.shift => {
                    let notches = match unit {
                        MouseWheelUnit::Line => delta.y,
                        MouseWheelUnit::Point => delta.y / cell.y,
                        MouseWheelUnit::Page => delta.y * LINES_PER_NOTCH,
                    };
                    mouse.wheel += notches;
                    let whole = mouse.wheel.trunc();
                    mouse.wheel -= whole;
                    if let Some(at) = hover_pos.and_then(|p| grid.cell_at(p, false)) {
                        let button = if whole > 0.0 {
                            MouseButton::WheelUp
                        } else {
                            MouseButton::WheelDown
                        };
                        for _ in 0..whole.abs() as u32 {
                            report(&mut out.input, MouseAction::Press(button), at, modifiers);
                        }
                    }
                }
                Event::MouseWheel { unit, delta, .. } if hovered => {
                    wheel += match unit {
                        MouseWheelUnit::Line => delta.y * LINES_PER_NOTCH,
                        MouseWheelUnit::Point => delta.y / cell.y,
                        MouseWheelUnit::Page => delta.y * pane.1.min(rows) as f32,
                    };
                }
                // Shift keeps a press for the pane, but the release of a press the program got
                // is always reported, or its button would stay down.
                Event::PointerButton {
                    pos,
                    button,
                    pressed,
                    modifiers,
                } if reporting && (!modifiers.shift || (!*pressed && mouse.held.is_some())) => {
                    let Some(b) = mouse_button(*button) else {
                        continue;
                    };
                    if *pressed {
                        // Only presses on the grid; a press elsewhere is not the session's.
                        if let Some(at) = grid.cell_at(*pos, false) {
                            report(&mut out.input, MouseAction::Press(b), at, modifiers);
                            mouse.held = Some(b);
                            mouse.last = Some(at);
                        }
                    } else if mouse.held == Some(b) {
                        // The release that ends a reported press, wherever it happens.
                        if let Some(at) = grid.cell_at(*pos, true) {
                            report(&mut out.input, MouseAction::Release(b), at, modifiers);
                        }
                        mouse.held = None;
                    }
                }
                Event::PointerMoved(pos) if reporting => {
                    let at = grid.cell_at(*pos, mouse.held.is_some());
                    if let Some(cell) = at
                        && at != mouse.last
                    {
                        let action = match mouse.held {
                            Some(b) => MouseAction::Drag(b),
                            None => MouseAction::Move,
                        };
                        let before = out.input.len();
                        report(&mut out.input, action, cell, &i.modifiers);
                        motion += out.input.len() - before;
                        mouse.last = at;
                    }
                }
                // Copies the selection again and keeps it; never the program's.
                Event::Key {
                    key: egui::Key::Insert,
                    pressed: true,
                    modifiers,
                    ..
                } if typing && modifiers.ctrl && !modifiers.shift && !modifiers.alt => {
                    inserted = true;
                    copy = selection
                        .as_ref()
                        .and_then(|s| s.text.clone())
                        .map(|text| (text, std::time::Instant::now()));
                }
                Event::Copy if after_insert => {}
                Event::Copy if typing && mods.mac_cmd => {
                    copy = selection
                        .as_ref()
                        .and_then(|s| s.text.clone())
                        .map(|text| (text, std::time::Instant::now()));
                }
                _ if typing && !offline => {
                    if let Some(bytes) = event_bytes(ev, mods, app_cursor, bracketed) {
                        out.input.extend(bytes);
                    }
                }
                _ => {}
            }
        }
    });
    if covered(ui.ctx()) {
        out.input.clear();
        mouse.held = None;
    } else if typing && !offline {
        // Sent as Ctrl+_ above: egui must not take it as Ctrl+minus too, and zoom out.
        ui.input_mut(|i| {
            i.consume_key(
                egui::Modifiers::CTRL | egui::Modifiers::SHIFT,
                egui::Key::Minus,
            )
        });
    }
    out.takes_size = out.input.len() > motion;
    if !reporting {
        mouse = MouseState::default();
    }
    ui.data_mut(|d| d.insert_temp(mouse_id, mouse));
    ui.data_mut(|d| d.insert_temp(opened_id, last_open));
    if let Some((text, start)) = copy {
        out.copied_selection = true;
        ui.ctx().copy_text(text);
        vilicus_helper::action_log::Action::measured(
            vilicus_protocol::ActionSource::Ui,
            "terminal.copy",
            start.elapsed(),
            "dispatched",
        );
        let now = ui.input(|i| i.time);
        ui.data_mut(|d| d.insert_temp(pane_id().with("copied"), now));
    }
    if let Some(url) = open {
        let _timing = vilicus_helper::action_log::Action::start(
            vilicus_protocol::ActionSource::Ui,
            "terminal.open_link",
        );
        ui.ctx().open_url(egui::OpenUrl::new_tab(url));
    }
    let scrolled_from = screen.scroll();
    scroll(ui, screen, wheel, !out.input.is_empty());
    // Input sent to the session drops the selection, as does the pane scrolling the view (the
    // wheel, or input returning to the live screen). Output arriving while scrolled back raises
    // vt100's offset too, but keeps the view on the same text: that keeps the selection.
    if !out.input.is_empty() || screen.scroll() != scrolled_from {
        selection = None;
    }
    ui.data_mut(|d| d.insert_temp(selection_id(), selection.clone()));

    // The grid; when the pane is shorter, the rows up to the content's end (where a prompt
    // is). The painter clips the right side.
    let vt = screen.vt();
    if screen.scroll() != scrolled_from {
        grid.rows = view_range(vt, rows, pane.1);
    }
    // Read by the tests' `at()` helper to find a cell's position as this frame drew it.
    ui.data_mut(|d| d.insert_temp(pane_id().with("grid"), grid.clone()));
    let range = grid.rows.clone();
    // CLI borders repeat the same box-drawing glyph hundreds of times in a redraw.
    // Reuse its layout within the frame while still positioning and colouring each cell.
    let mut symbols = std::collections::HashMap::new();
    // Include a partially visible cell and one extra column for glyph overhang.
    let visible_cols = ((painter.clip_rect().right() - grid.origin.x) / cell.x).ceil() as u16;
    let visible_cols = cols.min(visible_cols.saturating_add(1));
    out.timing.cols = cols;
    out.timing.rows = rows;
    out.timing.visible_cols = visible_cols;
    out.timing.visible_rows = range.len() as u16;
    let scan = Instant::now();
    out.timing.input_us = (scan - start).as_micros() as u64;
    let rows_id = pane_id().with("draw-rows");
    let mut draw_rows = ui
        .data_mut(|d| d.remove_temp::<DrawRows>(rows_id))
        .unwrap_or_default();
    out.timing.changed_rows = draw_rows.scan(screen, key, range.clone(), visible_cols);
    let paint = Instant::now();
    out.timing.scan_us = (paint - scan).as_micros() as u64;
    draw_rows.for_each_run(range.start, |run| {
        let pos = grid.top_left(run.row, run.col);
        let width = run.cells as f32 * cell.x;
        if run.style.bg != theme::TERM_BG {
            painter.rect_filled(
                Rect::from_min_size(pos, vec2(width, cell.y)),
                0.0,
                shade(run.style.bg),
            );
        }
        // An ASCII run can end in blank cells.
        let text = run.text.trim_end();
        if let Some(symbol @ '\u{2500}'..='\u{257f}') = text.chars().next()
            && text.len() == symbol.len_utf8()
        {
            let galley = symbols.entry(symbol).or_insert_with(|| {
                painter.layout_no_wrap(text.to_owned(), font.clone(), Color32::PLACEHOLDER)
            });
            painter.galley(pos, galley.clone(), shade(run.style.fg));
        } else if !text.is_empty() {
            painter.text(
                pos,
                Align2::LEFT_TOP,
                text,
                font.clone(),
                shade(run.style.fg),
            );
        }
        if run.style.underline {
            let y = pos.y + cell.y - 1.5;
            painter.line_segment(
                [pos2(pos.x, y), pos2(pos.x + width, y)],
                Stroke::new(1.0, shade(run.style.fg)),
            );
        }
    });
    out.timing.paint_us = paint.elapsed().as_micros() as u64;
    if let Some((row, col)) = cursor(vt)
        && range.contains(&row)
    {
        let rect = Rect::from_min_size(grid.top_left(row, col), cell);
        let accent = shade(theme::ACCENT);
        if focused && !offline {
            painter.rect_filled(rect, 1.0, accent.gamma_multiply(0.75));
        } else {
            painter.rect_stroke(rect, 1.0, Stroke::new(1.0, accent), StrokeKind::Inside);
        }
    }
    if let Some(s) = &selection {
        highlight(&painter, &grid, s, shade(theme::ACCENT));
    }
    let hover = Instant::now();
    let at = hover_pos.and_then(|p| grid.pos_at(p, false));
    if hovered && let Some(link) = at.and_then(|at| draw_rows.hovered_link(vt, at)) {
        underline_link(&painter, &grid, link, shade(theme::ACCENT));
        if ui.input(|i| link_modifier(&i.modifiers)) {
            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
        }
    } else if hovered
        && ui.input(|i| link_modifier(&i.modifiers))
        && let Some(link) = at.and_then(|at| {
            selected_file(selection.as_ref(), at)
                .or_else(|| draw_rows.hovered_file(vt, at).cloned())
        })
    {
        underline_link(&painter, &grid, &link, shade(theme::ACCENT));
        if file_action.is_ok() {
            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
        }
        let hint = match file_action {
            Ok(_) if ui.input(|i| i.modifiers.shift) => "Copy the full path".to_owned(),
            Ok(open) => format!("{open}\nWith Shift: copy the full path"),
            Err(why) => why.to_owned(),
        };
        resp.clone().on_hover_text(hint);
    }

    out.timing.hover_us = hover.elapsed().as_micros() as u64;
    ui.data_mut(|d| d.insert_temp(rows_id, draw_rows));
    // Overlays: "Fit to my window", "Copied", the scrollback position, the offline note.
    let mut corner = outer.right_top() + vec2(-12.0, 10.0);
    if (cols, rows) != pane && !offline {
        let size = vec2(140.0, 28.0);
        let rect = Rect::from_min_size(corner - vec2(size.x, 0.0), size);
        let button = egui::Button::new(
            RichText::new("Fit to my window")
                .size(13.0)
                .color(Color32::WHITE),
        )
        .fill(color(theme::ACCENT))
        .corner_radius(theme::CORNER_RADIUS);
        out.fit = ui
            .put(rect, button)
            .on_hover_text(format!(
                "Resize the session from {cols}×{rows} to {}×{}",
                pane.0, pane.1
            ))
            .clicked();
        corner.y += size.y + 8.0;
    }
    copied_note(ui, &painter, &mut corner);
    if screen.scroll() > 0 {
        painter.text(
            corner,
            Align2::RIGHT_TOP,
            format!("↑ {} lines", screen.scroll()),
            FontId::proportional(12.0),
            color(theme::TEXT_DIM),
        );
    }
    if offline {
        reconnecting(&painter, outer);
    }
    out
}

/// The screen rows the pane shows: all of them, or when the pane is shorter, the rows up to the
/// content's end (where a prompt is).
fn view_range(vt: &vt100::Screen, rows: u16, pane_rows: u16) -> Range<u16> {
    let anchor = if pane_rows < rows {
        let cursor_row = (vt.scrollback() == 0).then(|| vt.cursor_position().0);
        cursor_row.max(last_used_row(vt)).unwrap_or(0)
    } else {
        // Everything fits; no need to look.
        rows.saturating_sub(1)
    };
    visible_rows(rows, pane_rows, anchor)
}

/// Mouse-report state kept between frames: the button whose press was reported (so its drags
/// and release follow), the last reported cell (no repeats), and fractional wheel notches.
#[derive(Clone, Copy, Default)]
struct MouseState {
    held: Option<MouseButton>,
    last: Option<(u16, u16)>,
    wheel: f32,
    /// A Ctrl+click opened a link and its release has not come yet: the program hears nothing
    /// of the press, so not of the moves until the release either.
    opened: bool,
}

/// Text selected with the mouse, in cells of the screen as shown. One window's view state:
/// kept between frames in egui's temp data, never sent anywhere or persisted.
#[derive(Clone)]
struct Selection {
    /// The session it was made in.
    key: Id,
    /// That session's (cols, rows) then: a change drops the selection.
    size: (u16, u16),
    /// Where the drag started and where it is (or ended); either may come first.
    anchor: Pos,
    head: Pos,
    /// The left button is still down.
    dragging: bool,
    /// Shift was down at the start of the drag. Copy the rows as displayed.
    preserve_rows: bool,
    file_text: Option<String>,
    /// What was copied when the drag ended.
    text: Option<String>,
}

fn selected_file(selection: Option<&Selection>, at: Pos) -> Option<Link> {
    let s = selection?;
    let (start, end) = (s.anchor.min(s.head), s.anchor.max(s.head));
    if !(start..=end).contains(&at) {
        return None;
    }
    Some(Link {
        url: s.file_text.clone()?,
        start,
        end,
    })
}

impl Selection {
    /// A drag starting at `at` in session `key`, as `screen` shows it now.
    fn start(key: Id, screen: &Screen, at: Pos, preserve_rows: bool) -> Selection {
        Selection {
            key,
            size: screen.size(),
            anchor: at,
            head: at,
            dragging: true,
            preserve_rows,
            file_text: None,
            text: None,
        }
    }

    /// The pane shows another session, or the session's size changed: the cells no longer hold
    /// what was selected (or no longer exist).
    fn is_stale(&self, key: Id, screen: &Screen) -> bool {
        self.key != key || self.size != screen.size()
    }
}

/// Ends the drag of `selection` with the release over `at`, which completed `clicks` clicks
/// (see [`primary_clicks`]). A double click selects the word at the press, a triple click its
/// line; a single click, or a drag that stayed in one cell, selects nothing. Returns the text
/// to copy, if there is any.
fn finish_selection(
    selection: &mut Option<Selection>,
    at: Option<Pos>,
    clicks: u32,
    vt: &vt100::Screen,
) -> Option<String> {
    let s = selection.as_mut()?;
    s.dragging = false;
    if let Some(at) = at {
        s.head = at;
    }
    let bounds = match clicks {
        3 => Some(line_at(vt, s.anchor.row)),
        2 => word_at(vt, s.anchor),
        // egui's click: the pointer stayed within a few points, even across a cell border.
        1 => None,
        _ => (s.anchor != s.head).then_some((s.anchor, s.head)),
    };
    match bounds {
        Some((a, b)) => {
            (s.anchor, s.head) = (a, b);
            let logical = text_between(vt, a, b);
            let path = logical.trim();
            let path = ['"', '\'', '\x60']
                .into_iter()
                .find_map(|q| path.strip_prefix(q)?.strip_suffix(q))
                .unwrap_or(path);
            s.file_text =
                (!path.is_empty() && !path.chars().any(char::is_control)).then(|| path.to_owned());
            let text = if s.preserve_rows && clicks == 0 && a.row != b.row {
                displayed_rows_between(vt, a.min(b), a.max(b))
            } else {
                logical
            };
            #[cfg(windows)]
            let text = text.replace('\n', "\r\n");
            s.text = Some(text).filter(|text| !text.is_empty());
            s.text.clone()
        }
        None => {
            *selection = None;
            None
        }
    }
}

/// A selection spanning two or more displayed rows, including partial first and last rows.
fn displayed_rows_between(vt: &vt100::Screen, first: Pos, last: Pos) -> String {
    let cols = vt.size().1.get();
    let first_row = vt.contents_between(first.row, first.col, first.row, cols);
    let mut text = first_row.trim_end_matches(' ').to_owned();
    for row in vt
        .rows(0, cols)
        .take(usize::from(last.row))
        .skip(usize::from(first.row) + 1)
    {
        text.push('\n');
        text.push_str(row.trim_end_matches(' '));
    }
    text.push('\n');
    let last_row = vt.contents_between(last.row, 0, last.row, last.col + 1);
    text.push_str(last_row.trim_end_matches(' '));
    text
}

/// The clicks the primary button's release completed this frame: 1, 2 (double) or 3
/// (triple); 0 when it ended no click (the pointer moved too far, or was held too long).
fn primary_clicks(pointer: &egui::PointerState) -> u32 {
    let b = PointerButton::Primary;
    if pointer.button_triple_clicked(b) {
        3
    } else if pointer.button_double_clicked(b) {
        2
    } else if pointer.button_clicked(b) {
        1
    } else {
        0
    }
}

/// Shades the selected cells of the rows shown.
fn highlight(painter: &egui::Painter, grid: &Grid, s: &Selection, accent: Color32) {
    let (start, end) = (s.anchor.min(s.head), s.anchor.max(s.head));
    let fill = accent.gamma_multiply(0.35);
    let rows = start.row.max(grid.rows.start)..end.row.saturating_add(1).min(grid.rows.end);
    for row in rows {
        let first = if row == start.row { start.col } else { 0 };
        let last = if row == end.row {
            end.col
        } else {
            grid.cols.saturating_sub(1)
        };
        let cells = (last as f32 + 1.0 - first as f32).max(0.0);
        let rect = Rect::from_min_size(
            grid.top_left(row, first),
            vec2(cells * grid.cell.x, grid.cell.y),
        );
        painter.rect_filled(rect, 0.0, fill);
    }
}

/// How long the "Copied" note shows, in seconds.
const COPIED_NOTE: f64 = 1.5;

/// Draws "Copied" at `corner` (and moves it down past the note) for a moment after a copy,
/// and has egui draw again when the note is due to go.
fn copied_note(ui: &egui::Ui, painter: &egui::Painter, corner: &mut Pos2) {
    let Some(copied_at) = ui.data(|d| d.get_temp::<f64>(pane_id().with("copied"))) else {
        return;
    };
    let left = COPIED_NOTE - (ui.input(|i| i.time) - copied_at);
    if !(0.0..=COPIED_NOTE).contains(&left) {
        return;
    }
    painter.text(
        *corner,
        Align2::RIGHT_TOP,
        "Copied",
        FontId::proportional(12.0),
        color(theme::TEXT_DIM),
    );
    corner.y += 18.0;
    ui.ctx()
        .request_repaint_after(Duration::from_secs_f64(left));
}

fn mouse_button(button: PointerButton) -> Option<MouseButton> {
    match button {
        PointerButton::Primary => Some(MouseButton::Left),
        PointerButton::Middle => Some(MouseButton::Middle),
        PointerButton::Secondary => Some(MouseButton::Right),
        _ => None,
    }
}

/// Where the grid is drawn, to turn pointer positions into screen cells.
#[derive(Clone)]
struct Grid {
    origin: Pos2,
    cell: Vec2,
    /// The screen rows shown, top to bottom.
    rows: Range<u16>,
    cols: u16,
}

impl Grid {
    /// The top-left corner of shown screen cell (`row`, `col`).
    fn top_left(&self, row: u16, col: u16) -> Pos2 {
        pos2(
            self.origin.x + col as f32 * self.cell.x,
            self.origin.y + (row as f32 - self.rows.start as f32) * self.cell.y,
        )
    }

    /// The centre of shown screen cell (`row`, `col`), where tests aim the pointer.
    #[cfg(test)]
    fn center(&self, row: u16, col: u16) -> Pos2 {
        self.top_left(row, col) + self.cell / 2.0
    }

    /// The screen cell under `pos`, as [`Grid::cell_at`] finds it.
    fn pos_at(&self, pos: Pos2, clamp: bool) -> Option<Pos> {
        self.cell_at(pos, clamp).map(|(col, row)| Pos { row, col })
    }

    /// The (col, row) of the screen cell under `pos`. Outside the grid: `None`, or with
    /// `clamp` the nearest cell (for the drags and release of a press made on the grid).
    fn cell_at(&self, pos: Pos2, clamp: bool) -> Option<(u16, u16)> {
        if self.cols == 0 || self.rows.is_empty() {
            return None;
        }
        let col = ((pos.x - self.origin.x) / self.cell.x).floor();
        let row = ((pos.y - self.origin.y) / self.cell.y).floor();
        let shown = (self.rows.end - self.rows.start) as f32;
        let inside = (0.0..self.cols as f32).contains(&col) && (0.0..shown).contains(&row);
        if !inside && !clamp {
            return None;
        }
        let col = col.clamp(0.0, self.cols as f32 - 1.0) as u16;
        let row = row.clamp(0.0, shown - 1.0) as u16;
        Some((col, self.rows.start + row))
    }
}

fn link_modifier(modifiers: &egui::Modifiers) -> bool {
    modifiers.ctrl || modifiers.command
}

/// The link under `pos` when `modifiers` hold Ctrl (or Command on macOS): what a click opens.
fn ctrl_link(
    grid: &Grid,
    vt: &vt100::Screen,
    pos: Pos2,
    modifiers: &egui::Modifiers,
) -> Option<Link> {
    if !link_modifier(modifiers) {
        return None;
    }
    link_at(vt, grid.pos_at(pos, false)?)
}

/// Underlines the cells of `link`, 1 px per row, for the rows shown.
fn underline_link(painter: &egui::Painter, grid: &Grid, link: &Link, color: Color32) {
    let last = grid.rows.end.saturating_sub(1);
    for row in link.start.row.max(grid.rows.start)..=link.end.row.min(last) {
        let from = if row == link.start.row {
            link.start.col
        } else {
            0
        };
        let to = if row == link.end.row {
            link.end.col + 1
        } else {
            grid.cols
        };
        let (a, b) = (grid.top_left(row, from), grid.top_left(row, to));
        let y = a.y + grid.cell.y - 1.0;
        painter.line_segment([pos2(a.x, y), pos2(b.x, y)], Stroke::new(1.0, color));
    }
}

/// The grid (cols, rows) a pane drawn in `area` would have, as [`show`] computes it.
pub fn grid(ui: &egui::Ui, area: Rect) -> (u16, u16) {
    pane_grid(
        area.shrink(theme::TERM_PADDING).shrink(GRID_MARGIN),
        cell_size(ui),
    )
}

fn cell_size(ui: &egui::Ui) -> Vec2 {
    let font = FontId::monospace(theme::TERM_FONT_SIZE);
    ui.ctx()
        .fonts_mut(|f| vec2(f.glyph_width(&font, 'M'), f.row_height(&font)))
}

/// Moves the scrollback by `wheel` lines (positive: back in history); any input returns to
/// the live screen. The fractional position (trackpads) is kept in egui's memory.
fn scroll(ui: &egui::Ui, screen: &mut Screen, wheel: f32, typed: bool) {
    let id = pane_id().with("scroll");
    if typed {
        screen.set_scroll(0);
        ui.data_mut(|d| d.insert_temp(id, 0.0_f32));
        return;
    }
    if wheel == 0.0 {
        return;
    }
    let mut pos = ui.data(|d| d.get_temp::<f32>(id)).unwrap_or(0.0);
    // The screen may have moved meanwhile (another session, a new snapshot, input).
    if pos.floor() as usize != screen.scroll() {
        pos = screen.scroll() as f32;
    }
    pos = (pos + wheel).max(0.0);
    let actual = screen.set_scroll(pos as usize);
    if actual < pos as usize {
        // Clamped to the history there is.
        pos = actual as f32;
    }
    ui.data_mut(|d| d.insert_temp(id, pos));
}

/// The colour as drawn: halved while the machine is offline.
fn shaded(rgb: Rgb, offline: bool) -> Color32 {
    if offline {
        Color32::from_rgb(rgb[0] / 2, rgb[1] / 2, rgb[2] / 2)
    } else {
        color(rgb)
    }
}

fn reconnecting(painter: &egui::Painter, pane: Rect) {
    let galley = painter.layout_no_wrap(
        "reconnecting…".to_owned(),
        FontId::proportional(14.0),
        color(theme::TEXT),
    );
    let padding = vec2(16.0, 8.0);
    let rect = Rect::from_center_size(pane.center(), galley.size() + 2.0 * padding);
    painter.rect_filled(rect, theme::CORNER_RADIUS, color(theme::ITEM_SELECTED));
    painter.galley(rect.min + padding, galley, color(theme::TEXT));
}

/// Bytes for a key press that egui doesn't deliver as text: special keys and Ctrl+letter.
/// Ctrl+C/V/X arrive as `Event::Copy/Paste/Cut` instead; AltGr arrives as Ctrl+Alt and its
/// character comes as text.
pub fn key_bytes(key: egui::Key, m: egui::Modifiers, app_cursor: bool) -> Option<Vec<u8>> {
    use egui::Key as K;
    if m.mac_cmd {
        return None;
    }
    let named = match key {
        K::Enter => Key::Enter,
        K::Tab => Key::Tab,
        K::Backspace => Key::Backspace,
        K::Escape => Key::Escape,
        K::ArrowUp => Key::Up,
        K::ArrowDown => Key::Down,
        K::ArrowLeft => Key::Left,
        K::ArrowRight => Key::Right,
        K::Home => Key::Home,
        K::End => Key::End,
        K::PageUp => Key::PageUp,
        K::PageDown => Key::PageDown,
        K::Insert => Key::Insert,
        K::Delete => Key::Delete,
        K::F1 => Key::F(1),
        K::F2 => Key::F(2),
        K::F3 => Key::F(3),
        K::F4 => Key::F(4),
        K::F5 => Key::F(5),
        K::F6 => Key::F(6),
        K::F7 => Key::F(7),
        K::F8 => Key::F(8),
        K::F9 => Key::F(9),
        K::F10 => Key::F(10),
        K::F11 => Key::F(11),
        K::F12 => Key::F(12),
        _ if !m.ctrl || m.alt => return None,
        K::Space => return Some(vec![0]),
        K::C | K::V | K::X if !cfg!(target_os = "macos") || m.command => return None,
        // egui has no key for `_` and `^`: it names the key they are on (of a US keyboard).
        K::Minus if m.shift => return encode_ctrl('_').map(|b| vec![b]),
        K::Num6 if m.shift => return encode_ctrl('^').map(|b| vec![b]),
        _ => {
            let mut chars = key.symbol_or_name().chars();
            return match (chars.next(), chars.next()) {
                (Some(c), None) => encode_ctrl(c).map(|b| vec![b]),
                _ => None,
            };
        }
    };
    let mods = Mods {
        shift: m.shift,
        ctrl: m.ctrl,
        alt: m.alt,
    };
    Some(encode_key(named, mods, app_cursor))
}

/// Bytes an input event sends to the session: text as UTF-8 (after ESC with Alt in `mods`, the
/// keys held; Ctrl+Alt is AltGr), paste (bracketed if the program asked for it), Ctrl+C as
/// interrupt, Ctrl+X as 0x18, key presses via [`key_bytes`].
pub fn event_bytes(
    ev: &Event,
    mods: egui::Modifiers,
    app_cursor: bool,
    bracketed: bool,
) -> Option<Vec<u8>> {
    match ev {
        Event::Text(text) if mods.alt && !mods.ctrl => Some(format!("\x1b{text}").into_bytes()),
        Event::Text(text) => Some(text.as_bytes().to_vec()),
        Event::Paste(text) => Some(encode_paste(text, bracketed)),
        Event::Copy | Event::Cut if mods.mac_cmd => None,
        Event::Copy => Some(vec![0x03]),
        // Shift+Delete on Windows; Ctrl+X comes without Shift.
        Event::Cut if mods.shift => key_bytes(egui::Key::Delete, mods, app_cursor),
        Event::Cut => Some(vec![0x18]),
        Event::Key {
            key,
            pressed: true,
            modifiers,
            ..
        } => key_bytes(*key, *modifiers, app_cursor),
        _ => None,
    }
}

/// The screen rows to draw in a pane `pane_rows` high. When the pane is shorter, they end at
/// `anchor_row` (the content's last row or the cursor's, where a prompt is), or start at the
/// top when everything up to it fits; a taller pane gets all rows.
pub fn visible_rows(screen_rows: u16, pane_rows: u16, anchor_row: u16) -> std::ops::Range<u16> {
    let end = anchor_row.saturating_add(1).min(screen_rows);
    let start = end.saturating_sub(pane_rows);
    start..start.saturating_add(pane_rows).min(screen_rows)
}

/// The lowest row of the view with something on it: text, or a background other than the
/// default (a coloured bar, an inverse block).
fn last_used_row(vt: &vt100::Screen) -> Option<u16> {
    let (rows, cols) = vt.size();
    (0..rows.get()).rev().find(|&row| {
        (0..cols.get()).any(|col| {
            vt.cell(row, col).is_some_and(|c| {
                !c.contents().trim().is_empty()
                    || c.bgcolor() != vt100::Color::Default
                    || c.inverse()
            })
        })
    })
}

/// The grid (cols, rows) of whole `cell`s that fits in `pane`; at least 20×5.
pub fn pane_grid(pane: Rect, cell: Vec2) -> (u16, u16) {
    // Float-to-int casts saturate, and NaN becomes 0.
    let fit = |len: f32, cell: f32, min: u16| ((len / cell.max(1.0)).floor() as u16).max(min);
    (fit(pane.width(), cell.x, 20), fit(pane.height(), cell.y, 5))
}

#[cfg(test)]
mod tests {
    mod perf;

    use eframe::egui::{Modifiers, Pos2, vec2};

    use super::*;

    fn key(key: egui::Key, modifiers: Modifiers, pressed: bool) -> Event {
        Event::Key {
            key,
            physical_key: None,
            pressed,
            repeat: false,
            modifiers,
        }
    }

    #[test]
    fn text_event_passes_utf8_through() {
        assert_eq!(
            event_bytes(&Event::Text("✻é🙂".into()), Modifiers::NONE, false, false),
            Some("✻é🙂".as_bytes().to_vec())
        );
    }

    #[test]
    fn copy_is_interrupt() {
        assert_eq!(
            event_bytes(&Event::Copy, Modifiers::NONE, false, false),
            Some(vec![3])
        );
    }

    #[test]
    fn cut_paste_and_keys() {
        assert_eq!(
            event_bytes(&Event::Cut, Modifiers::NONE, false, false),
            Some(vec![0x18])
        );
        assert_eq!(
            event_bytes(&Event::Paste("a\nb".into()), Modifiers::NONE, false, true),
            Some(b"\x1b[200~a\rb\x1b[201~".to_vec())
        );
        assert_eq!(
            event_bytes(
                &key(egui::Key::ArrowUp, Modifiers::NONE, true),
                Modifiers::NONE,
                true,
                false
            ),
            Some(b"\x1bOA".to_vec())
        );
        assert_eq!(
            event_bytes(
                &key(egui::Key::Enter, Modifiers::NONE, false),
                Modifiers::NONE,
                false,
                false
            ),
            None
        );
        assert_eq!(
            event_bytes(&Event::PointerGone, Modifiers::NONE, false, false),
            None
        );
    }

    #[cfg(not(target_os = "macos"))]
    #[test]
    fn ctrl_v_is_not_a_control_byte() {
        assert_eq!(key_bytes(egui::Key::V, Modifiers::CTRL, false), None);
    }

    #[test]
    fn ctrl_letters_and_special_keys() {
        assert_eq!(
            key_bytes(egui::Key::D, Modifiers::CTRL, false),
            Some(vec![4])
        );
        #[cfg(not(target_os = "macos"))]
        {
            assert_eq!(key_bytes(egui::Key::C, Modifiers::CTRL, false), None);
            assert_eq!(key_bytes(egui::Key::X, Modifiers::CTRL, false), None);
        }
        #[cfg(target_os = "macos")]
        {
            assert_eq!(
                key_bytes(egui::Key::C, Modifiers::CTRL, false),
                Some(vec![3])
            );
            assert_eq!(
                key_bytes(egui::Key::V, Modifiers::CTRL, false),
                Some(vec![0x16])
            );
            assert_eq!(
                key_bytes(egui::Key::X, Modifiers::CTRL, false),
                Some(vec![0x18])
            );
            let cmd = Modifiers {
                mac_cmd: true,
                command: true,
                ..Default::default()
            };
            assert_eq!(key_bytes(egui::Key::C, cmd, false), None);
            assert_eq!(key_bytes(egui::Key::Backspace, cmd, false), None);
            assert_eq!(event_bytes(&Event::Copy, cmd, false, false), None);
            assert_eq!(event_bytes(&Event::Cut, cmd, false, false), None);
        }
        assert_eq!(
            key_bytes(egui::Key::Space, Modifiers::CTRL, false),
            Some(vec![0])
        );
        assert_eq!(
            key_bytes(egui::Key::OpenBracket, Modifiers::CTRL, false),
            Some(vec![0x1b])
        );
        assert_eq!(key_bytes(egui::Key::A, Modifiers::NONE, false), None);
        assert_eq!(
            key_bytes(egui::Key::Tab, Modifiers::SHIFT, false),
            Some(b"\x1b[Z".to_vec())
        );
        assert_eq!(
            key_bytes(egui::Key::Enter, Modifiers::SHIFT, false),
            Some(b"\x1b\r".to_vec())
        );
        assert_eq!(
            key_bytes(egui::Key::Escape, Modifiers::NONE, false),
            Some(vec![0x1b])
        );
    }

    #[test]
    fn alt_sends_escape_before_the_character_once() {
        let ctx = egui::Context::default();
        let mut screen = Screen::new(80, 24, 0);
        let text = |t: &str| Event::Text(t.into());
        let mods = |m| Event::ModifiersChanged(m);
        pane_frame(&ctx, &mut screen, vec![]);
        // egui-winit reports the key and then, unless Ctrl is down, its text.
        let alt_b = || vec![key(egui::Key::B, Modifiers::ALT, true), text("b")];
        let mut pressed = vec![mods(Modifiers::ALT)];
        pressed.extend(alt_b());
        assert_eq!(pane_frame(&ctx, &mut screen, pressed), b"\x1bb");
        // Held into the next frames; a character without a key of its own is text only.
        assert_eq!(pane_frame(&ctx, &mut screen, alt_b()), b"\x1bb");
        let last = vec![text("é"), mods(Modifiers::NONE), text("é")];
        assert_eq!(
            pane_frame(&ctx, &mut screen, last),
            "\x1béé".as_bytes().to_vec()
        );
        assert_eq!(pane_frame(&ctx, &mut screen, vec![text("b")]), b"b");
        // AltGr is no Alt to winit on some layouts, and Ctrl+Alt on others: the character stays.
        let altgr = Modifiers::CTRL | Modifiers::ALT;
        let at = vec![mods(altgr), key(egui::Key::Q, altgr, true), text("@")];
        assert_eq!(pane_frame(&ctx, &mut screen, at), b"@");
    }

    #[test]
    fn ctrl_punctuation_sends_its_control_byte_and_does_not_zoom() {
        let ctx = egui::Context::default();
        let mut screen = Screen::new(80, 24, 0);
        let ctrl = Modifiers::CTRL | Modifiers::COMMAND;
        let shifted = ctrl | Modifiers::SHIFT;
        pane_frame(&ctx, &mut screen, vec![]);
        // `_` and `^` have no egui key: egui-winit names the key they are on.
        for (k, m, byte) in [
            (egui::Key::Slash, ctrl, 0x1f),
            (egui::Key::Minus, shifted, 0x1f),
            (egui::Key::Num6, shifted, 0x1e),
        ] {
            let got = pane_frame(&ctx, &mut screen, vec![key(k, m, true)]);
            assert_eq!(got, [byte], "{k:?}");
        }
        pane_frame(&ctx, &mut screen, vec![]);
        assert_eq!(ctx.zoom_factor(), 1.0);
        // Ctrl+minus still zooms.
        let minus = vec![key(egui::Key::Minus, ctrl, true)];
        assert!(pane_frame(&ctx, &mut screen, minus).is_empty());
        pane_frame(&ctx, &mut screen, vec![]);
        assert!(ctx.zoom_factor() < 1.0);
    }

    #[test]
    fn ctrl_insert_copies_the_selection_and_never_interrupts() {
        let ctx = egui::Context::default();
        let mut screen = Screen::new(80, 24, 0);
        screen.process(b"hello world");
        let ctrl = Modifiers::CTRL | Modifiers::COMMAND;
        let insert = || key(egui::Key::Insert, ctrl, true);
        let run = |screen: &mut Screen, events| {
            let raw = egui::RawInput {
                events,
                ..Default::default()
            };
            let (input, full) = run_pane(&ctx, Id::unique("test"), screen, raw);
            let copied: String = copies(&full.platform_output.commands).concat();
            (input, copied)
        };
        run(&mut screen, vec![]);
        // Nothing selected: nothing copied, and no interrupt either.
        let none = (vec![], String::new());
        assert_eq!(run(&mut screen, vec![insert(), Event::Copy]), none);
        run(&mut screen, drag(&ctx, (0, 0), (0, 4), Modifiers::NONE));
        // Windows reports the key as a copy (see `mark_insert_copies`), Linux as the key.
        for events in [vec![insert(), Event::Copy], vec![insert()]] {
            assert_eq!(run(&mut screen, events), (vec![], "hello".to_owned()));
            assert!(selection(&ctx).is_some(), "the selection stays");
        }
        // Ctrl+C is still the program's.
        assert_eq!(
            run(&mut screen, vec![Event::Copy]),
            (vec![3], String::new())
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_cmd_c_copies_selection_and_cmd_click_opens_links_while_ctrl_c_interrupts() {
        let ctx = egui::Context::default();
        let mut screen = Screen::new(80, 24, 0);
        screen.process(b"hello https://example.com");
        let cmd = Modifiers {
            mac_cmd: true,
            command: true,
            ..Default::default()
        };
        let run = |screen: &mut Screen, events| {
            let raw = egui::RawInput {
                events,
                ..Default::default()
            };
            let (input, full) = run_pane(&ctx, Id::unique("mac-test"), screen, raw);
            let copied: String = copies(&full.platform_output.commands).concat();
            let opened: Vec<String> = full
                .platform_output
                .commands
                .iter()
                .filter_map(|c| match c {
                    egui::OutputCommand::OpenUrl(o) => Some(o.url.clone()),
                    _ => None,
                })
                .collect();
            (input, copied, opened)
        };
        run(&mut screen, vec![]);
        run(&mut screen, drag(&ctx, (0, 0), (0, 4), Modifiers::NONE));
        assert_eq!(
            run(&mut screen, vec![Event::ModifiersChanged(cmd), Event::Copy]),
            (vec![], "hello".to_owned(), vec![])
        );
        assert!(selection(&ctx).is_some(), "Cmd+C keeps the selection");

        let link_pos = at(&ctx, 0, 8);
        let (_, _, opened) = run(
            &mut screen,
            vec![
                Event::PointerMoved(link_pos),
                button(link_pos, true, cmd),
                button(link_pos, false, cmd),
            ],
        );
        assert_eq!(opened, ["https://example.com"]);

        assert_eq!(
            run(
                &mut screen,
                vec![
                    Event::ModifiersChanged(Modifiers::CTRL),
                    key(egui::Key::C, Modifiers::CTRL, true),
                ]
            )
            .0,
            vec![3]
        );
    }

    #[test]
    fn a_copy_by_insert_is_told_from_ctrl_c() {
        let ctrl = Modifiers::CTRL | Modifiers::COMMAND;
        let insert = key(egui::Key::Insert, ctrl, true);
        let up = |k| key(k, ctrl, false);
        let marked = |mut events: Vec<Event>, down| {
            mark_insert_copies(&mut events, down);
            events
        };
        let copy = || vec![Event::Copy];
        assert_eq!(marked(copy(), false), copy());
        assert_eq!(marked(copy(), true), [insert.clone(), Event::Copy]);
        // Released within the same frame: the release says which key it was.
        let c = vec![Event::Copy, up(egui::Key::C)];
        assert_eq!(marked(c.clone(), true), c);
        let quick = vec![Event::Copy, up(egui::Key::Insert), Event::Copy];
        assert_eq!(
            marked(quick, false),
            [insert, Event::Copy, up(egui::Key::Insert), Event::Copy]
        );
    }

    #[test]
    fn shift_delete_is_the_key_not_a_cut() {
        let ctx = egui::Context::default();
        let mut screen = Screen::new(80, 24, 0);
        pane_frame(&ctx, &mut screen, vec![]);
        // egui-winit on Windows: Shift+Delete is a cut, as Ctrl+X is.
        let events = vec![Event::ModifiersChanged(Modifiers::SHIFT), Event::Cut];
        assert_eq!(pane_frame(&ctx, &mut screen, events), b"\x1b[3;2~");
        let ctrl = Event::ModifiersChanged(Modifiers::CTRL | Modifiers::COMMAND);
        assert_eq!(
            pane_frame(&ctx, &mut screen, vec![ctrl, Event::Cut]),
            [0x18]
        );
    }

    #[test]
    fn altgr_stays_text() {
        assert_eq!(
            key_bytes(
                egui::Key::Q,
                Modifiers {
                    ctrl: true,
                    alt: true,
                    ..Default::default()
                },
                false
            ),
            None
        );
    }

    #[test]
    fn visible_rows_keeps_bottom() {
        assert_eq!(visible_rows(40, 30, 39), 10..40);
        assert_eq!(visible_rows(20, 30, 19), 0..20);
        assert_eq!(visible_rows(30, 30, 29), 0..30);
    }

    #[test]
    fn visible_rows_end_at_the_content() {
        // Content ends at row 5 of 40: all of it fits, from the top.
        assert_eq!(visible_rows(40, 30, 5), 0..30);
        assert_eq!(visible_rows(40, 30, 35), 6..36);
        assert_eq!(visible_rows(40, 30, 29), 0..30);
        assert_eq!(visible_rows(40, 30, 30), 1..31);
        // An anchor past the screen is clamped to it.
        assert_eq!(visible_rows(40, 30, 99), 10..40);
        // A taller pane shows everything wherever the content ends.
        assert_eq!(visible_rows(20, 30, 3), 0..20);
    }

    #[test]
    fn last_used_row_finds_text_and_colour() {
        let mut s = Screen::new(20, 10, 0);
        assert_eq!(last_used_row(s.vt()), None);
        s.process(b"a\r\n\r\nb   \r\n   ");
        assert_eq!(last_used_row(s.vt()), Some(2));
        // A coloured background counts even without text.
        s.process(b"\x1b[6;1H\x1b[44m  \x1b[m");
        assert_eq!(last_used_row(s.vt()), Some(5));
    }

    /// One frame: a single-line text field drawn before the pane (as the sidebar's form is),
    /// then the pane on `screen`. Returns what the pane collected for the session.
    fn frame(
        ctx: &egui::Context,
        field: &mut String,
        screen: &mut Screen,
        focus_field: bool,
        events: Vec<Event>,
    ) -> Vec<u8> {
        let raw = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(1000.0, 700.0))),
            events,
            ..Default::default()
        };
        let mut input = Vec::new();
        // egui may run more than one pass; only the first one gets the events.
        ctx.run_ui(raw, |ui| {
            let r = ui.add(egui::TextEdit::singleline(field));
            if focus_field {
                r.request_focus();
            }
            input.extend(show(ui, Id::unique("test"), Some(screen), false, Ok("Open")).input);
        })
        .drop_without_applying_deltas();
        input
    }

    fn press(k: egui::Key) -> Event {
        key(k, Modifiers::NONE, true)
    }

    #[test]
    fn the_key_that_leaves_a_text_field_is_not_typed_into_the_session() {
        for k in [egui::Key::Enter, egui::Key::Escape] {
            let ctx = egui::Context::default();
            let (mut field, mut screen) = (String::new(), Screen::new(80, 24, 0));
            assert!(frame(&ctx, &mut field, &mut screen, true, vec![]).is_empty());
            let typed = frame(
                &ctx,
                &mut field,
                &mut screen,
                false,
                vec![Event::Text("abc".into())],
            );
            assert!(typed.is_empty());
            assert_eq!(field, "abc", "the field had the keyboard");
            let left = frame(&ctx, &mut field, &mut screen, false, vec![press(k)]);
            assert!(left.is_empty(), "{k:?} reached the session: {left:?}");
            // From the next frame on the pane has the keyboard.
            let next = frame(
                &ctx,
                &mut field,
                &mut screen,
                false,
                vec![press(egui::Key::Enter)],
            );
            assert_eq!(next, b"\r");
        }
    }

    #[test]
    fn pressing_the_pane_takes_focus_before_the_pointer_is_released() {
        let ctx = egui::Context::default();
        let (mut field, mut screen) = (String::new(), Screen::new(80, 24, 0));
        frame(&ctx, &mut field, &mut screen, true, vec![]);
        let pos = pos2(100.0, 100.0);
        frame(
            &ctx,
            &mut field,
            &mut screen,
            false,
            vec![Event::PointerMoved(pos), button(pos, true, Modifiers::NONE)],
        );
        let typed = frame(
            &ctx,
            &mut field,
            &mut screen,
            false,
            vec![Event::Text("x".into())],
        );
        assert_eq!(typed, b"x");
        assert!(field.is_empty());
    }

    #[test]
    fn keys_reach_the_session_while_the_pane_has_focus() {
        let ctx = egui::Context::default();
        let (mut field, mut screen) = (String::new(), Screen::new(80, 24, 0));
        // Nothing has the keyboard: the pane takes it.
        assert!(frame(&ctx, &mut field, &mut screen, false, vec![]).is_empty());
        let enter = frame(
            &ctx,
            &mut field,
            &mut screen,
            false,
            vec![press(egui::Key::Enter)],
        );
        assert_eq!(enter, b"\r");
        let esc = frame(
            &ctx,
            &mut field,
            &mut screen,
            false,
            vec![press(egui::Key::Escape)],
        );
        assert_eq!(esc, b"\x1b");
        let text = frame(
            &ctx,
            &mut field,
            &mut screen,
            false,
            vec![Event::Text("x".into())],
        );
        assert_eq!(text, b"x");
        assert!(field.is_empty());
    }

    #[test]
    fn pane_grid_has_minimum() {
        assert_eq!(
            pane_grid(
                Rect::from_min_size(Pos2::ZERO, vec2(10.0, 10.0)),
                vec2(8.0, 16.0)
            ),
            (20, 5)
        );
    }

    #[test]
    fn pane_grid_counts_whole_cells() {
        assert_eq!(
            pane_grid(
                Rect::from_min_size(Pos2::new(5.0, 7.0), vec2(810.0, 495.0)),
                vec2(8.0, 16.0)
            ),
            (101, 30)
        );
    }

    #[test]
    fn pointer_positions_map_to_shown_cells() {
        // Rows 5..15 of the screen are shown (a shorter pane), 80 columns.
        let grid = Grid {
            origin: Pos2::new(10.0, 10.0),
            cell: vec2(8.0, 16.0),
            rows: 5..15,
            cols: 80,
        };
        // Inside: column 3, the 3rd shown row = screen row 7.
        assert_eq!(
            grid.cell_at(Pos2::new(10.0 + 8.0 * 3.5, 10.0 + 16.0 * 2.5), false),
            Some((3, 7))
        );
        // Outside the grid: nothing, unless clamped to the nearest cell.
        assert_eq!(grid.cell_at(Pos2::new(2.0, 2.0), false), None);
        assert_eq!(grid.cell_at(Pos2::new(2.0, 2.0), true), Some((0, 5)));
        assert_eq!(
            grid.cell_at(Pos2::new(5000.0, 5000.0), true),
            Some((79, 14))
        );
        assert_eq!(
            grid.cell_at(Pos2::new(10.0 + 8.0 * 80.0, 20.0), false),
            None
        );
    }

    /// One frame of just the pane showing session `key` on `screen`: what the pane collected
    /// and the frame's output (its texture changes dropped).
    fn run_pane(
        ctx: &egui::Context,
        key: Id,
        screen: &mut Screen,
        mut raw: egui::RawInput,
    ) -> (Vec<u8>, egui::FullOutput) {
        before_frame(ctx);
        raw.screen_rect = Some(Rect::from_min_size(Pos2::ZERO, vec2(1000.0, 700.0)));
        let mut input = Vec::new();
        // egui may run more than one pass; only the first one gets the events.
        let mut full = ctx.run_ui(raw, |ui| {
            input.extend(show(ui, key, Some(screen), false, Ok("Open")).input);
        });
        full.textures_delta.clear();
        (input, full)
    }

    /// One frame of just the pane on `screen` with `events`; what it collected.
    fn pane_frame(ctx: &egui::Context, screen: &mut Screen, events: Vec<Event>) -> Vec<u8> {
        let raw = egui::RawInput {
            events,
            ..Default::default()
        };
        run_pane(ctx, Id::unique("test"), screen, raw).0
    }

    /// One frame of a window with a button that opens a menu, and a dialog while `dialog`, beside
    /// the pane; what the pane collected.
    fn overlay_frame(
        ctx: &egui::Context,
        screen: &mut Screen,
        dialog: &mut bool,
        events: Vec<Event>,
    ) -> Vec<u8> {
        let raw = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(1000.0, 700.0))),
            events,
            ..Default::default()
        };
        let mut input = Vec::new();
        before_frame(ctx);
        ctx.run_ui(raw, |ui| {
            egui::Panel::left("side").show(ui, |ui| {
                let more = ui.place(
                    Rect::from_min_size(pos2(5.0, 5.0), vec2(40.0, 20.0)),
                    egui::Button::new("⋯"),
                );
                egui::Popup::menu(&more).show(|ui| ui.button("Edit"));
                if *dialog {
                    let modal = egui::Modal::new(Id::unique("dialog"))
                        .show(ui.ctx(), |ui| ui.button("Reset"));
                    *dialog = !modal.should_close();
                }
            });
            egui::CentralPanel::default().show(ui, |ui| {
                let key = Id::unique("test");
                input.extend(show(ui, key, Some(&mut *screen), false, Ok("Open")).input);
            });
        })
        .drop_without_applying_deltas();
        input
    }

    #[test]
    fn nothing_reaches_the_session_while_a_menu_or_dialog_is_open() {
        let press = |k| key(k, Modifiers::NONE, true);
        for menu in [true, false] {
            let ctx = egui::Context::default();
            let mut screen = Screen::new(80, 24, 0);
            // The program has the mouse too.
            screen.process(b"\x1b[?1003h\x1b[?1006h");
            let mut dialog = false;
            let mut run =
                |dialog: &mut bool, events| overlay_frame(&ctx, &mut screen, dialog, events);
            run(&mut dialog, vec![]);
            run(&mut dialog, vec![]);
            assert_eq!(run(&mut dialog, vec![Event::Text("x".into())]), b"x");
            if menu {
                for down in [true, false] {
                    let click = button(pos2(20.0, 15.0), down, Modifiers::NONE);
                    run(&mut dialog, vec![click]);
                }
                assert!(egui::Popup::is_any_open(&ctx));
            } else {
                dialog = true;
            }
            run(&mut dialog, vec![]);
            for events in [
                vec![Event::Text("a".into())],
                vec![Event::Paste("pasted".into())],
                vec![press(egui::Key::Enter)],
                vec![Event::PointerMoved(pos2(500.0, 300.0))],
                // The key that closes it is not the session's either.
                vec![press(egui::Key::Escape)],
            ] {
                let what = format!("menu {menu}, {events:?}");
                let got = run(&mut dialog, events);
                assert!(got.is_empty(), "{what}: {}", sgr(&got));
            }
            run(&mut dialog, vec![]);
            assert!(!dialog && !egui::Popup::is_any_open(&ctx));
            // Typing goes on without a click.
            let got = run(&mut dialog, vec![press(egui::Key::Escape)]);
            assert_eq!(got, b"\x1b", "menu {menu}");
        }
    }

    #[test]
    fn a_click_that_closes_a_menu_is_not_the_programs() {
        let ctx = egui::Context::default();
        let mut screen = Screen::new(80, 24, 0);
        screen.process(b"\x1b[?1000h\x1b[?1006h");
        let mut run = |events| overlay_frame(&ctx, &mut screen, &mut false, events);
        run(vec![]);
        for down in [true, false] {
            run(vec![button(pos2(20.0, 15.0), down, Modifiers::NONE)]);
        }
        let p = pos2(500.0, 300.0);
        let click = |down| vec![Event::PointerMoved(p), button(p, down, Modifiers::NONE)];
        for down in [true, false] {
            let got = run(click(down));
            assert!(got.is_empty(), "{}", sgr(&got));
        }
        assert!(!egui::Popup::is_any_open(&ctx));
        run(vec![]);
        assert!(!run(click(true)).is_empty(), "the next click is");
    }

    #[test]
    fn repeated_border_glyphs_keep_their_cell_colours() {
        let ctx = egui::Context::default();
        let mut screen = Screen::new(80, 24, 0);
        screen.process("\x1b[31m─\x1b[32m─".as_bytes());
        let (_, full) = run_pane(&ctx, Id::unique("borders"), &mut screen, Default::default());
        let colours: Vec<_> = full
            .shapes
            .iter()
            .filter_map(|s| {
                let egui::Shape::Text(t) = &s.shape else {
                    return None;
                };
                if t.galley.job.text != "─" {
                    return None;
                }
                let colour = t.galley.job.sections[0].format.color;
                Some(if colour == Color32::PLACEHOLDER {
                    t.fallback_color
                } else {
                    colour
                })
            })
            .collect();
        assert_eq!(
            colours,
            [
                color(vilicus_term::palette(1)),
                color(vilicus_term::palette(2))
            ]
        );
    }

    /// One frame of just the pane at `time` (seconds): what the pane collected and the
    /// frame's output commands (copies, opened links).
    fn pane_run(
        ctx: &egui::Context,
        screen: &mut Screen,
        time: f64,
        events: Vec<Event>,
    ) -> (Vec<u8>, Vec<egui::OutputCommand>) {
        let raw = egui::RawInput {
            time: Some(time),
            events,
            ..Default::default()
        };
        let (input, full) = run_pane(ctx, Id::unique("test"), screen, raw);
        (input, full.platform_output.commands)
    }

    /// One frame per event, 0.05 s apart from `time`: all the pane collected, all commands.
    fn frames(
        ctx: &egui::Context,
        screen: &mut Screen,
        time: f64,
        events: Vec<Event>,
    ) -> (Vec<u8>, Vec<egui::OutputCommand>) {
        let (mut input, mut commands) = (Vec::new(), Vec::new());
        for (n, ev) in events.into_iter().enumerate() {
            let (i, c) = pane_run(ctx, screen, time + 0.05 * n as f64, vec![ev]);
            input.extend(i);
            commands.extend(c);
        }
        (input, commands)
    }

    /// The centre of cell (`row`, `col`) as the last frame drew it.
    fn at(ctx: &egui::Context, row: u16, col: u16) -> Pos2 {
        let grid: Grid = ctx
            .data(|d| d.get_temp(pane_id().with("grid")))
            .expect("the pane was drawn");
        grid.center(row, col)
    }

    /// A left-button drag from cell `from` to cell `to` (row, col): press, move, release.
    fn drag(ctx: &egui::Context, from: (u16, u16), to: (u16, u16), m: Modifiers) -> Vec<Event> {
        let (a, b) = (at(ctx, from.0, from.1), at(ctx, to.0, to.1));
        vec![
            button(a, true, m),
            Event::PointerMoved(b),
            button(b, false, m),
        ]
    }

    /// The selection the pane keeps.
    fn selection(ctx: &egui::Context) -> Option<Selection> {
        ctx.data(|d| d.get_temp::<Option<Selection>>(selection_id()))
            .flatten()
    }

    /// The texts put on the clipboard.
    fn copies(commands: &[egui::OutputCommand]) -> Vec<&str> {
        commands
            .iter()
            .filter_map(|c| match c {
                egui::OutputCommand::CopyText(text) => Some(text.as_str()),
                _ => None,
            })
            .collect()
    }

    fn button(pos: Pos2, pressed: bool, modifiers: Modifiers) -> Event {
        Event::PointerButton {
            pos,
            button: PointerButton::Primary,
            pressed,
            modifiers,
        }
    }

    fn wheel(pos_delta: f32, modifiers: Modifiers) -> Event {
        Event::MouseWheel {
            unit: MouseWheelUnit::Line,
            delta: vec2(0.0, pos_delta),
            phase: egui::TouchPhase::Move,
            source: egui::MouseWheelSource::Unknown,
            modifiers,
        }
    }

    fn sgr(bytes: &[u8]) -> String {
        String::from_utf8_lossy(bytes).replace('\x1b', "ESC")
    }

    /// A screen where the program has all mouse events and a link sits at cols 3..=22 of row 0.
    fn link_screen() -> Screen {
        let mut screen = Screen::new(80, 24, 0);
        screen.process(b"\x1b[?1003h\x1b[?1006hgo https://example.com/x ok");
        screen
    }

    fn opened(commands: &[egui::OutputCommand]) -> Vec<(&str, bool)> {
        commands
            .iter()
            .filter_map(|c| match c {
                egui::OutputCommand::OpenUrl(o) => Some((o.url.as_str(), o.new_tab)),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn ctrl_click_downloads_the_selected_filename_even_after_output_changes() {
        let ctx = egui::Context::default();
        let mut screen = Screen::new(80, 24, 0);
        screen.process(b"\x1b[?1003h\x1b[?1006hfile: report 2026.pdf");
        pane_run(&ctx, &mut screen, 1.0, vec![]);
        let drag = drag(&ctx, (0, 6), (0, 20), Modifiers::SHIFT);
        let (_, copied) = frames(&ctx, &mut screen, 1.1, drag);
        assert_eq!(copies(&copied), ["report 2026.pdf"]);
        screen.process(b"\r\x1b[Kfile: other 2027.pdf");
        let p = at(&ctx, 0, 8);
        let raw = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(1000., 700.))),
            time: Some(2.),
            events: vec![
                button(p, true, Modifiers::CTRL),
                button(p, false, Modifiers::CTRL),
            ],
            ..Default::default()
        };
        let mut paths = Vec::new();
        let mut frame = ctx.run_ui(raw, |ui| {
            let out = show(
                ui,
                Id::unique("test"),
                Some(&mut screen),
                false,
                Ok("Download"),
            );
            assert!(out.input.is_empty());
            paths.extend(out.open_file);
        });
        frame.textures_delta.clear();
        assert_eq!(paths, ["report 2026.pdf"]);
    }

    #[test]
    fn ctrl_shift_click_asks_for_a_files_path_and_reaches_nothing_else() {
        let ctx = egui::Context::default();
        let mut screen = Screen::new(80, 24, 0);
        screen.process(b"\x1b[?1003h\x1b[?1006hedit crates/app/src/main.rs:12 now");
        pane_run(&ctx, &mut screen, 1.0, vec![]);
        let (on, off) = (at(&ctx, 0, 8), at(&ctx, 0, 1));
        let mut click = |time: f64, p: Pos2, m: Modifiers| {
            let raw = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(1000., 700.))),
                time: Some(time),
                events: vec![button(p, true, m), button(p, false, m)],
                ..Default::default()
            };
            let (mut copy, mut open, mut input) = (Vec::new(), Vec::new(), Vec::new());
            let mut frame = ctx.run_ui(raw, |ui| {
                let out = show(ui, Id::unique("test"), Some(&mut screen), false, Ok("Open"));
                copy.extend(out.copy_path);
                open.extend(out.open_file);
                input.extend(out.input);
            });
            frame.textures_delta.clear();
            (copy, open, input)
        };
        let both = Modifiers::CTRL | Modifiers::SHIFT;
        let path = "crates/app/src/main.rs".to_owned();
        assert_eq!(
            click(2., on, both),
            (vec![(path.clone(), on)], vec![], vec![])
        );
        // The second click of a double click asks nothing more.
        assert_eq!(click(2.1, on, both), (vec![], vec![], vec![]));
        // Without Shift it still opens; beside a path nothing is copied.
        assert_eq!(click(4., on, Modifiers::CTRL), (vec![], vec![path], vec![]));
        let (copy, open, _) = click(6., off, both);
        assert!(copy.is_empty() && open.is_empty());
    }

    #[test]
    fn ctrl_click_opens_a_link_and_reaches_nothing_else() {
        let ctx = egui::Context::default();
        let mut screen = link_screen();
        pane_run(&ctx, &mut screen, 1.0, vec![]);
        let p = at(&ctx, 0, 8);
        let ev = vec![
            button(p, true, Modifiers::CTRL),
            Event::PointerMoved(at(&ctx, 0, 10)),
            button(at(&ctx, 0, 10), false, Modifiers::CTRL),
        ];
        let (input, commands) = frames(&ctx, &mut screen, 1.1, ev);
        assert_eq!(opened(&commands), [("https://example.com/x", true)]);
        assert!(copies(&commands).is_empty());
        assert!(input.is_empty(), "{input:?}");
        assert!(selection(&ctx).is_none());
    }

    #[test]
    fn a_lost_release_after_ctrl_click_does_not_swallow_the_next_click() {
        let ctx = egui::Context::default();
        let mut screen = link_screen();
        pane_run(&ctx, &mut screen, 1.0, vec![]);
        // The release never arrives (the browser took the focus).
        let link = vec![button(at(&ctx, 0, 8), true, Modifiers::CTRL)];
        let (input, commands) = frames(&ctx, &mut screen, 1.1, link);
        assert_eq!(opened(&commands).len(), 1);
        assert!(input.is_empty(), "{input:?}");
        let p = at(&ctx, 0, 0);
        let click = vec![
            button(p, true, Modifiers::NONE),
            button(p, false, Modifiers::NONE),
        ];
        let (input, _) = frames(&ctx, &mut screen, 2.0, click);
        let sent = sgr(&input);
        assert!(
            sent.contains("ESC[<0;1;1M") && sent.ends_with("ESC[<0;1;1m"),
            "{sent}"
        );
    }

    #[test]
    fn focus_loss_ends_the_wait_for_a_release() {
        let ctx = egui::Context::default();
        let mut screen = link_screen();
        pane_run(&ctx, &mut screen, 1.0, vec![]);
        let link = vec![button(at(&ctx, 0, 8), true, Modifiers::CTRL)];
        frames(&ctx, &mut screen, 1.1, link);
        // Moves are heard again once the window lost focus.
        let events = vec![
            Event::WindowFocused(false),
            Event::PointerMoved(at(&ctx, 0, 0)),
        ];
        let (input, _) = frames(&ctx, &mut screen, 2.0, events);
        assert!(sgr(&input).contains("ESC[<35;"), "{}", sgr(&input));
    }

    #[test]
    fn ctrl_click_elsewhere_still_reaches_the_program() {
        let ctx = egui::Context::default();
        let mut screen = link_screen();
        pane_run(&ctx, &mut screen, 1.0, vec![]);
        let p = at(&ctx, 0, 0);
        let press = vec![button(p, true, Modifiers::CTRL)];
        let (input, commands) = frames(&ctx, &mut screen, 1.1, press);
        assert!(opened(&commands).is_empty());
        let sent = sgr(&input);
        assert!(
            sent.starts_with("ESC[<16;") && sent.ends_with('M'),
            "{sent}"
        );
    }

    #[test]
    fn a_hovered_link_shows_a_hand_with_ctrl() {
        let ctx = egui::Context::default();
        let mut screen = link_screen();
        pane_run(&ctx, &mut screen, 1.0, vec![]);
        let p = at(&ctx, 0, 8);
        let mut icon = |modifiers| {
            let raw = egui::RawInput {
                time: Some(1.2),
                events: vec![Event::ModifiersChanged(modifiers), Event::PointerMoved(p)],
                ..Default::default()
            };
            let (_, full) = run_pane(&ctx, Id::unique("test"), &mut screen, raw);
            full.platform_output.cursor_icon
        };
        assert_eq!(icon(Modifiers::CTRL), egui::CursorIcon::PointingHand);
        assert_ne!(icon(Modifiers::NONE), egui::CursorIcon::PointingHand);
    }

    #[test]
    fn clicks_reach_a_program_that_asked_for_the_mouse() {
        let ctx = egui::Context::default();
        let mut screen = Screen::new(80, 24, 0);
        // What Claude Code sends: report presses/releases, SGR encoding.
        screen.process(b"\x1b[?1000h\x1b[?1006h");
        let at = Pos2::new(500.0, 300.0);
        pane_frame(&ctx, &mut screen, vec![Event::PointerMoved(at)]);
        let down = pane_frame(&ctx, &mut screen, vec![button(at, true, Modifiers::NONE)]);
        let up = pane_frame(&ctx, &mut screen, vec![button(at, false, Modifiers::NONE)]);
        let (down, up) = (sgr(&down), sgr(&up));
        assert!(down.starts_with("ESC[<0;") && down.ends_with('M'), "{down}");
        assert!(up.starts_with("ESC[<0;") && up.ends_with('m'), "{up}");
        // Same cell for press and release.
        assert_eq!(down[..down.len() - 1], up[..up.len() - 1]);

        // The wheel goes to the program too (button 64 = up)…
        let rolled = sgr(&pane_frame(
            &ctx,
            &mut screen,
            vec![wheel(1.0, Modifiers::NONE)],
        ));
        assert!(
            rolled.starts_with("ESC[<64;") && rolled.ends_with('M'),
            "{rolled}"
        );
        // …but Shift keeps clicks and the wheel in the pane.
        assert!(pane_frame(&ctx, &mut screen, vec![button(at, true, Modifiers::SHIFT)]).is_empty());
        assert!(pane_frame(&ctx, &mut screen, vec![wheel(1.0, Modifiers::SHIFT)]).is_empty());
    }

    #[test]
    fn moving_the_mouse_over_the_pane_does_not_take_the_sessions_size() {
        let ctx = egui::Context::default();
        let mut screen = Screen::new(80, 24, 0);
        // Every move is reported, as Claude Code asks.
        screen.process(b"\x1b[?1003h\x1b[?1006h");
        let (a, b) = (Pos2::new(500.0, 300.0), Pos2::new(300.0, 200.0));
        let mut frame = |events| {
            let mut got = (false, false);
            let raw = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(1000.0, 700.0))),
                events,
                ..Default::default()
            };
            let mut full = ctx.run_ui(raw, |ui| {
                let out = show(ui, Id::unique("test"), Some(&mut screen), false, Ok("Open"));
                got.0 |= !out.input.is_empty();
                got.1 |= out.takes_size;
            });
            full.textures_delta.clear();
            got
        };
        frame(vec![Event::PointerMoved(a)]);
        assert_eq!(frame(vec![Event::PointerMoved(b)]), (true, false), "hover");
        let press = button(b, true, Modifiers::NONE);
        assert_eq!(frame(vec![press]), (true, true), "press");
        assert_eq!(frame(vec![Event::PointerMoved(a)]), (true, false), "drag");
        let release = button(a, false, Modifiers::NONE);
        assert_eq!(frame(vec![release]), (true, true), "release");
        assert_eq!(frame(vec![wheel(1.0, Modifiers::NONE)]), (true, true));
        let typed = vec![Event::PointerMoved(b), Event::Text("a".into())];
        assert_eq!(frame(typed), (true, true), "typing");
    }

    #[test]
    fn clicks_are_not_sent_when_the_program_did_not_ask() {
        let ctx = egui::Context::default();
        let mut screen = Screen::new(80, 24, 0);
        let at = Pos2::new(500.0, 300.0);
        pane_frame(&ctx, &mut screen, vec![Event::PointerMoved(at)]);
        assert!(pane_frame(&ctx, &mut screen, vec![button(at, true, Modifiers::NONE)]).is_empty());
        assert!(pane_frame(&ctx, &mut screen, vec![button(at, false, Modifiers::NONE)]).is_empty());
        assert!(pane_frame(&ctx, &mut screen, vec![wheel(1.0, Modifiers::NONE)]).is_empty());
    }

    #[test]
    fn a_drag_copies_the_text_on_release() {
        let ctx = egui::Context::default();
        let mut screen = Screen::new(80, 24, 0);
        screen.process(b"hello world");
        pane_run(&ctx, &mut screen, 1.0, vec![]);
        let events = drag(&ctx, (0, 0), (0, 4), Modifiers::NONE);
        let (input, commands) = frames(&ctx, &mut screen, 1.1, events);
        assert_eq!(copies(&commands), ["hello"]);
        assert!(input.is_empty(), "{input:?}");
        // The highlight stays after the copy.
        let kept = selection(&ctx).expect("the selection is kept");
        assert_eq!(
            (kept.anchor, kept.head, kept.dragging),
            (Pos { row: 0, col: 0 }, Pos { row: 0, col: 4 }, false)
        );
    }

    #[test]
    fn shift_drag_copies_displayed_rows_in_both_directions() {
        let ctx = egui::Context::default();
        let mut screen = Screen::new(8, 6, 0);
        screen.process(b"\x1b[?1003h\x1b[?1006habcdefghijkl\r\n\r\n  end");
        pane_run(&ctx, &mut screen, 1.0, vec![]);
        let expected = if cfg!(windows) {
            "cdefgh\r\nijkl\r\n\r\n  en"
        } else {
            "cdefgh\nijkl\n\n  en"
        };
        for (time, from, to) in [(1.1, (0, 2), (3, 3)), (2.1, (3, 3), (0, 2))] {
            let mut events = drag(&ctx, from, to, Modifiers::SHIFT);
            events[2] = button(at(&ctx, to.0, to.1), false, Modifiers::NONE);
            let (input, commands) = frames(&ctx, &mut screen, time, events);
            assert!(input.is_empty());
            assert_eq!(copies(&commands), [expected]);
        }
    }

    #[test]
    fn shift_drag_selects_while_the_program_has_the_mouse() {
        let ctx = egui::Context::default();
        let mut screen = Screen::new(80, 24, 0);
        // Reports moves too (mode 1003), SGR encoding.
        screen.process(b"\x1b[?1003h\x1b[?1006hhello world");
        pane_run(&ctx, &mut screen, 1.0, vec![]);
        let events = drag(&ctx, (0, 0), (0, 4), Modifiers::SHIFT);
        let (input, commands) = frames(&ctx, &mut screen, 1.1, events);
        assert!(input.is_empty(), "the program got {}", sgr(&input));
        assert_eq!(copies(&commands), ["hello"]);

        // Letting go of Shift before the button changes nothing: the drag is the pane's.
        let mut events = drag(&ctx, (0, 6), (0, 10), Modifiers::SHIFT);
        events[2] = button(at(&ctx, 0, 10), false, Modifiers::NONE);
        let (input, commands) = frames(&ctx, &mut screen, 1.5, events);
        assert!(input.is_empty(), "the program got {}", sgr(&input));
        assert_eq!(copies(&commands), ["world"]);

        // Without Shift the press is the program's, and it ends the selection.
        let press = button(at(&ctx, 0, 0), true, Modifiers::NONE);
        let (input, commands) = pane_run(&ctx, &mut screen, 2.0, vec![press]);
        let input = sgr(&input);
        assert!(
            input.starts_with("ESC[<0;") && input.ends_with('M'),
            "{input}"
        );
        assert!(copies(&commands).is_empty());
        assert!(selection(&ctx).is_none());
    }

    #[test]
    fn a_click_copies_nothing() {
        let ctx = egui::Context::default();
        let mut screen = Screen::new(80, 24, 0);
        screen.process(b"hello world");
        pane_run(&ctx, &mut screen, 1.0, vec![]);
        let p = at(&ctx, 0, 2);
        let click = vec![
            button(p, true, Modifiers::NONE),
            button(p, false, Modifiers::NONE),
        ];
        let (input, commands) = frames(&ctx, &mut screen, 1.1, click);
        assert!(copies(&commands).is_empty());
        assert!(selection(&ctx).is_none());
        assert!(input.is_empty(), "{input:?}");

        // Nor does a click whose pointer slipped a few points into the next cell.
        let border = (at(&ctx, 0, 2).x + at(&ctx, 0, 3).x) / 2.0;
        let (from, to) = (Pos2::new(border - 1.0, p.y), Pos2::new(border + 2.0, p.y));
        let slip = vec![
            button(from, true, Modifiers::NONE),
            Event::PointerMoved(to),
            button(to, false, Modifiers::NONE),
        ];
        let (_, commands) = frames(&ctx, &mut screen, 2.0, slip);
        assert!(copies(&commands).is_empty(), "{commands:?}");
        assert!(selection(&ctx).is_none());
    }

    #[test]
    fn double_and_triple_clicks_copy_a_word_and_a_line() {
        let ctx = egui::Context::default();
        let mut screen = Screen::new(80, 24, 0);
        screen.process(b"see src/app.rs:42 ok");
        pane_run(&ctx, &mut screen, 1.0, vec![]);
        let p = at(&ctx, 0, 6);
        let click = || {
            vec![
                button(p, true, Modifiers::NONE),
                button(p, false, Modifiers::NONE),
            ]
        };
        let (_, commands) = frames(&ctx, &mut screen, 1.1, [click(), click()].concat());
        assert_eq!(copies(&commands), ["src/app.rs:42"]);
        let word = selection(&ctx).map(|s| (s.anchor, s.head));
        assert_eq!(
            word,
            Some((Pos { row: 0, col: 4 }, Pos { row: 0, col: 16 }))
        );
        let (input, commands) = frames(&ctx, &mut screen, 1.3, click());
        assert_eq!(copies(&commands), ["see src/app.rs:42 ok"]);
        assert!(input.is_empty(), "{input:?}");
    }

    #[test]
    fn selecting_in_history_copies_the_rows_shown() {
        let ctx = egui::Context::default();
        let mut screen = Screen::new(80, 5, 100);
        // The program has the mouse, but not while the pane shows history.
        screen.process(b"\x1b[?1000h\x1b[?1006h");
        for i in 0..20 {
            screen.process(format!("line {i}\r\n").as_bytes());
        }
        // Rows 0..4 show lines 16..19 and the prompt row; history ends with line 15.
        assert_eq!(screen.set_scroll(3), 3);
        pane_run(&ctx, &mut screen, 1.0, vec![]);
        let events = drag(&ctx, (0, 0), (0, 79), Modifiers::NONE);
        let (input, commands) = frames(&ctx, &mut screen, 1.1, events);
        assert_eq!(copies(&commands), ["line 13"]);
        assert!(input.is_empty(), "{input:?}");
        assert_eq!(screen.scroll(), 3);
    }

    #[test]
    fn output_arriving_while_scrolled_back_keeps_the_drag() {
        let ctx = egui::Context::default();
        let mut screen = Screen::new(80, 5, 100);
        for i in 0..20 {
            screen.process(format!("line {i}\r\n").as_bytes());
        }
        assert_eq!(screen.set_scroll(3), 3);
        pane_run(&ctx, &mut screen, 1.0, vec![]);
        let mut events = drag(&ctx, (0, 0), (0, 79), Modifiers::NONE);
        let release = events.pop().expect("a release");
        let (input, _) = frames(&ctx, &mut screen, 1.1, events);
        // A line of output pushes a row into history: vt100 raises the offset to keep the
        // view on the same text.
        screen.process(b"x\r\n");
        assert_eq!(screen.scroll(), 4);
        let (more, commands) = pane_run(&ctx, &mut screen, 1.2, vec![release]);
        assert_eq!(copies(&commands), ["line 13"]);
        assert!(input.is_empty() && more.is_empty(), "{input:?} {more:?}");
        assert!(selection(&ctx).is_some());
    }

    #[test]
    fn a_drag_whose_session_changes_copies_nothing() {
        let ctx = egui::Context::default();
        let mut screen = Screen::new(80, 24, 0);
        screen.process(b"hello world");
        pane_run(&ctx, &mut screen, 1.0, vec![]);

        // The session is resized between the press and the release.
        let mut events = drag(&ctx, (0, 0), (0, 4), Modifiers::NONE);
        let release = events.pop().expect("a release");
        frames(&ctx, &mut screen, 1.1, events);
        screen.resize(40, 10);
        let (_, commands) = pane_run(&ctx, &mut screen, 1.2, vec![release]);
        assert!(copies(&commands).is_empty(), "{commands:?}");
        assert!(selection(&ctx).is_none());

        // Another session is shown when the button comes up.
        let mut events = drag(&ctx, (0, 0), (0, 4), Modifiers::NONE);
        let release = events.pop().expect("a release");
        frames(&ctx, &mut screen, 1.5, events);
        let raw = egui::RawInput {
            time: Some(1.6),
            events: vec![release],
            ..Default::default()
        };
        let (_, full) = run_pane(&ctx, Id::unique("other"), &mut screen, raw);
        assert!(copies(&full.platform_output.commands).is_empty());
        assert!(selection(&ctx).is_none());
    }

    #[test]
    fn input_sent_from_outside_the_pane_drops_the_selection() {
        let ctx = egui::Context::default();
        let mut screen = Screen::new(80, 24, 0);
        screen.process(b"hello world");
        pane_run(&ctx, &mut screen, 1.0, vec![]);
        let events = drag(&ctx, (0, 0), (0, 4), Modifiers::NONE);
        frames(&ctx, &mut screen, 1.1, events);
        assert!(selection(&ctx).is_some());
        // The header's key buttons send bytes through the app, not through the pane.
        input_sent(&ctx);
        assert!(selection(&ctx).is_none());
        pane_run(&ctx, &mut screen, 1.3, vec![]);
        assert!(selection(&ctx).is_none());
    }

    #[test]
    fn the_selection_clears_on_input_scroll_session_and_size() {
        /// Selects from the first row to the last and checks it is kept.
        fn select(ctx: &egui::Context, screen: &mut Screen, time: f64) {
            let events = drag(ctx, (0, 0), (4, 5), Modifiers::NONE);
            let (_, commands) = frames(ctx, screen, time, events);
            assert_eq!(copies(&commands).len(), 1);
            assert!(selection(ctx).is_some());
        }
        let ctx = egui::Context::default();
        let mut screen = Screen::new(80, 5, 100);
        for i in 0..20 {
            screen.process(format!("line {i}\r\n").as_bytes());
        }
        pane_run(&ctx, &mut screen, 1.0, vec![]);

        select(&ctx, &mut screen, 1.1);
        let (typed, _) = pane_run(&ctx, &mut screen, 1.3, vec![Event::Text("x".into())]);
        assert_eq!(typed, b"x");
        assert!(selection(&ctx).is_none(), "kept after typing");

        // Ctrl+C still interrupts the program, and copies nothing.
        select(&ctx, &mut screen, 1.5);
        let (typed, commands) = pane_run(&ctx, &mut screen, 1.7, vec![Event::Copy]);
        assert_eq!(typed, [0x03]);
        assert!(copies(&commands).is_empty());
        assert!(selection(&ctx).is_none(), "kept after Ctrl+C");

        select(&ctx, &mut screen, 1.9);
        pane_run(&ctx, &mut screen, 2.1, vec![wheel(1.0, Modifiers::NONE)]);
        assert_eq!(screen.scroll(), 3);
        assert!(selection(&ctx).is_none(), "kept after scrolling");

        select(&ctx, &mut screen, 2.3);
        let other = egui::RawInput {
            time: Some(2.5),
            ..Default::default()
        };
        run_pane(&ctx, Id::unique("other"), &mut screen, other);
        assert!(selection(&ctx).is_none(), "kept for another session");

        // The selection reaches row 4 and column 5; the session shrinks below both.
        select(&ctx, &mut screen, 2.7);
        screen.resize(4, 3);
        pane_run(&ctx, &mut screen, 2.9, vec![]);
        assert!(selection(&ctx).is_none(), "kept for a smaller session");
    }

    #[test]
    fn a_press_in_the_pane_clears_the_selection() {
        let ctx = egui::Context::default();
        let mut screen = Screen::new(80, 24, 0);
        screen.process(b"hello world");
        pane_run(&ctx, &mut screen, 1.0, vec![]);
        let events = drag(&ctx, (0, 0), (0, 4), Modifiers::NONE);
        frames(&ctx, &mut screen, 1.1, events);
        assert!(selection(&ctx).is_some());
        // A right click: nothing for the session, nothing selected.
        let press = Event::PointerButton {
            pos: at(&ctx, 0, 8),
            button: PointerButton::Secondary,
            pressed: true,
            modifiers: Modifiers::NONE,
        };
        let (input, _) = pane_run(&ctx, &mut screen, 1.5, vec![press]);
        assert!(input.is_empty(), "{input:?}");
        assert!(selection(&ctx).is_none());
    }

    #[test]
    fn a_drag_under_a_dialog_selects_nothing() {
        let ctx = egui::Context::default();
        let mut screen = Screen::new(80, 24, 0);
        screen.process(b"hello world");
        pane_run(&ctx, &mut screen, 1.0, vec![]);
        // A dialog (as "+ Project" opens) covers the pane, and the drag happens on it. egui
        // lays a new dialog out unseen in its first frame: it blocks the pane from the second.
        let drag = drag(&ctx, (0, 0), (0, 4), Modifiers::NONE);
        let frames = [vec![], vec![]]
            .into_iter()
            .chain(drag.into_iter().map(|ev| vec![ev]));
        let mut commands = Vec::new();
        for (n, events) in frames.enumerate() {
            let raw = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(1000.0, 700.0))),
                time: Some(1.1 + 0.05 * n as f64),
                events,
                ..Default::default()
            };
            let mut full = ctx.run_ui(raw, |ui| {
                show(ui, Id::unique("test"), Some(&mut screen), false, Ok("Open"));
                egui::Modal::new(Id::unique("dialog")).show(ui.ctx(), |ui| ui.label("A dialog"));
            });
            full.textures_delta.clear();
            commands.extend(full.platform_output.commands);
        }
        assert!(copies(&commands).is_empty(), "{commands:?}");
        assert!(selection(&ctx).is_none());
    }

    #[test]
    fn a_copy_shows_a_note_for_a_moment() {
        /// The texts the frame drew.
        fn texts(full: &egui::FullOutput) -> Vec<String> {
            full.shapes
                .iter()
                .filter_map(|c| match &c.shape {
                    egui::Shape::Text(t) => Some(t.galley.text().to_owned()),
                    _ => None,
                })
                .collect()
        }
        let ctx = egui::Context::default();
        let mut screen = Screen::new(80, 24, 0);
        screen.process(b"hello world");
        pane_run(&ctx, &mut screen, 1.0, vec![]);
        // Copied at 1.2 s.
        let events = drag(&ctx, (0, 0), (0, 4), Modifiers::NONE);
        frames(&ctx, &mut screen, 1.1, events);
        let quiet = |time| egui::RawInput {
            time: Some(time),
            ..Default::default()
        };
        let (_, full) = run_pane(&ctx, Id::unique("test"), &mut screen, quiet(1.3));
        assert!(texts(&full).iter().any(|t| t == "Copied"));
        // Without input, egui wakes up again when the note is due to go.
        let delay = full.viewport_output[&egui::ViewportId::ROOT].repaint_delay;
        assert!(delay.as_secs_f64() <= 1.4 + 1e-6, "{delay:?}");
        let (_, full) = run_pane(&ctx, Id::unique("test"), &mut screen, quiet(2.71));
        assert!(!texts(&full).iter().any(|t| t == "Copied"));
    }

    #[test]
    fn a_shift_release_still_ends_a_press_the_program_got() {
        let ctx = egui::Context::default();
        let mut screen = link_screen();
        pane_run(&ctx, &mut screen, 1.0, vec![]);
        let p = at(&ctx, 0, 0);
        let (input, _) = frames(
            &ctx,
            &mut screen,
            1.1,
            vec![button(p, true, Modifiers::NONE)],
        );
        assert_eq!(sgr(&input), "ESC[<0;1;1M");
        // Shift went down during the drag: the release is still the program's (Shift = +4).
        let (input, _) = frames(
            &ctx,
            &mut screen,
            1.2,
            vec![button(p, false, Modifiers::SHIFT)],
        );
        assert_eq!(sgr(&input), "ESC[<4;1;1m");
        // The button is no longer held: a move is a plain move, not a left-button drag.
        let moved = vec![Event::PointerMoved(at(&ctx, 0, 6))];
        let (input, _) = frames(&ctx, &mut screen, 1.3, moved);
        assert!(sgr(&input).starts_with("ESC[<35;"), "{}", sgr(&input));
    }

    #[test]
    fn losing_window_focus_drops_a_dragging_selection() {
        {
            let ctx = egui::Context::default();
            let mut screen = link_screen();
            pane_run(&ctx, &mut screen, 1.0, vec![]);
            let press = button(at(&ctx, 0, 0), true, Modifiers::SHIFT);
            frames(&ctx, &mut screen, 1.1, vec![press]);
            assert!(selection(&ctx).is_some_and(|s| s.dragging));
            // The release never comes; later moves are the program's again.
            let events = vec![
                Event::WindowFocused(false),
                Event::PointerMoved(at(&ctx, 0, 6)),
            ];
            let (input, commands) = frames(&ctx, &mut screen, 1.5, events);
            assert!(selection(&ctx).is_none());
            assert!(copies(&commands).is_empty());
            assert!(sgr(&input).contains("ESC[<35;"), "{}", sgr(&input));
        }
    }

    #[test]
    fn a_drag_leaving_the_window_still_copies_up_to_the_edge_cell() {
        let ctx = egui::Context::default();
        let mut screen = Screen::new(80, 24, 0);
        screen.process(b"hello world");
        pane_run(&ctx, &mut screen, 1.0, vec![]);
        // winit still reports CursorLeft for a captured drag that leaves the window, which
        // egui turns into PointerGone and a move to the outside position.
        let outside = Pos2::new(5000.0, 5000.0);
        let events = vec![
            button(at(&ctx, 0, 0), true, Modifiers::NONE),
            Event::PointerMoved(at(&ctx, 0, 3)),
            Event::PointerGone,
            Event::PointerMoved(outside),
            button(outside, false, Modifiers::NONE),
        ];
        let (input, commands) = frames(&ctx, &mut screen, 1.1, events);
        assert_eq!(copies(&commands), ["hello world"]);
        assert!(input.is_empty(), "{input:?}");
        let kept = selection(&ctx).expect("the selection is kept");
        assert_eq!((kept.head.col, kept.dragging), (79, false));
    }
    #[test]
    fn a_double_ctrl_click_opens_the_link_once() {
        let ctx = egui::Context::default();
        let mut screen = link_screen();
        pane_run(&ctx, &mut screen, 1.0, vec![]);
        let p = at(&ctx, 0, 8);
        let mut click = |time: f64| {
            let mut all = Vec::new();
            let events = vec![
                button(p, true, Modifiers::CTRL),
                button(p, false, Modifiers::CTRL),
            ];
            let (_, commands) = frames(&ctx, &mut screen, time, events);
            all.extend(commands);
            opened(&all).len()
        };
        assert_eq!(click(1.1), 1);
        assert_eq!(click(1.2), 0, "a second click 0.1 s later opened again");
        // Past egui's double-click delay it is a new click.
        assert_eq!(click(1.8), 1);
    }

    #[test]
    fn the_highlight_is_dimmed_while_offline() {
        let ctx = egui::Context::default();
        let mut screen = Screen::new(80, 24, 0);
        screen.process(b"hello world");
        let offline_frame = |ctx: &egui::Context, screen: &mut Screen, time, events| {
            let raw = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(1000.0, 700.0))),
                time: Some(time),
                events,
                ..Default::default()
            };
            let key = Id::unique("offline-test");
            let mut full = ctx.run_ui(raw, |ui| {
                show(ui, key, Some(&mut *screen), true, Ok("Open"));
            });
            full.textures_delta.clear();
            full
        };
        offline_frame(&ctx, &mut screen, 1.0, vec![]);
        let (a, b) = (at(&ctx, 0, 0), at(&ctx, 0, 4));
        offline_frame(
            &ctx,
            &mut screen,
            1.1,
            vec![button(a, true, Modifiers::NONE)],
        );
        offline_frame(&ctx, &mut screen, 1.15, vec![Event::PointerMoved(b)]);
        let full = offline_frame(&ctx, &mut screen, 1.2, vec![]);
        let want = shaded(theme::ACCENT, true).gamma_multiply(0.35);
        let fills: Vec<Color32> = full
            .shapes
            .iter()
            .filter_map(|c| match &c.shape {
                egui::Shape::Rect(r) => Some(r.fill),
                _ => None,
            })
            .collect();
        assert!(fills.contains(&want), "{fills:?} lacks {want:?}");
    }
}
