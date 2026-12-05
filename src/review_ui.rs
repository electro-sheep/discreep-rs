//! The episode-break review screen: two timelines (the whole disc, and a close-up around
//! the playhead), each with a filmstrip; the breaks as draggable markers over black gaps
//! and chapters; and large frames either side of the selected break, so a cut can be put
//! exactly where one episode's credits end and the next one starts.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::mpsc::{Receiver, Sender, channel};

use discreep::media;
use discreep::review::{self, SplitPlan};
use eframe::egui::{self, Align2, Color32, FontId, Rect, Sense, Stroke, pos2, vec2};

/// Frame widths: filmstrip thumbnails, the frames beside a break, the playhead preview.
const THUMB_W: u32 = 128;
const SIDE_W: u32 = 320;
const PREVIEW_W: u32 = 480;
/// Textures kept at once; the oldest are dropped (and fetched again if needed).
const CACHE: usize = 300;
/// Pixels from a break within which a click or drag picks it up.
const GRAB: f32 = 8.0;

type Key = (u64, u32); // (tenths of a second, width)

enum Fetched {
    Frame(egui::ColorImage),
    /// ffmpeg found no frame there; don't ask again.
    Missing,
    /// Dropped from a long queue while scrubbing; ask again if still wanted.
    Skipped,
}

/// Frames fetched from the kept video by ffmpeg on a worker thread, newest request first
/// (while scrubbing, the frame under the cursor matters, not the ones it passed).
struct Frames {
    requests: Sender<(Key, u32)>,
    results: Receiver<(Key, Fetched)>,
    textures: HashMap<Key, egui::TextureHandle>,
    order: VecDeque<Key>,
    asked: HashSet<Key>,
    /// Height per unit width: 9/16 or 3/4.
    aspect: f64,
}

impl Frames {
    fn new(ffmpeg: PathBuf, source: PathBuf, aspect: f64) -> Self {
        let (req_tx, req_rx) = channel::<(Key, u32)>();
        let (res_tx, res_rx) = channel();
        std::thread::spawn(move || {
            let mut queue: Vec<(Key, u32)> = Vec::new();
            loop {
                if queue.is_empty() {
                    match req_rx.recv() {
                        Ok(r) => queue.push(r),
                        Err(_) => return,
                    }
                }
                queue.extend(req_rx.try_iter());
                // Keep the newest 48; tell the UI the rest were skipped so it can re-ask.
                if queue.len() > 48 {
                    for (key, _) in queue.drain(..queue.len() - 48) {
                        let _ = res_tx.send((key, Fetched::Skipped));
                    }
                }
                let Some((key, height)) = queue.pop() else { continue };
                let at = key.0 as f64 / 10.0;
                let fetched = match media::grab_frame(&ffmpeg, &source, at, key.1, height) {
                    Ok(rgba) => Fetched::Frame(egui::ColorImage::from_rgba_unmultiplied(
                        [key.1 as usize, height as usize],
                        &rgba,
                    )),
                    Err(_) => Fetched::Missing,
                };
                if res_tx.send((key, fetched)).is_err() {
                    return;
                }
            }
        });
        Self {
            requests: req_tx,
            results: res_rx,
            textures: HashMap::new(),
            order: VecDeque::new(),
            asked: HashSet::new(),
            aspect,
        }
    }

    fn height(&self, width: u32) -> u32 {
        // Even, as the scaler wants.
        ((width as f64 * self.aspect / 2.0).round() as u32) * 2
    }

    fn receive(&mut self, ctx: &egui::Context) {
        while let Ok((key, fetched)) = self.results.try_recv() {
            match fetched {
                Fetched::Frame(img) => {
                    let tex = ctx.load_texture(format!("frame_{}_{}", key.0, key.1), img, Default::default());
                    self.textures.insert(key, tex);
                    self.order.push_back(key);
                    while self.order.len() > CACHE {
                        if let Some(old) = self.order.pop_front() {
                            self.textures.remove(&old);
                            self.asked.remove(&old);
                        }
                    }
                }
                Fetched::Skipped => {
                    self.asked.remove(&key);
                }
                Fetched::Missing => {}
            }
        }
    }

    /// The frame nearest `at` (to a tenth of a second) at `width`, if fetched; asks for it if not.
    fn get(&mut self, at: f64, width: u32) -> Option<egui::TextureHandle> {
        let key = ((at.max(0.0) * 10.0).round() as u64, width);
        if let Some(t) = self.textures.get(&key) {
            return Some(t.clone());
        }
        if self.asked.insert(key) {
            let _ = self.requests.send((key, self.height(width)));
        }
        None
    }
}

