//! The episode-break review screen, for the splits the automatic detection wasn't sure
//! of. One overview of the whole disc (episodes, the recurring titles and credits, every
//! break marked confirmed or not), then the selected break up close: a filmstrip to drag
//! it along and the last frame of one episode beside the first of the next.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::mpsc::{Receiver, Sender, channel};

use discreep::media;
use discreep::repeats::Kind;
use discreep::review::{self, SplitPlan};
use eframe::egui::{self, Align2, Color32, FontId, Rect, Sense, Stroke, pos2, vec2};

/// Frame widths: filmstrip thumbnails, the frames either side of a break, the playhead.
const THUMB_W: u32 = 128;
const SIDE_W: u32 = 400;
/// Textures kept at once; the oldest are dropped (and fetched again if needed).
const CACHE: usize = 300;
/// Pixels from a break within which a click or drag picks it up, and from a black gap's
/// end or a chapter within which a dragged break snaps to it.
const GRAB: f32 = 8.0;

const CONFIRMED: Color32 = Color32::from_rgb(90, 200, 110);
const UNSURE: Color32 = Color32::from_rgb(245, 180, 40);
const SELECTED: Color32 = Color32::WHITE;
const OPENING: Color32 = Color32::from_rgb(70, 190, 120);
const CREDITS: Color32 = Color32::from_rgb(170, 110, 220);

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
    /// The breaks are right: re-cut first if they were changed, then delete the kept video.
    Finish {
        recut: bool,
    },
    /// Keep the video and come back to this later.
    Later,
}

pub struct Review {
    pub plan: SplitPlan,
    /// The plan has changes not yet cut.
    pub edited: bool,
    /// Where the frame preview is when no break is selected.
    playhead: f64,
    selected: Option<usize>,
    dragging: Option<usize>,
    /// The close-up's left edge, frozen while dragging in it so the view doesn't slide
    /// under the pointer.
    frozen_from: Option<f64>,
    /// Seconds the close-up shows; the mouse wheel zooms it.
    span: f64,
    frames: Frames,
}