pub enum Action {
    None,
    Recut,
    Accept,
    Close,
}

pub struct Review {
    pub plan: SplitPlan,
    /// The plan has changes not yet cut.
    pub edited: bool,
    playhead: f64,
    selected: Option<usize>,
    dragging: Option<usize>,
    /// The close-up's left edge, frozen while dragging in it so the view doesn't slide
    /// under the pointer.
    frozen_from: Option<f64>,
    span: f64,
    confirm_accept: bool,
    frames: Frames,
}

impl Review {
    pub fn new(plan: SplitPlan, ffmpeg: PathBuf) -> Self {
        let aspect = if plan.widescreen { 9.0 / 16.0 } else { 3.0 / 4.0 };
        let frames = Frames::new(ffmpeg, plan.source.clone(), aspect);
        let first_cut = plan.cuts().first().copied();
        Self {
            edited: false,
            playhead: first_cut.unwrap_or(0.0),
            selected: first_cut.map(|_| 0),
            dragging: None,
            frozen_from: None,
            span: 120.0,
            confirm_accept: false,
            frames,
            plan,
        }
    }

    /// Replace the plan (after a re-cut has saved it) keeping the view where it is.
    pub fn reload(&mut self, plan: SplitPlan) {
        self.plan = plan;
        self.edited = false;
        if self.selected.is_some_and(|i| i + 1 >= self.plan.parts.len()) {
            self.selected = None;
        }
    }

    fn cut_at(&self, i: usize) -> Option<f64> {
        self.plan.parts.get(i + 1).map(|p| p.start)
    }

    /// Move the selected break (or, with none selected, the playhead) by `by` seconds.
    fn nudge(&mut self, by: f64) {
        match self.selected {
            Some(i) => {
                if let Some(at) = self.cut_at(i) {
                    review::move_cut(&mut self.plan.parts, i, at + by);
                    self.playhead = self.plan.parts[i].end;
                    self.edited = true;
                }
            }
            None => self.playhead = (self.playhead + by).clamp(0.0, self.plan.total),
        }
    }

    fn jump_to_break(&mut self, forward: bool) {
        let cuts = self.plan.cuts();
        let next = if forward {
            cuts.iter().position(|&c| c > self.playhead + 0.05)
        } else {
            cuts.iter().rposition(|&c| c < self.playhead - 0.05)
        };
        if let Some(i) = next {
            self.selected = Some(i);
            self.playhead = cuts[i];
        }
    }

    fn keyboard(&mut self, ui: &egui::Ui) {
        if ui.ctx().memory(|m| m.focused().is_some()) {
            return;
        }
        let (left, right, add, delete, snap, escape, m) = ui.input(|i| {
            (
                i.key_pressed(egui::Key::ArrowLeft),
                i.key_pressed(egui::Key::ArrowRight),
                i.key_pressed(egui::Key::B),
                i.key_pressed(egui::Key::Delete),
                i.key_pressed(egui::Key::S),
                i.key_pressed(egui::Key::Escape),
                i.modifiers,
            )
        });
        let step = if m.shift {
            0.1
        } else if m.ctrl || m.command {
            10.0
        } else {
            1.0
        };
        if left {
            self.nudge(-step);
        }
        if right {
            self.nudge(step);
        }
        if add {
            self.add_break();
        }
        if delete {
            self.remove_break();
        }
        if snap {
            self.snap_break();
        }
        if escape {
            self.selected = None;
        }
    }

    fn add_break(&mut self) {
        if let Some(i) = review::add_cut(&mut self.plan.parts, self.playhead) {
            self.selected = Some(i);
            self.edited = true;
        }
    }

    fn remove_break(&mut self) {
        if let Some(i) = self.selected.take() {
            review::remove_cut(&mut self.plan.parts, i);
            self.edited = true;
        }
    }

    fn snap_break(&mut self) {
        let Some(i) = self.selected else { return };
        let Some(at) = self.cut_at(i) else { return };
        if let Some(to) = review::snap(at, &self.plan.blacks, &self.plan.chapters, 60.0) {
            review::move_cut(&mut self.plan.parts, i, to);
            self.playhead = self.plan.parts[i].end;
            self.edited = true;
        }
    }

    pub fn ui(&mut self, ui: &mut egui::Ui, busy: bool) -> Action {
        let mut action = Action::None;
        self.frames.receive(ui.ctx());
        self.keyboard(ui);

        ui.horizontal(|ui| {
            ui.heading(format!("Episode breaks · {} season {}", self.plan.show, self.plan.season));
            ui.label(format!("({}, {})", self.plan.label, review::timestamp(self.plan.total)));
        });
        ui.horizontal(|ui| {
            ui.label("Season");
            self.edited |= ui.add(egui::DragValue::new(&mut self.plan.season).range(0..=99)).changed();
            ui.label("First episode");
            self.edited |= ui.add(egui::DragValue::new(&mut self.plan.first_episode).range(1..=999)).changed();
            ui.separator();
            let recut =
                egui::Button::new(if self.edited { "✂ Re-cut episodes" } else { "✂ Re-cut episodes (no changes)" });
            if ui
                .add_enabled(!busy, recut)
                .on_hover_text(
                    "Rewrite the episode files from the kept video with these breaks - about a minute, no disc needed",
                )
                .clicked()
            {
                action = Action::Recut;
            }
            let size = std::fs::metadata(&self.plan.source).map_or(0.0, |m| m.len() as f64 / 1e9);
            let accept = if self.confirm_accept {
                format!("Click again: delete the kept video ({size:.1} GB)?")
            } else {
                format!("✔ Breaks are right - delete the kept video ({size:.1} GB)")
            };
            if ui.add_enabled(!busy && !self.edited, egui::Button::new(accept)).clicked() {
                if self.confirm_accept {
                    action = Action::Accept;
                } else {
                    self.confirm_accept = true;
                }
            }
            if ui.button("Close").on_hover_text("Keep the video and come back to this later").clicked() {
                action = Action::Close;
            }
        });
        ui.small(
            "Click a timeline to move the playhead; drag a yellow break to move it. Keys: ←/→ move the selected break \
             (or the playhead) 1 s, Shift 0.1 s, Ctrl 10 s · B add a break at the playhead · Delete remove the \
             selected break · S snap it to the nearest black gap or chapter · Esc deselect.",
        );
        ui.add_space(6.0);

        ui.label("Whole disc");
        self.timeline(ui, 0.0, self.plan.total, false);
        ui.add_space(4.0);
        ui.horizontal(|ui| {
            ui.label("Close-up");
            for (label, span) in [("30 s", 30.0), ("2 min", 120.0), ("10 min", 600.0)] {
                ui.selectable_value(&mut self.span, span, label);
            }
        });
        let span = self.span.min(self.plan.total);
        let from = self.frozen_from.unwrap_or_else(|| (self.playhead - span / 2.0).clamp(0.0, self.plan.total - span));
        self.timeline(ui, from, from + span, true);
        ui.add_space(6.0);

        ui.horizontal(|ui| {
            if ui.button("⏮ Previous break").clicked() {
                self.jump_to_break(false);
            }
            for (label, by) in [("−10 s", -10.0), ("−1 s", -1.0), ("−0.1 s", -0.1)] {
                if ui.button(label).clicked() {
                    self.nudge(by);
                }
            }
            ui.monospace(review::timestamp(self.playhead));
            for (label, by) in [("+0.1 s", 0.1), ("+1 s", 1.0), ("+10 s", 10.0)] {
                if ui.button(label).clicked() {
                    self.nudge(by);
                }
            }
            if ui.button("Next break ⏭").clicked() {
                self.jump_to_break(true);
            }
            ui.separator();
            if ui.button("Add break at playhead").clicked() {
                self.add_break();
            }
            if ui.add_enabled(self.selected.is_some(), egui::Button::new("Remove break")).clicked() {
                self.remove_break();
            }
            if ui
                .add_enabled(self.selected.is_some(), egui::Button::new("Snap to black / chapter"))
                .on_hover_text("Move the selected break to the nearest black gap or chapter within a minute")
                .clicked()
            {
                self.snap_break();
            }
            match self.selected {
                Some(_) => ui.label("(the arrows move the selected break)"),
                None => ui.label("(no break selected - the arrows move the playhead)"),
            };
        });
        ui.add_space(6.0);

        let names = self.plan.names();
        ui.horizontal_top(|ui| {
            self.frame(ui, self.playhead, PREVIEW_W, &format!("Playhead {}", review::timestamp(self.playhead)));
            if let Some(i) = self.selected
                && let Some(at) = self.cut_at(i)
            {
                ui.add_space(12.0);
                self.frame(ui, (at - 0.5).max(0.0), SIDE_W, &format!("End of {} (½ s before)", names[i]));
                self.frame(ui, at + 0.2, SIDE_W, &format!("Start of {}", names[i + 1]));
            }
        });
        ui.add_space(6.0);
        self.parts_table(ui, &names);
        action
    }