impl Review {
    pub fn new(plan: SplitPlan, ffmpeg: PathBuf) -> Self {
        let aspect = if plan.widescreen { 9.0 / 16.0 } else { 3.0 / 4.0 };
        let frames = Frames::new(ffmpeg, plan.source.clone(), aspect);
        let cuts = plan.cuts();
        // Start on the first break nothing confirms - that's the one worth looking at.
        let first = cuts.iter().position(|&c| plan.evidence(c).is_none()).or((!cuts.is_empty()).then_some(0));
        Self {
            edited: false,
            playhead: first.map_or(0.0, |i| cuts[i]),
            selected: first,
            dragging: None,
            frozen_from: None,
            span: 60.0,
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

    fn select(&mut self, i: usize) {
        if let Some(at) = self.cut_at(i) {
            self.selected = Some(i);
            self.playhead = at;
        }
    }

    fn move_selected(&mut self, to: f64) {
        if let Some(i) = self.selected {
            review::move_cut(&mut self.plan.parts, i, to);
            self.playhead = self.plan.parts[i].end;
            self.edited = true;
        }
    }

    fn add_break(&mut self, at: f64) {
        if let Some(i) = review::add_cut(&mut self.plan.parts, at) {
            self.select(i);
            self.edited = true;
        }
    }

    fn remove_selected(&mut self) {
        if let Some(i) = self.selected.take() {
            review::remove_cut(&mut self.plan.parts, i);
            self.edited = true;
            let n = self.plan.cuts().len();
            if n > 0 {
                self.select(i.min(n - 1));
            }
        }
    }

    fn keyboard(&mut self, ui: &egui::Ui) {
        if ui.ctx().memory(|m| m.focused().is_some()) {
            return;
        }
        let (left, right, up, down, delete, m) = ui.input(|i| {
            (
                i.key_pressed(egui::Key::ArrowLeft),
                i.key_pressed(egui::Key::ArrowRight),
                i.key_pressed(egui::Key::ArrowUp),
                i.key_pressed(egui::Key::ArrowDown),
                i.key_pressed(egui::Key::Delete),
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
        let by = if left {
            -step
        } else if right {
            step
        } else {
            0.0
        };
        if by != 0.0 {
            match self.selected.and_then(|i| self.cut_at(i)) {
                Some(at) => self.move_selected(at + by),
                None => self.playhead = (self.playhead + by).clamp(0.0, self.plan.total),
            }
        }
        let n = self.plan.cuts().len();
        if up && n > 0 {
            self.select(self.selected.map_or(0, |i| i.saturating_sub(1)));
        }
        if down && n > 0 {
            self.select(self.selected.map_or(0, |i| (i + 1).min(n - 1)));
        }
        if delete {
            self.remove_selected();
        }
    }

    pub fn ui(&mut self, ui: &mut egui::Ui, busy: bool) -> Action {
        let mut action = Action::None;
        self.frames.receive(ui.ctx());
        self.keyboard(ui);
        let cuts = self.plan.cuts();
        let unsure = cuts.iter().filter(|&&c| self.plan.evidence(c).is_none()).count();
        let episodes = self.plan.parts.iter().filter(|p| p.episode).count();

        ui.horizontal(|ui| {
            ui.heading(&self.plan.show);
            ui.label("season");
            self.edited |= ui.add(egui::DragValue::new(&mut self.plan.season).range(0..=99)).changed();
            ui.label("from episode");
            self.edited |= ui.add(egui::DragValue::new(&mut self.plan.first_episode).range(1..=999)).changed();
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui
                    .button("Later")
                    .on_hover_text("Keep the video; this opens again next time DISCReep starts")
                    .clicked()
                {
                    action = Action::Later;
                }
                let (label, tip) = if self.edited {
                    (
                        "✂ Apply and finish",
                        "Re-cut the episodes with these breaks (about a minute), then delete the kept video",
                    )
                } else {
                    ("✔ Looks right", "The episodes are fine as they are: delete the kept video")
                };
                let size = std::fs::metadata(&self.plan.source).map_or(0.0, |m| m.len() as f64 / 1e9);
                if ui
                    .add_enabled(!busy, egui::Button::new(egui::RichText::new(label).strong()))
                    .on_hover_text(format!("{tip} ({size:.1} GB)"))
                    .clicked()
                {
                    action = Action::Finish { recut: self.edited };
                }
            });
        });
        ui.label(match (cuts.len(), unsure) {
            (0, _) => format!("No breaks - the whole video is one {}.", if episodes == 1 { "episode" } else { "extra" }),
            (n, 0) => format!("{episodes} episodes. All {n} breaks sit on the recurring titles or credits."),
            (n, u) => format!(
                "{episodes} episodes. {u} of {n} break(s) found from black gaps alone (marked ⚠) - check they fall between episodes."
            ),
        });
        ui.add_space(6.0);

        self.overview(ui);
        ui.add_space(10.0);

        if let Some(i) = self.selected
            && let Some(at) = self.cut_at(i)
        {
            let names = self.plan.names();
            ui.horizontal(|ui| {
                if ui.add_enabled(i > 0, egui::Button::new("◀")).on_hover_text("Previous break (↑)").clicked() {
                    self.select(i - 1);
                }
                ui.strong(format!("Break {} of {}", i + 1, cuts.len()));
                if ui.add_enabled(i + 1 < cuts.len(), egui::Button::new("▶")).on_hover_text("Next break (↓)").clicked()
                {
                    self.select(i + 1);
                }
                ui.label(format!("{} → {}  at {}", names[i], names[i + 1], review::timestamp(at)));
                match self.plan.evidence(at) {
                    Some(why) => ui.colored_label(CONFIRMED, format!("✔ {why}")),
                    None => ui.colored_label(UNSURE, "⚠ black gap only"),
                };
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.button("Remove break").on_hover_text("Join these two parts (Delete)").clicked() {
                        self.remove_selected();
                    }
                });
            });
        } else {
            ui.horizontal(|ui| {
                ui.strong(format!("At {}", review::timestamp(self.playhead)));
                if ui.button("Add a break here").clicked() {
                    self.add_break(self.playhead);
                }
            });
        }
        let span = self.span.min(self.plan.total);
        let centre = self.selected.and_then(|i| self.cut_at(i)).unwrap_or(self.playhead);
        let from = self.frozen_from.unwrap_or_else(|| (centre - span / 2.0).clamp(0.0, self.plan.total - span));
        self.close_up(ui, from, from + span);
        ui.add_space(6.0);

        ui.horizontal_top(|ui| match self.selected.and_then(|i| self.cut_at(i)) {
            Some(at) => {
                let names = self.plan.names();
                let i = self.selected.unwrap_or(0);
                self.frame(ui, (at - 0.5).max(0.0), &format!("Last of {}", names[i]));
                self.frame(ui, at + 0.2, &format!("First of {}", names[i + 1]));
            }
            None => self.frame(ui, self.playhead, &review::timestamp(self.playhead)),
        });
        ui.small(
            "Drag a break to move it (it snaps to black gaps; hold Alt not to) · ←/→ nudge 1 s, Shift 0.1 s, Ctrl 10 s · \
             double-click to add a break · mouse wheel over the close-up zooms",
        );
        ui.add_space(6.0);
        self.parts_list(ui);
        action
    }

    fn frame(&mut self, ui: &mut egui::Ui, at: f64, caption: &str) {
        let size = vec2(SIDE_W as f32, self.frames.height(SIDE_W) as f32);
        ui.vertical(|ui| {
            ui.small(caption);
            match self.frames.get(at, SIDE_W) {
                Some(tex) => {
                    ui.add(egui::Image::new(&tex).fit_to_exact_size(size));
                }
                None => {
                    let (rect, _) = ui.allocate_exact_size(size, Sense::hover());
                    ui.painter().rect_filled(rect, 2.0, Color32::from_gray(30));
                    ui.ctx().request_repaint_after(std::time::Duration::from_millis(100));
                }
            }
        });
    }

    fn parts_list(&mut self, ui: &mut egui::Ui) {
        let names = self.plan.names();
        let mut toggle = None;
        let mut go = None;
        egui::CollapsingHeader::new(format!("Files ({})", names.len())).default_open(false).show(ui, |ui| {
            egui::Grid::new("review_parts").striped(true).spacing([16.0, 3.0]).show(ui, |ui| {
                for (i, p) in self.plan.parts.iter().enumerate() {
                    ui.label(&names[i]);
                    if ui.link(review::timestamp(p.start)).on_hover_text("Go to its start").clicked() {
                        go = Some(i);
                    }
                    ui.label(format!("{:.1} min", (p.end - p.start) / 60.0));
                    let mut extra = !p.episode;
                    if ui
                        .checkbox(&mut extra, "extra")
                        .on_hover_text("File this part under extras, not as an episode")
                        .changed()
                    {
                        toggle = Some(i);
                    }
                    ui.end_row();
                }
            });
        });
        if let Some(i) = toggle {
            self.plan.parts[i].episode = !self.plan.parts[i].episode;
            self.edited = true;
        }
        match go {
            Some(0) => {
                self.selected = None;
                self.playhead = 0.0;
            }
            Some(i) => self.select(i - 1),
            None => {}
        }
    }

    /// Where a break dragged to `t` lands: the end of a black gap or a chapter within
    /// `GRAB` pixels, else `t`.
    fn snapped(&self, t: f64, secs_per_px: f64) -> f64 {
        review::snap(t, &self.plan.blacks, &self.plan.chapters, secs_per_px * GRAB as f64).unwrap_or(t)
    }

    fn overview(&mut self, ui: &mut egui::Ui) {
        let total = self.plan.total;
        let strip_h = 44.0;
        let bar_h = 22.0;
        let (rect, resp) = ui.allocate_exact_size(vec2(ui.available_width(), strip_h + bar_h + 8.0), Sense::click());
        let painter = ui.painter_at(rect);
        let x_of = |t: f64| rect.left() + (t / total.max(0.001)) as f32 * rect.width();
        let t_of = |x: f32| (((x - rect.left()) / rect.width()) as f64 * total).clamp(0.0, total);
        self.filmstrip(&painter, Rect::from_min_size(rect.min, vec2(rect.width(), strip_h)), 0.0, total);
        let bar = Rect::from_min_size(pos2(rect.left(), rect.top() + strip_h), vec2(rect.width(), bar_h));
        self.parts_bar(&painter, bar, 0.0, total);
        let cuts = self.plan.cuts();
        for (i, &c) in cuts.iter().enumerate() {
            let x = x_of(c);
            let color = if self.selected == Some(i) {
                SELECTED
            } else if self.plan.evidence(c).is_some() {
                CONFIRMED
            } else {
                UNSURE
            };
            painter.line_segment([pos2(x, rect.top()), pos2(x, bar.bottom())], Stroke::new(2.0, color));
            painter.add(egui::Shape::convex_polygon(
                vec![pos2(x - 6.0, rect.bottom()), pos2(x + 6.0, rect.bottom()), pos2(x, bar.bottom())],
                color,
                Stroke::NONE,
            ));
        }
        if resp.double_clicked()
            && let Some(p) = resp.interact_pointer_pos()
        {
            self.add_break(t_of(p.x));
        } else if resp.clicked()
            && let Some(p) = resp.interact_pointer_pos()
        {
            // Pick the nearest break; with none near, look at that moment instead.
            let near = cuts
                .iter()
                .enumerate()
                .map(|(i, &c)| (i, (x_of(c) - p.x).abs()))
                .min_by(|a, b| a.1.total_cmp(&b.1))
                .filter(|(_, d)| *d <= GRAB * 2.0);
            match near {
                Some((i, _)) => self.select(i),
                None => {
                    self.selected = None;
                    self.playhead = t_of(p.x);
                }
            }
        }
        resp.on_hover_text("Click a break to look at it · double-click to add one");
    }

    /// A filmstrip over `[from, to]` on a fixed grid, so frames are reused as a view slides.
    fn filmstrip(&mut self, painter: &egui::Painter, rect: Rect, from: f64, to: f64) {
        let span = (to - from).max(0.001);
        let total = self.plan.total;
        let thumb_w = rect.height() / self.frames.aspect as f32;
        let count = (rect.width() / thumb_w).floor().max(1.0) as usize;
        let step = span / count as f64;
        let first = (from / step).floor() as i64;
        let cell_w = rect.width() / count as f32;
        painter.rect_filled(rect, 0.0, Color32::from_gray(20));
        for k in first..=first + count as i64 + 1 {
            let t = (k as f64 + 0.5) * step;
            if t < 0.0 || t > total {
                continue;
            }
            let x = rect.left() + ((t - from) / span) as f32 * rect.width();
            let cell = Rect::from_center_size(pos2(x, rect.center().y), vec2(cell_w - 2.0, rect.height() - 2.0));
            if let Some(tex) = self.frames.get(t, THUMB_W) {
                painter.image(tex.id(), cell, Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)), Color32::WHITE);
            }
        }
    }

    /// Episodes and extras, with the recurring titles and credits and the black gaps.
    fn parts_bar(&self, painter: &egui::Painter, bar: Rect, from: f64, to: f64) {
        let span = (to - from).max(0.001);
        let x_of = |t: f64| bar.left() + ((t.clamp(from, to) - from) / span) as f32 * bar.width();
        let names = self.plan.names();
        for (i, p) in self.plan.parts.iter().enumerate() {
            if p.end < from || p.start > to {
                continue;
            }
            let r = Rect::from_min_max(pos2(x_of(p.start), bar.top()), pos2(x_of(p.end), bar.bottom()));
            let color = match (p.episode, i % 2) {
                (true, 0) => Color32::from_rgb(45, 95, 170),
                (true, _) => Color32::from_rgb(60, 120, 200),
                (false, _) => Color32::from_gray(85),
            };
            painter.rect_filled(r, 0.0, color);
            if r.width() > 60.0 {
                painter.text(r.center(), Align2::CENTER_CENTER, &names[i], FontId::proportional(12.0), Color32::WHITE);
            }
        }
        for r in &self.plan.recurring {
            let color = match r.kind {
                Kind::Opening => OPENING,
                Kind::Credits => CREDITS,
                Kind::Other => continue,
            };
            if r.end < from || r.start > to {
                continue;
            }
            let (x0, x1) = (x_of(r.start), x_of(r.end));
            painter.rect_filled(
                Rect::from_min_max(pos2(x0, bar.top()), pos2(x1.max(x0 + 2.0), bar.top() + 5.0)),
                0.0,
                color,
            );
        }
        for &(s, e) in &self.plan.blacks {
            if e < from || s > to {
                continue;
            }
            let (x0, x1) = (x_of(s), x_of(e));
            painter.rect_filled(
                Rect::from_min_max(pos2(x0, bar.bottom() - 5.0), pos2(x1.max(x0 + 1.0), bar.bottom())),
                0.0,
                Color32::BLACK,
            );
        }
    }

    /// The close-up: a filmstrip and the parts over `[from, to]`, with the breaks to drag.
    fn close_up(&mut self, ui: &mut egui::Ui, from: f64, to: f64) {
        let strip_h = self.frames.height(THUMB_W) as f32 * 0.75;
        let bar_h = 24.0;
        let (rect, resp) = ui.allocate_exact_size(vec2(ui.available_width(), strip_h + bar_h), Sense::click_and_drag());
        let painter = ui.painter_at(rect);
        let span = (to - from).max(0.001);
        let total = self.plan.total;
        let x_of = |t: f64| rect.left() + ((t - from) / span) as f32 * rect.width();
        let t_of = |x: f32| (from + ((x - rect.left()) / rect.width()) as f64 * span).clamp(0.0, total);
        let secs_per_px = span / rect.width().max(1.0) as f64;
        self.filmstrip(&painter, Rect::from_min_size(rect.min, vec2(rect.width(), strip_h)), from, to);
        let bar = Rect::from_min_size(pos2(rect.left(), rect.top() + strip_h), vec2(rect.width(), bar_h));
        self.parts_bar(&painter, bar, from, to);

        let cuts = self.plan.cuts();
        for (i, &c) in cuts.iter().enumerate() {
            if !(from..=to).contains(&c) {
                continue;
            }
            let x = x_of(c);
            let color = if self.selected == Some(i) {
                Color32::from_rgb(255, 230, 60)
            } else if self.plan.evidence(c).is_some() {
                CONFIRMED
            } else {
                UNSURE
            };
            painter.line_segment([pos2(x, rect.top()), pos2(x, rect.bottom())], Stroke::new(3.0, color));
            painter.add(egui::Shape::convex_polygon(
                vec![pos2(x - 7.0, rect.top()), pos2(x + 7.0, rect.top()), pos2(x, rect.top() + 10.0)],
                color,
                Stroke::NONE,
            ));
        }
        if self.selected.is_none() && (from..=to).contains(&self.playhead) {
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
            let zoom = ui.input(|i| i.smooth_scroll_delta.y);
            if zoom != 0.0 {
                self.span = (self.span * (1.0 - zoom as f64 / 300.0)).clamp(10.0, 1200.0);
            }
        }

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
            if let Some(i) = self.dragging {
                self.select(i);
            }
            self.frozen_from = Some(from);
        }
        if resp.dragged()
            && let Some(pos) = resp.interact_pointer_pos()
        {
            let t = t_of(pos.x.clamp(rect.left(), rect.right()));
            match self.dragging {
                Some(_) => {
                    let free = ui.input(|i| i.modifiers.alt);
                    self.move_selected(if free { t } else { self.snapped(t, secs_per_px) });
                }
                None => {
                    self.selected = None;
                    self.playhead = t;
                }
            }
        }
        if resp.drag_stopped() {
            self.dragging = None;
            self.frozen_from = None;
        }
        if resp.double_clicked()
            && let Some(pos) = resp.interact_pointer_pos()
        {
            self.add_break(self.snapped(t_of(pos.x), secs_per_px));
        } else if resp.clicked()
            && let Some(pos) = resp.interact_pointer_pos()
        {
            match near_cut(pos.x) {
                Some(i) => self.select(i),
                None => {
                    self.selected = None;
                    self.playhead = t_of(pos.x);
                }
            }
        }
    }
}