    fn frame(&mut self, ui: &mut egui::Ui, at: f64, width: u32, caption: &str) {
        let size = vec2(width as f32, self.frames.height(width) as f32);
        ui.vertical(|ui| {
            ui.small(caption);
            match self.frames.get(at, width) {
                Some(tex) => {
                    ui.add(egui::Image::new(&tex).fit_to_exact_size(size));
                }
                None => {
                    let (rect, _) = ui.allocate_exact_size(size, Sense::hover());
                    ui.painter().rect_filled(rect, 2.0, Color32::from_gray(30));
                    ui.painter().text(
                        rect.center(),
                        Align2::CENTER_CENTER,
                        "loading…",
                        FontId::proportional(12.0),
                        Color32::GRAY,
                    );
                    ui.ctx().request_repaint_after(std::time::Duration::from_millis(100));
                }
            }
        });
    }

    fn parts_table(&mut self, ui: &mut egui::Ui, names: &[String]) {
        let mut toggle = None;
        egui::Grid::new("review_parts").striped(true).spacing([16.0, 3.0]).show(ui, |ui| {
            for h in ["Part", "Filed as", "Start", "End", "Length", ""] {
                ui.strong(h);
            }
            ui.end_row();
            for (i, p) in self.plan.parts.iter().enumerate() {
                ui.label(format!("{}", i + 1));
                ui.label(&names[i]);
                if ui.link(review::timestamp(p.start)).on_hover_text("Go there").clicked() {
                    self.playhead = p.start;
                    self.selected = i.checked_sub(1);
                }
                ui.label(review::timestamp(p.end));
                ui.label(format!("{:.1} min", (p.end - p.start) / 60.0));
                if ui.button(if p.episode { "Episode → make extra" } else { "Extra → make episode" }).clicked() {
                    toggle = Some(i);
                }
                ui.end_row();
            }
        });
        if let Some(i) = toggle {
            self.plan.parts[i].episode = !self.plan.parts[i].episode;
            self.edited = true;
        }
    }

    /// One timeline over `[from, to]`: a filmstrip, then the parts with black gaps,
    /// chapters, breaks and the playhead.
    fn timeline(&mut self, ui: &mut egui::Ui, from: f64, to: f64, close_up: bool) {
        let strip_h = self.frames.height(THUMB_W) as f32 * 0.75;
        let bar_h = 26.0;
        let (rect, resp) = ui.allocate_exact_size(vec2(ui.available_width(), strip_h + bar_h), Sense::click_and_drag());
        let painter = ui.painter_at(rect);
        let span = (to - from).max(0.001);
        let total = self.plan.total;
        let x_of = |t: f64| rect.left() + ((t - from) / span) as f32 * rect.width();
        let t_of = |x: f32| (from + ((x - rect.left()) / rect.width()) as f64 * span).clamp(0.0, total);

        // Filmstrip on a fixed grid, so frames are reused as the close-up slides.
        let count = (rect.width() / (THUMB_W as f32 * 0.75)).floor().max(1.0) as usize;
        let step = span / count as f64;
        let first = (from / step).floor() as i64;
        let cell_w = rect.width() / count as f32;
        painter.rect_filled(Rect::from_min_size(rect.min, vec2(rect.width(), strip_h)), 0.0, Color32::from_gray(20));
        for k in first..=first + count as i64 + 1 {
            let t = (k as f64 + 0.5) * step;
            if t < 0.0 || t > total {
                continue;
            }
            let cell =
                Rect::from_center_size(pos2(x_of(t), rect.top() + strip_h / 2.0), vec2(cell_w - 2.0, strip_h - 2.0));
            if let Some(tex) = self.frames.get(t, THUMB_W) {
                painter.image(tex.id(), cell, Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)), Color32::WHITE);
            }
        }

        // Parts.
        let bar = Rect::from_min_size(pos2(rect.left(), rect.top() + strip_h), vec2(rect.width(), bar_h));
        let names = self.plan.names();
        for (i, p) in self.plan.parts.iter().enumerate() {
            if p.end < from || p.start > to {
                continue;
            }
            let r =
                Rect::from_min_max(pos2(x_of(p.start.max(from)), bar.top()), pos2(x_of(p.end.min(to)), bar.bottom()));
            let color = match (p.episode, i % 2) {
                (true, 0) => Color32::from_rgb(45, 95, 170),
                (true, _) => Color32::from_rgb(60, 120, 200),
                (false, _) => Color32::from_gray(85),
            };
            painter.rect_filled(r, 0.0, color);
            if r.width() > 50.0 {
                painter.text(r.center(), Align2::CENTER_CENTER, &names[i], FontId::proportional(12.0), Color32::WHITE);
            }
        }
        // Black gaps and chapters.
        for &(s, e) in &self.plan.blacks {
            if e < from || s > to {
                continue;
            }
            let (x0, x1) = (x_of(s.max(from)), x_of(e.min(to)).max(x_of(s.max(from)) + 2.0));
            painter.rect_filled(
                Rect::from_min_max(pos2(x0, bar.bottom() - 8.0), pos2(x1, bar.bottom())),
                0.0,
                Color32::from_rgb(10, 10, 10),
            );
        }
        for &c in &self.plan.chapters {
            if (from..=to).contains(&c) {
                let x = x_of(c);
                painter.line_segment(
                    [pos2(x, bar.top()), pos2(x, bar.top() + 6.0)],
                    Stroke::new(1.0, Color32::LIGHT_GRAY),
                );
            }
        }
        // Breaks.
        let cuts = self.plan.cuts();
        for (i, &c) in cuts.iter().enumerate() {
            if !(from..=to).contains(&c) {
                continue;
            }
            let x = x_of(c);
            let selected = self.selected == Some(i);
            let color = if selected { Color32::from_rgb(255, 150, 0) } else { Color32::from_rgb(240, 210, 40) };
            painter.line_segment(
                [pos2(x, rect.top()), pos2(x, rect.bottom())],
                Stroke::new(if selected { 3.0 } else { 2.0 }, color),
            );
            painter.add(egui::Shape::convex_polygon(
                vec![pos2(x - 6.0, rect.top()), pos2(x + 6.0, rect.top()), pos2(x, rect.top() + 9.0)],
                color,
                Stroke::NONE,
            ));
        }
        // Playhead, and the time under the pointer.
        if (from..=to).contains(&self.playhead) {
            let x = x_of(self.playhead);
            painter.line_segment([pos2(x, rect.top()), pos2(x, rect.bottom())], Stroke::new(1.5, Color32::WHITE));
        }
        if let Some(pos) = resp.hover_pos() {
            painter.line_segment(
                [pos2(pos.x, rect.top()), pos2(pos.x, rect.bottom())],
                Stroke::new(1.0, Color32::from_white_alpha(80)),
            );
            painter.text(
                pos2(pos.x + 4.0, bar.top() - 2.0),
                Align2::LEFT_BOTTOM,
                review::timestamp(t_of(pos.x)),
                FontId::monospace(11.0),
                Color32::WHITE,
            );
        }

        // Interaction.
        let near_cut = |x: f32| {
            cuts.iter()
                .enumerate()
                .filter(|(_, c)| (from..=to).contains(*c))
                .map(|(i, &c)| (i, (x_of(c) - x).abs()))
                .filter(|(_, d)| *d <= GRAB)
                .min_by(|a, b| a.1.total_cmp(&b.1))
                .map(|(i, _)| i)
        };
        if resp.drag_started()
            && let Some(pos) = resp.interact_pointer_pos()
        {
            self.dragging = near_cut(pos.x);
            if self.dragging.is_some() {
                self.selected = self.dragging;
            }
            if close_up {
                self.frozen_from = Some(from);
            }
        }
        if resp.dragged()
            && let Some(pos) = resp.interact_pointer_pos()
        {
            let t = t_of(pos.x.clamp(rect.left(), rect.right()));
            match self.dragging {
                Some(i) => {
                    review::move_cut(&mut self.plan.parts, i, t);
                    self.playhead = self.plan.parts[i].end;
                    self.edited = true;
                }
                None => self.playhead = t,
            }
        }
        if resp.drag_stopped() {
            self.dragging = None;
            self.frozen_from = None;
        }
        if resp.clicked()
            && let Some(pos) = resp.interact_pointer_pos()
        {
            match near_cut(pos.x) {
                Some(i) => {
                    self.selected = Some(i);
                    self.playhead = cuts[i];
                }
                None => {
                    self.selected = None;
                    self.playhead = t_of(pos.x);
                }
            }
        }
    }
}
