#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, channel};
use std::sync::{Arc, Mutex};

use discreep::disc::{self, DiscScan};
use discreep::films::{self, Film};
use discreep::library;
use discreep::pipeline::{
    self, CdPlan, CdScan, CdTrackPlan, DiscKind, Event, Options, PendingName, RipItem, Target, Tools,
};
use discreep::review::{self, SplitPlan};
use discreep::{dvdcss, split, tools};

mod review_ui;
use eframe::egui;

fn main() -> eframe::Result<()> {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default().with_inner_size([1100.0, 760.0]).with_min_inner_size([800.0, 500.0]),
        ..Default::default()
    };
    eframe::run_native("DISCReep", options, Box::new(|cc| Ok(Box::new(App::new(cc)))))
}

#[derive(serde::Serialize, serde::Deserialize, Clone)]
#[serde(default)]
struct Settings {
    drive: String,
    library_root: String,
    libdvdcss: String,
    ffmpeg_dir: String,
    english_only: bool,
    keep_stream: bool,
    eject_when_done: bool,
    typical_episode_minutes: f64,
    /// Rip every disc as soon as it's inserted, with names worked out from the disc.
    auto_rip: bool,
    disc_kind: DiscKind,
    /// The drive's CD read offset in samples, once AccurateRip has revealed it.
    cd_read_offset: Option<i32>,
    /// Read CD tracks AccurateRip can't vouch for twice and compare.
    cd_secure: bool,
    /// Keep the combined video after splitting episodes, for Review episodes.
    keep_for_review: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            drive: tools::default_drive(),
            library_root: tools::default_library(),
            libdvdcss: String::new(),
            ffmpeg_dir: String::new(),
            english_only: true,
            keep_stream: false,
            eject_when_done: true,
            typical_episode_minutes: 0.0,
            auto_rip: true,
            disc_kind: DiscKind::Auto,
            cd_read_offset: None,
            cd_secure: true,
            keep_for_review: true,
        }
    }
}

#[derive(PartialEq, Clone, Copy)]
enum Mode {
    Movie,
    Tv,
    /// Film or TV decided after ripping, from the video itself.
    Auto,
}

#[derive(Clone)]
struct Row {
    selected: bool,
    /// 0 = work it out from the disc.
    episodes: usize,
}

/// An audio CD on screen: the names to file it under, editable before ripping.
struct CdView {
    scan: CdScan,
    artist: String,
    album: String,
    year: String,
    disc: u32,
    discs: u32,
    titles: Vec<String>,
    track_artists: Vec<String>,
    selected: Vec<bool>,
}

impl CdView {
    fn new(scan: CdScan) -> Self {
        let n = scan.toc.audio_tracks().len();
        let r = scan.release.clone();
        let artist = r.as_ref().map_or("Unknown Artist".into(), |r| r.artist.clone());
        let titles = (0..n)
            .map(|i| {
                r.as_ref().and_then(|r| r.tracks.get(i)).map_or(format!("Track {:02}", i + 1), |t| t.title.clone())
            })
            .collect();
        let track_artists = (0..n)
            .map(|i| r.as_ref().and_then(|r| r.tracks.get(i)).map_or(artist.clone(), |t| t.artist.clone()))
            .collect();
        Self {
            album: r
                .as_ref()
                .map_or_else(|| format!("Audio CD {}", &scan.toc.musicbrainz_id()[..8]), |r| r.album.clone()),
            year: r.as_ref().and_then(|r| r.year.clone()).unwrap_or_default(),
            disc: r.as_ref().map_or(1, |r| r.disc),
            discs: r.as_ref().map_or(1, |r| r.discs),
            artist,
            titles,
            track_artists,
            selected: vec![true; n],
            scan,
        }
    }

    fn plan(&self) -> Result<CdPlan, String> {
        if self.artist.trim().is_empty() || self.album.trim().is_empty() {
            return Err("Enter the artist and album".into());
        }
        let tracks: Vec<CdTrackPlan> = self
            .scan
            .toc
            .audio_tracks()
            .into_iter()
            .enumerate()
            .filter(|(i, _)| self.selected[*i])
            .map(|(i, t)| CdTrackPlan {
                track: t.clone(),
                title: self.titles[i].trim().to_string(),
                artist: self.track_artists[i].trim().to_string(),
            })
            .collect();
        if tracks.is_empty() {
            return Err("Tick at least one track".into());
        }
        Ok(CdPlan {
            label: format!("{} - {}", self.artist.trim(), self.album.trim()),
            artist: self.artist.trim().into(),
            album: self.album.trim().into(),
            year: Some(self.year.trim().to_string()).filter(|y| !y.is_empty()),
            disc: self.disc,
            discs: self.discs.max(self.disc),
            release_id: self.scan.release.as_ref().map(|r| r.id.clone()),
            tracks,
            toc: self.scan.toc.clone(),
            read_offset: None,
            secure: true,
        })
    }
}

/// Which disc is in the drive, kept current by a background thread (the query can block
/// for seconds while a disc spins up).
#[derive(Default)]
struct DriveWatch {
    drive: String,
    disc: Option<String>,
}

struct App {
    settings: Settings,
    drives: Vec<String>,
    scan: Option<DiscScan>,
    rows: Vec<Row>,
    feature: Option<usize>,
    mode: Mode,
    movie_title: String,
    movie_year: String,
    show: String,
    season: u32,
    first_episode: u32,
    rx: Option<Receiver<Event>>,
    cancel: Arc<AtomicBool>,
    busy: bool,
    progress: f32,
    status: String,
    log: Vec<String>,
    last_result: Option<(bool, String)>,
    watch: Arc<Mutex<DriveWatch>>,
    cd: Option<CdView>,
    /// The disc auto-rip last started on, so it isn't ripped twice.
    handled: Option<String>,
    auto_pending: bool,
    /// The name the running rip will file under; kept in step with the fields above.
    pending: PendingName,
    /// The disc's label was a placeholder and nobody has named it yet: the rip waits.
    name_needed: bool,
    /// Wikidata's answer for the film's year, while it is being looked up.
    film_lookup: Option<Receiver<Result<Vec<Film>, String>>>,
    suggestions: Vec<Film>,
    /// The disc's IFO fingerprint, to remember its name by once ripped.
    fingerprint: String,
    /// The episode-break editor, when open.
    review: Option<review_ui::Review>,
    /// Splits in staging waiting for review.
    pending_reviews: Vec<SplitPlan>,
    /// The running job is a re-cut (not a rip).
    recutting: bool,
    /// ...after which the review is finished and its kept video deleted.
    finish_after_recut: bool,
}

/// Look `name` up on Wikidata off the UI thread; the answer arrives on the receiver.
fn spawn_film_lookup(name: String, minutes: f64, mastered: Option<u32>) -> Receiver<Result<Vec<Film>, String>> {
    let (tx, rx) = channel();
    std::thread::spawn(move || {
        let found =
            films::search(&name).map(|f| films::rank(f, &name, minutes, mastered)).map_err(|e| format!("{e:#}"));
        let _ = tx.send(found);
    });
    rx
}

impl App {
    fn new(cc: &eframe::CreationContext<'_>) -> Self {
        let settings: Settings = cc.storage.and_then(|s| eframe::get_value(s, eframe::APP_KEY)).unwrap_or_default();
        let watch = Arc::new(Mutex::new(DriveWatch { drive: settings.drive.clone(), disc: None }));
        let w = watch.clone();
        let wake = cc.egui_ctx.clone();
        std::thread::spawn(move || {
            loop {
                let drive = w.lock().map(|g| g.drive.clone()).unwrap_or_default();
                let disc = tools::disc_identity(&drive);
                if let Ok(mut g) = w.lock()
                    && g.disc != disc
                {
                    g.disc = disc;
                    // Wake the app even if its window is minimized or behind others.
                    wake.request_repaint();
                }
                std::thread::sleep(std::time::Duration::from_secs(3));
            }
        });
        let mut app = Self {
            settings,
            drives: tools::optical_drives(),
            scan: None,
            rows: vec![],
            feature: None,
            mode: Mode::Movie,
            movie_title: String::new(),
            movie_year: String::new(),
            show: String::new(),
            season: 1,
            first_episode: 1,
            rx: None,
            cancel: Arc::new(AtomicBool::new(false)),
            busy: false,
            progress: 0.0,
            status: "Insert a disc and press Scan.".into(),
            log: vec![],
            last_result: None,
            watch,
            cd: None,
            handled: None,
            auto_pending: false,
            pending: PendingName::default(),
            name_needed: false,
            film_lookup: None,
            suggestions: vec![],
            fingerprint: String::new(),
            review: None,
            pending_reviews: vec![],
            recutting: false,
            finish_after_recut: false,
        };
        app.refresh_reviews();
        app
    }

    /// Auto-rip: a disc we haven't handled yet has appeared -> scan it; `on_scanned` rips it.
    fn auto_rip_tick(&mut self) {
        let disc = match self.watch.lock() {
            Ok(mut g) => {
                g.drive = self.settings.drive.clone();
                g.disc.clone()
            }
            Err(_) => return,
        };
        if !self.settings.auto_rip || self.busy {
            return;
        }
        match disc {
            None => self.handled = None,
            Some(id) if self.handled.as_ref() != Some(&id) => {
                self.handled = Some(id.clone());
                self.log.push(format!("Disc inserted ({id}) - scanning and ripping automatically"));
                self.auto_pending = true;
                self.start_scan();
            }
            _ => {}
        }
    }

    fn tools(&self) -> Result<Tools, String> {
        let opt = |s: &str| (!s.trim().is_empty()).then(|| PathBuf::from(s.trim()));
        let css = dvdcss::find_library(opt(&self.settings.libdvdcss).as_deref())
            .ok_or(format!("{} not found - set its path under Settings", dvdcss::DLL_NAME))?;
        let ffdir = opt(&self.settings.ffmpeg_dir);
        let ffmpeg = tools::locate(ffdir.as_deref(), &tools::exe("ffmpeg"))
            .ok_or("ffmpeg not found - set its folder under Settings")?;
        let ffprobe = tools::locate(ffdir.as_deref(), &tools::exe("ffprobe"))
            .ok_or("ffprobe not found - set its folder under Settings")?;
        Ok(Tools { libdvdcss: css, ffmpeg, ffprobe })
    }

    fn start_scan(&mut self) {
        let tools = match self.tools() {
            Ok(t) => t,
            Err(e) => return self.status = e,
        };
        let (tx, rx) = channel();
        let (drive, kind) = (self.settings.drive.clone(), self.settings.disc_kind);
        self.rx = Some(rx);
        self.busy = true;
        self.scan = None;
        self.cd = None;
        self.last_result = None;
        std::thread::spawn(move || pipeline::run_scan(tools, drive, kind, tx));
    }

    fn start_rip(&mut self) {
        let Some(scan) = self.scan.clone() else { return };
        let tools = match self.tools() {
            Ok(t) => t,
            Err(e) => return self.status = e,
        };
        let items = match self.build_items() {
            Ok(i) => i,
            Err(e) => return self.status = e,
        };
        // A fresh slot per rip, filled now if the name is known and later if it isn't.
        self.pending = PendingName::default();
        self.sync_pending_name();
        let options = Options {
            english_only: self.settings.english_only,
            keep_stream: self.settings.keep_stream,
            eject_when_done: self.settings.eject_when_done,
            keep_for_review: self.settings.keep_for_review,
            name: Some(self.pending.clone()),
        };
        let (tx, rx) = channel();
        self.cancel = Arc::new(AtomicBool::new(false));
        let cancel = self.cancel.clone();
        let (drive, root) = (self.settings.drive.clone(), PathBuf::from(&self.settings.library_root));
        self.rx = Some(rx);
        self.busy = true;
        self.last_result = None;
        std::thread::spawn(move || pipeline::run_rip(tools, drive, root, scan, items, options, tx, cancel));
    }

    fn start_cd_rip(&mut self) {
        let Some(cd) = &self.cd else { return };
        let tools = match self.tools() {
            Ok(t) => t,
            Err(e) => return self.status = e,
        };
        let mut plan = match cd.plan() {
            Ok(p) => p,
            Err(e) => return self.status = e,
        };
        plan.read_offset = self.settings.cd_read_offset;
        plan.secure = self.settings.cd_secure;
        let options = Options {
            english_only: self.settings.english_only,
            keep_stream: self.settings.keep_stream,
            eject_when_done: self.settings.eject_when_done,
            keep_for_review: false,
            name: None,
        };
        let (tx, rx) = channel();
        self.cancel = Arc::new(AtomicBool::new(false));
        let cancel = self.cancel.clone();
        let (drive, root) = (self.settings.drive.clone(), PathBuf::from(&self.settings.library_root));
        self.rx = Some(rx);
        self.busy = true;
        self.last_result = None;
        std::thread::spawn(move || pipeline::run_cd_rip(tools, drive, root, plan, options, tx, cancel));
    }

    fn on_cd_scanned(&mut self, scan: CdScan) {
        self.scan = None;
        self.cd = Some(CdView::new(scan));
        if std::mem::take(&mut self.auto_pending) {
            if self.cd.as_ref().is_some_and(|c| c.scan.release.is_none()) {
                self.log
                    .push("Auto-rip paused: MusicBrainz has no names for this CD - fill them in and press Rip".into());
                return;
            }
            self.start_cd_rip();
            if !self.busy {
                self.log.push(format!("Auto-rip could not start: {}", self.status));
            }
        }
    }

    fn cd_panel(&mut self, ui: &mut egui::Ui) {
        let busy = self.busy;
        let root = PathBuf::from(&self.settings.library_root);
        let mut rip = false;
        let Some(cd) = self.cd.as_mut() else { return };
        let tracks: Vec<discreep::cd::Track> = cd.scan.toc.audio_tracks().into_iter().cloned().collect();
        ui.horizontal(|ui| {
            ui.strong("Audio CD");
            ui.label(format!("· {} tracks, {:.0} min", tracks.len(), cd.scan.toc.seconds() / 60.0));
            if cd.scan.release.is_some() {
                ui.label("· names from MusicBrainz");
            }
        });
        if let Some(note) = &cd.scan.note {
            ui.colored_label(egui::Color32::from_rgb(200, 120, 40), note);
        }
        ui.add_space(4.0);
        ui.horizontal(|ui| {
            ui.label("Artist");
            ui.add_sized([260.0, 20.0], egui::TextEdit::singleline(&mut cd.artist));
            ui.label("Album");
            ui.add_sized([300.0, 20.0], egui::TextEdit::singleline(&mut cd.album));
            ui.label("Year");
            ui.add_sized([50.0, 20.0], egui::TextEdit::singleline(&mut cd.year));
            ui.label("Disc");
            ui.add(egui::DragValue::new(&mut cd.disc).range(1..=20));
            ui.label("of");
            ui.add(egui::DragValue::new(&mut cd.discs).range(1..=20));
        });
        ui.add_space(4.0);
        egui::ScrollArea::vertical().max_height(330.0).show(ui, |ui| {
            egui::Grid::new("cd_tracks").striped(true).spacing([12.0, 3.0]).show(ui, |ui| {
                for h in ["Rip", "#", "Length", "Title", "Artist"] {
                    ui.strong(h);
                }
                ui.end_row();
                for (i, t) in tracks.iter().enumerate() {
                    ui.checkbox(&mut cd.selected[i], "");
                    ui.label(format!("{:02}", t.number));
                    let secs = t.seconds().round() as u64;
                    ui.label(format!("{}:{:02}", secs / 60, secs % 60));
                    // add_sized: inside a grid a plain text box shrinks to the column.
                    ui.add_sized([380.0, 20.0], egui::TextEdit::singleline(&mut cd.titles[i]));
                    ui.add_sized([220.0, 20.0], egui::TextEdit::singleline(&mut cd.track_artists[i]));
                    ui.end_row();
                }
            });
        });
        ui.add_space(6.0);
        if let Some(i) = cd.selected.iter().position(|s| *s) {
            let p =
                library::track_path(&root, &cd.artist, &cd.album, cd.disc, cd.discs, tracks[i].number, &cd.titles[i]);
            ui.small(format!("→ {}  (lossless FLAC, tagged, cover as folder.jpg)", p.display()));
        }
        ui.add_space(6.0);
        let ready = !busy && cd.selected.iter().any(|s| *s);
        if ui.add_enabled(ready, egui::Button::new(egui::RichText::new("  Rip CD  ").size(18.0))).clicked() {
            rip = true;
        }
        if rip {
            self.start_cd_rip();
        }
    }

    fn build_items(&self) -> Result<Vec<RipItem>, String> {
        match self.mode {
            Mode::Movie => {
                let index = self.rows.iter().position(|r| r.selected).ok_or("Select the title set to rip")?;
                let name = self.movie_title.trim();
                if name.is_empty() && !self.name_needed {
                    return Err("Enter the film's title".into());
                }
                let title = match self.movie_year.trim() {
                    "" => name.to_string(),
                    y => format!("{name} ({y})"),
                };
                Ok(vec![RipItem { title_set: index, target: Target::Movie { title } }])
            }
            Mode::Tv => {
                if self.show.trim().is_empty() && !self.name_needed {
                    return Err("Enter the show's name".into());
                }
                // Numbering runs on from one title set to the next inside the pipeline.
                let items: Vec<RipItem> = self
                    .rows
                    .iter()
                    .enumerate()
                    .filter(|(_, r)| r.selected)
                    .map(|(i, r)| RipItem {
                        title_set: i,
                        target: Target::Episodes {
                            show: self.show.trim().into(),
                            season: self.season,
                            first_episode: self.first_episode,
                            count: r.episodes,
                        },
                    })
                    .collect();
                if items.is_empty() { Err("Tick the title sets that hold episodes".into()) } else { Ok(items) }
            }
            Mode::Auto => {
                let index = self.rows.iter().position(|r| r.selected).ok_or("Select the title set to rip")?;
                if self.show.trim().is_empty() && !self.name_needed {
                    return Err("Enter a name".into());
                }
                Ok(vec![RipItem {
                    title_set: index,
                    target: Target::Auto {
                        name: self.show.trim().into(),
                        season: self.season,
                        first_episode: self.first_episode,
                    },
                }])
            }
        }
    }

    /// The name the disc will be filed under, from the fields: `Title (Year)` for a film.
    fn current_name(&self) -> String {
        match self.mode {
            Mode::Movie => match (self.movie_title.trim(), self.movie_year.trim()) {
                (t, "") => t.to_string(),
                (t, y) => format!("{t} ({y})"),
            },
            Mode::Tv | Mode::Auto => self.show.trim().to_string(),
        }
    }

    /// Hand the current name to the running rip - unless the disc still needs naming, in
    /// which case the rip waits for it.
    fn sync_pending_name(&self) {
        let name = self.current_name();
        self.pending.set((!self.name_needed && !name.is_empty()).then_some(name));
    }

    /// Wikidata's answer arrived: take the film it is sure of, otherwise offer the candidates.
    fn poll_film_lookup(&mut self) {
        let Some(rx) = &self.film_lookup else { return };
        let Ok(found) = rx.try_recv() else { return };
        self.film_lookup = None;
        let minutes = self.feature.and_then(|f| self.scan.as_ref().map(|s| s.title_sets[f].duration() / 60.0));
        match found {
            Ok(ranked) => {
                let sure = minutes.and_then(|m| films::confident(&ranked, &self.movie_title, m));
                match sure {
                    Some(f) if self.movie_year.trim().is_empty() => {
                        self.log.push(format!("Wikidata: {} - filing under that", f.folder_name()));
                        self.movie_title = f.title.clone();
                        self.movie_year = f.year.map(|y| y.to_string()).unwrap_or_default();
                    }
                    _ if ranked.is_empty() => self.log.push("Wikidata: no film by that name".into()),
                    _ => self.log.push(format!(
                        "Wikidata: not sure which film - candidates: {}",
                        ranked.iter().take(4).map(Film::folder_name).collect::<Vec<_>>().join(", ")
                    )),
                }
                self.suggestions = ranked.into_iter().take(6).collect();
            }
            Err(e) => self.log.push(format!("Wikidata lookup failed: {e}")),
        }
    }

    fn look_up_film(&mut self) {
        let Some(scan) = &self.scan else { return };
        let minutes = self.feature.map_or(0.0, |f| scan.title_sets[f].duration() / 60.0);
        let mastered = scan.identity.created.as_deref().and_then(|d| d.get(..4)?.parse().ok());
        self.suggestions.clear();
        self.film_lookup = Some(spawn_film_lookup(self.movie_title.trim().to_string(), minutes, mastered));
    }

    fn on_scanned(&mut self, scan: DiscScan) {
        self.cd = None;
        self.suggestions.clear();
        self.film_lookup = None;
        self.fingerprint = scan.identity.fingerprint.clone();
        self.feature = disc::choose_feature(&scan.title_sets);
        self.rows =
            (0..scan.title_sets.len()).map(|i| Row { selected: Some(i) == self.feature, episodes: 0 }).collect();
        // The ISO label, unless it's a placeholder ("DVD_VIDEO") and the UDF names do better.
        let best = scan.identity.best_name().unwrap_or_else(|| scan.label.clone());
        let label = library::parse_label(&best);
        self.name_needed = library::is_generic_name(&label.name);
        self.movie_title = label.name.clone();
        self.show = label.name.clone();
        self.movie_year.clear();
        self.season = label.season.unwrap_or(1);
        let root = PathBuf::from(&self.settings.library_root);
        if let Some(existing) = library::match_show(&root, &self.show) {
            if existing != self.show {
                self.log
                    .push(format!("Label reads \"{}\" - matched to \"{existing}\" already in the library", self.show));
            }
            self.show = existing;
        }
        if label.season.is_none() && label.disc.is_some() {
            self.season = library::infer_season(&root, &self.show, label.disc);
            if library::latest_season(&root, &self.show).is_some() {
                self.log.push(format!(
                    "Label numbers the disc ({}) but not the series - filing as season {}",
                    label.disc.unwrap_or(0),
                    self.season
                ));
            }
        }
        self.first_episode = library::next_episode(&root, &self.show, self.season);

        // Film unless the disc says otherwise:
        // * three or more similar-length titles -> one episode each (TV);
        // * the feature lists its episodes as separate program chains -> TV;
        // * the label numbers a series or a disc -> decide from the video after ripping.
        self.mode = Mode::Movie;
        if let Some(f) = self.feature {
            let main = scan.title_sets[f].duration();
            let similar = |d: f64| main > 0.0 && (d - main).abs() < main * 0.15;
            // Decoys don't count: Disney discs repeat the film in a dozen scrambled copies.
            let real = disc::genuine(&scan.title_sets);
            let episodes = |i: usize| real[i] && similar(scan.title_sets[i].duration());
            let decoys = real.iter().filter(|r| !**r).count();
            if decoys > 0 {
                self.log.push(format!("{decoys} decoy title set(s) ignored (copy protection)"));
            }
            if (0..scan.title_sets.len()).filter(|&i| episodes(i)).count() >= 3 {
                self.mode = Mode::Tv;
                for (i, row) in self.rows.iter_mut().enumerate() {
                    row.selected = episodes(i);
                }
            } else if scan.title_sets[f].episode_lengths().len() >= 2 || label.season.is_some() {
                self.mode = Mode::Tv;
            } else if label.disc.is_some() {
                self.mode = Mode::Auto;
            }
        }
        let root = PathBuf::from(&self.settings.library_root);
        let known = library::recall_disc(&root, &self.fingerprint);
        if let Some(k) = &known {
            self.log.push(format!("Recognised this disc (fingerprint {}): {}", self.fingerprint, k.name));
            self.name_needed = false;
            if k.kind == "show" {
                self.mode = Mode::Tv;
                self.show = k.name.clone();
                self.season = k.season.unwrap_or(self.season);
                self.first_episode = library::next_episode(&root, &self.show, self.season);
            } else {
                self.mode = Mode::Movie;
                let (title, year) = match k.name.rsplit_once(" (") {
                    Some((t, y)) if y.len() == 5 && y.ends_with(')') => (t.to_string(), y[..4].to_string()),
                    _ => (k.name.clone(), String::new()),
                };
                self.movie_title = title;
                self.movie_year = year;
            }
        } else if self.name_needed {
            self.movie_title.clear();
            self.show.clear();
            self.log.push(
                "This disc's label is a placeholder - type the film's name (it can rip meanwhile and waits before filing)"
                    .into(),
            );
        }
        self.scan = Some(scan);
        if known.is_none() && !self.name_needed && self.mode == Mode::Movie {
            self.look_up_film();
        }

        if std::mem::take(&mut self.auto_pending) {
            self.start_rip();
            if !self.busy {
                self.log.push(format!("Auto-rip could not start: {}", self.status));
            }
        }
    }

    fn staging(&self) -> PathBuf {
        PathBuf::from(&self.settings.library_root).join(".discreep-staging")
    }

    fn refresh_reviews(&mut self) {
        self.pending_reviews = review::pending(&self.staging());
    }

    fn open_review(&mut self, plan: SplitPlan) {
        match self.tools() {
            Ok(t) => self.review = Some(review_ui::Review::new(plan, t.ffmpeg)),
            Err(e) => self.status = e,
        }
    }

    fn start_recut(&mut self, finish: bool) {
        let Some(r) = &self.review else { return };
        let tools = match self.tools() {
            Ok(t) => t,
            Err(e) => return self.status = e,
        };
        let plan = r.plan.clone();
        if let Err(e) = plan.save() {
            return self.status = format!("{e:#}");
        }
        let (tx, rx) = channel();
        self.cancel = Arc::new(AtomicBool::new(false));
        let cancel = self.cancel.clone();
        self.rx = Some(rx);
        self.busy = true;
        self.recutting = true;
        self.finish_after_recut = finish;
        self.last_result = None;
        std::thread::spawn(move || pipeline::run_resplit(tools, plan, tx, cancel));
    }

    fn review_panel(&mut self, ui: &mut egui::Ui) {
        let busy = self.busy;
        let Some(r) = &mut self.review else { return };
        let action = egui::ScrollArea::vertical().show(ui, |ui| r.ui(ui, busy)).inner;
        match action {
            review_ui::Action::None => {}
            review_ui::Action::Finish { recut: true } => self.start_recut(true),
            review_ui::Action::Finish { recut: false } => self.finish_review(),
            review_ui::Action::Later => self.review = None,
        }
    }

    /// The open review's breaks are right: delete its kept video, close it, and open the
    /// next one waiting, if any.
    fn finish_review(&mut self) {
        if let Some(r) = self.review.take() {
            r.plan.discard();
            self.log.push(format!("{} season {}: episode breaks done, kept video deleted", r.plan.show, r.plan.season));
        }
        self.refresh_reviews();
        if !self.busy
            && let Some(next) = self.pending_reviews.first().cloned()
        {
            self.open_review(next);
        }
    }

    fn poll(&mut self) {
        let Some(rx) = &self.rx else { return };
        let mut finished = false;
        let mut scanned = None;
        let mut cd_scanned = None;
        let mut finish_review = false;
        while let Ok(ev) = rx.try_recv() {
            match ev {
                Event::Log(l) => self.log.push(l),
                Event::Progress { fraction, label } => {
                    self.progress = fraction;
                    self.status = label;
                }
                Event::Scanned(s) => scanned = Some(s),
                Event::CdScanned(c) => cd_scanned = Some(c),
                Event::DriveOffset(o) => self.settings.cd_read_offset = Some(o),
                Event::Done { ok, summary } => {
                    if std::mem::take(&mut self.recutting) {
                        if let Some(r) = &mut self.review
                            && let Ok(plan) = SplitPlan::load(&SplitPlan::file_for(&r.plan.source))
                        {
                            r.reload(plan);
                        }
                        finish_review = ok && std::mem::take(&mut self.finish_after_recut);
                    } else if ok && self.scan.is_some() && !summary.starts_with("Scan") && !self.fingerprint.is_empty()
                    {
                        let disc = library::KnownDisc {
                            kind: if self.mode == Mode::Movie { "movie" } else { "show" }.into(),
                            name: self.current_name(),
                            season: (self.mode != Mode::Movie).then_some(self.season),
                        };
                        library::remember_disc(&PathBuf::from(&self.settings.library_root), &self.fingerprint, disc);
                    }
                    self.status = if ok { "Done.".into() } else { "Failed - see the log.".into() };
                    self.log.push(summary.clone());
                    self.last_result = Some((ok, summary));
                    finished = true;
                }
            }
        }
        if finished {
            self.busy = false;
            self.rx = None;
            self.progress = 0.0;
            let before: Vec<PathBuf> = self.pending_reviews.iter().map(|p| p.source.clone()).collect();
            self.refresh_reviews();
            if finish_review {
                self.finish_review();
            } else if self.review.is_none()
                && let Some(new) = self.pending_reviews.iter().find(|p| !before.contains(&p.source)).cloned()
            {
                // A split just finished that the titles and credits couldn't confirm: show it.
                self.open_review(new);
            }
        }
        match (scanned, cd_scanned) {
            (Some(s), _) => self.on_scanned(s),
            (None, Some(c)) => self.on_cd_scanned(c),
            (None, None) if finished => self.auto_pending = false,
            _ => {}
        }
    }

    fn title_table(&mut self, ui: &mut egui::Ui, scan: &DiscScan) {
        egui::ScrollArea::vertical().max_height(260.0).show(ui, |ui| {
            egui::Grid::new("titles").striped(true).spacing([14.0, 4.0]).show(ui, |ui| {
                for h in [
                    "Rip",
                    "Title set",
                    "Parts",
                    "Size",
                    "Length",
                    "Aspect",
                    "Mbit/s",
                    "Audio",
                    "Subtitles",
                    "Chapters",
                ] {
                    ui.strong(h);
                }
                if self.mode == Mode::Tv {
                    ui.strong("Episodes");
                }
                ui.end_row();
                let real = disc::genuine(&scan.title_sets);
                let copies = disc::decoy_copies(&scan.title_sets);
                for (i, t) in scan.title_sets.iter().enumerate() {
                    match self.mode {
                        Mode::Movie | Mode::Auto => {
                            if ui.radio(self.rows[i].selected, "").clicked() {
                                for (j, r) in self.rows.iter_mut().enumerate() {
                                    r.selected = j == i;
                                }
                            }
                        }
                        Mode::Tv => {
                            ui.checkbox(&mut self.rows[i].selected, "");
                        }
                    }
                    let mut name = t.name();
                    if Some(i) == self.feature {
                        name += "  ★";
                    }
                    ui.label(name).on_hover_text("★ = picked as the main feature");
                    ui.label(t.vobs.len().to_string());
                    ui.label(format!("{:.2} GB", t.size_bytes() as f64 / 1e9));
                    ui.label(format!("{:.0} min", t.duration() / 60.0));
                    ui.label(if t.info.widescreen { "16:9" } else { "4:3" });
                    let rate = disc::bitrate_mbps(t).map_or("-".into(), |r| format!("{r:.1}"));
                    if real[i] {
                        ui.label(rate);
                    } else {
                        let why = if copies[i] {
                            "Same video as another title set, played in a scrambled order - a copy-protection decoy"
                        } else {
                            "Far too little data for its stated length - probably a fake title used as copy protection"
                        };
                        ui.colored_label(egui::Color32::from_rgb(200, 120, 40), format!("{rate} decoy"))
                            .on_hover_text(why);
                    }
                    let langs = |v: Vec<(usize, Option<String>)>| {
                        v.into_iter().map(|(_, l)| l.unwrap_or_else(|| "?".into())).collect::<Vec<_>>().join(" ")
                    };
                    ui.label(langs(t.info.audio_languages()));
                    ui.label(langs(t.info.subtitle_languages()));
                    ui.label(t.chapters().len().to_string());
                    if self.mode == Mode::Tv {
                        let row = &mut self.rows[i];
                        ui.add_enabled(
                            row.selected,
                            egui::DragValue::new(&mut row.episodes)
                                .range(0..=30)
                                .custom_formatter(|n, _| if n == 0.0 { "auto".into() } else { format!("{n}") }),
                        )
                        .on_hover_text("auto = from the disc's episode chains, or long black gaps in the video");
                    }
                    ui.end_row();
                }
            });
        });
    }
}

impl eframe::App for App {
    fn save(&mut self, storage: &mut dyn eframe::Storage) {
        eframe::set_value(storage, eframe::APP_KEY, &self.settings);
    }

    /// Runs before every frame and also while the window is minimized or hidden (`ui` does
    /// not), so a disc inserted with the window out of sight is still picked up and ripped.
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.poll();
        self.poll_film_lookup();
        if self.busy {
            self.sync_pending_name();
        }
        self.auto_rip_tick();
        if self.busy {
            ctx.request_repaint_after(std::time::Duration::from_millis(200));
        } else if self.settings.auto_rip {
            ctx.request_repaint_after(std::time::Duration::from_secs(1));
        }
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        egui::Panel::top("top").show(ui, |ui| {
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                ui.heading("DISCReep");
                ui.separator();
                ui.label("Drive");
                egui::ComboBox::from_id_salt("drive").selected_text(self.settings.drive.clone()).show_ui(ui, |ui| {
                    for d in &self.drives {
                        ui.selectable_value(&mut self.settings.drive, d.clone(), d);
                    }
                });
                if ui.button("⟳").on_hover_text("Refresh drive list").clicked() {
                    self.drives = tools::optical_drives();
                }
                ui.label("Disc");
                let kind_name = |k: DiscKind| match k {
                    DiscKind::Auto => "Auto-detect",
                    DiscKind::Dvd => "DVD",
                    DiscKind::Cd => "Audio CD",
                };
                egui::ComboBox::from_id_salt("disc_kind").selected_text(kind_name(self.settings.disc_kind)).show_ui(ui, |ui| {
                    for k in [DiscKind::Auto, DiscKind::Dvd, DiscKind::Cd] {
                        ui.selectable_value(&mut self.settings.disc_kind, k, kind_name(k));
                    }
                })
                .response
                .on_hover_text("Auto-detect reads the disc's table of contents: audio tracks mean a CD, anything else a DVD");
                if ui.add_enabled(!self.busy, egui::Button::new("Scan disc")).clicked() {
                    self.start_scan();
                }
                if ui.add_enabled(!self.busy, egui::Button::new("Eject")).clicked() {
                    tools::eject(&self.settings.drive);
                }
                ui.checkbox(&mut self.settings.auto_rip, "Auto-rip")
                    .on_hover_text("Rip each disc as soon as it's inserted, then eject. Names come from the disc label; logs go to <library>\\.discreep-logs");
                ui.separator();
                ui.label("Library");
                ui.add(egui::TextEdit::singleline(&mut self.settings.library_root).desired_width(220.0));
                if ui.button("Browse…").clicked()
                    && let Some(p) = rfd::FileDialog::new().pick_folder() {
                        self.settings.library_root = p.display().to_string();
                    }
            });
            ui.add_space(4.0);
            egui::CollapsingHeader::new("Settings").show(ui, |ui| {
                egui::Grid::new("settings").num_columns(2).show(ui, |ui| {
                    ui.label(dvdcss::DLL_NAME);
                    ui.add(egui::TextEdit::singleline(&mut self.settings.libdvdcss).hint_text("auto: vendor\\ or PATH").desired_width(400.0));
                    ui.end_row();
                    ui.label("ffmpeg folder");
                    ui.add(egui::TextEdit::singleline(&mut self.settings.ffmpeg_dir).hint_text("auto: vendor\\ffmpeg\\bin or PATH").desired_width(400.0));
                    ui.end_row();
                    ui.label("Detected");
                    ui.label(match self.tools() {
                        Ok(t) => format!("✔ {}  |  {}", t.libdvdcss.display(), t.ffmpeg.display()),
                        Err(e) => format!("✘ {e}"),
                    });
                    ui.end_row();
                });
                ui.checkbox(&mut self.settings.english_only, "English only - English audio and subtitles (forced subs included); other dubs and subtitle languages are dropped");
                ui.checkbox(&mut self.settings.keep_stream, "Keep the decrypted stream after remuxing (always kept if a remux fails)");
                ui.checkbox(&mut self.settings.keep_for_review, "When episode breaks can't be confirmed by the recurring titles and credits, keep the combined video so they can be checked and re-cut");
                ui.checkbox(&mut self.settings.eject_when_done, "Eject the disc when finished");
                ui.checkbox(&mut self.settings.cd_secure, "CD secure mode - read tracks AccurateRip can't vouch for twice and compare");
                ui.horizontal(|ui| {
                    ui.label("CD drive read offset:");
                    match self.settings.cd_read_offset {
                        Some(o) => {
                            ui.label(format!("{o:+} samples (detected from AccurateRip)"));
                            if ui.small_button("Re-detect").clicked() {
                                self.settings.cd_read_offset = None;
                            }
                        }
                        None => {
                            ui.label("not known yet - detected automatically on the next CD AccurateRip knows");
                        }
                    }
                });
            });
            ui.add_space(4.0);
        });

        egui::Panel::bottom("bottom").resizable(true).default_size(200.0).show(ui, |ui| {
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                let width = (ui.available_width() - 90.0).max(100.0);
                ui.add(egui::ProgressBar::new(self.progress).desired_width(width).text(self.status.clone()));
                if ui.add_enabled(self.busy, egui::Button::new("Cancel")).clicked() {
                    self.cancel.store(true, Ordering::Relaxed);
                }
            });
            if let Some((ok, summary)) = &self.last_result {
                let color =
                    if *ok { egui::Color32::from_rgb(60, 160, 80) } else { egui::Color32::from_rgb(200, 70, 60) };
                ui.colored_label(color, summary.lines().last().unwrap_or(""));
            }
            ui.separator();
            egui::ScrollArea::vertical().stick_to_bottom(true).auto_shrink([false, false]).show(ui, |ui| {
                for line in &self.log {
                    ui.monospace(line);
                }
            });
        });

        egui::CentralPanel::default().show(ui, |ui| {
            if self.review.is_some() {
                self.review_panel(ui);
                return;
            }
            if let Some(plan) = self.pending_reviews.first().cloned() {
                let more = self.pending_reviews.len() - 1;
                egui::Frame::new().fill(egui::Color32::from_rgb(70, 55, 15)).inner_margin(6.0).corner_radius(4.0).show(ui, |ui| {
                    ui.horizontal(|ui| {
                        let unsure = plan.cuts().iter().filter(|&&c| plan.evidence(c).is_none()).count();
                        ui.label(format!(
                            "⚠ {} season {}: {unsure} episode break(s) worth a quick look{}",
                            plan.show,
                            plan.season,
                            if more > 0 { format!(" (and {more} more disc(s))") } else { String::new() }
                        ));
                        if ui.button("Check now").clicked() {
                            self.open_review(plan);
                        }
                    });
                });
                ui.add_space(4.0);
            }
            if self.cd.is_some() {
                self.cd_panel(ui);
                return;
            }
            let Some(scan) = self.scan.clone() else {
                ui.centered_and_justified(|ui| ui.label(self.status.clone()));
                return;
            };
            ui.horizontal(|ui| {
                ui.strong(scan.label.clone());
                ui.label(if scan.encrypted { "· CSS encrypted" } else { "· not encrypted" });
            });
            ui.add_space(4.0);
            if self.name_needed {
                ui.colored_label(
                    egui::Color32::from_rgb(220, 140, 40),
                    "⚠ This disc's label doesn't say what it is. Type the name below and press \"Use this name\" - a rip already running waits for it before filing.",
                );
                ui.horizontal(|ui| {
                    let ready = !library::is_generic_name(&self.current_name());
                    if ui.add_enabled(ready, egui::Button::new("Use this name")).clicked() {
                        self.name_needed = false;
                        if self.mode == Mode::Movie && self.movie_year.trim().is_empty() {
                            self.look_up_film();
                        }
                    }
                });
            }
            self.title_table(ui, &scan);
            ui.add_space(10.0);
            ui.horizontal(|ui| {
                ui.selectable_value(&mut self.mode, Mode::Movie, "🎬 Film");
                ui.selectable_value(&mut self.mode, Mode::Tv, "📺 TV episodes");
                ui.selectable_value(&mut self.mode, Mode::Auto, "✨ Decide after ripping");
            });
            ui.add_space(4.0);
            let root = PathBuf::from(&self.settings.library_root);
            match self.mode {
                Mode::Movie => {
                    ui.horizontal(|ui| {
                        ui.label("Title");
                        ui.add(egui::TextEdit::singleline(&mut self.movie_title).desired_width(320.0));
                        ui.label("Year");
                        ui.add(egui::TextEdit::singleline(&mut self.movie_year).desired_width(60.0).hint_text("2004"));
                    });
                    ui.horizontal(|ui| {
                        if self.film_lookup.is_some() {
                            ui.spinner();
                            ui.small("Looking the year up on Wikidata…");
                        } else if ui
                            .add_enabled(!self.movie_title.trim().is_empty(), egui::Button::new("Find year"))
                            .on_hover_text("Search Wikidata for films of this name; the disc's running time picks between them")
                            .clicked()
                        {
                            self.look_up_film();
                        }
                        let mut picked = None;
                        for f in &self.suggestions {
                            let mins = f.minutes.map(|m| format!(", {m:.0} min")).unwrap_or_default();
                            if ui.small_button(f.folder_name()).on_hover_text(format!("Wikidata{mins}")).clicked() {
                                picked = Some(f.clone());
                            }
                        }
                        if let Some(f) = picked {
                            self.movie_title = f.title;
                            self.movie_year = f.year.map(|y| y.to_string()).unwrap_or_default();
                            self.name_needed = false;
                        }
                    });
                    if self.movie_year.trim().is_empty() {
                        ui.small("Jellyfin matches films on the year - add it if you can.");
                    }
                    let title = format!("{} ({})", self.movie_title.trim(), self.movie_year.trim());
                    ui.small(format!("→ {}", library::movie_path(&root, &title).display()));
                }
                Mode::Tv => {
                    ui.horizontal(|ui| {
                        ui.label("Show");
                        ui.add(egui::TextEdit::singleline(&mut self.show).desired_width(260.0));
                        ui.label("Season");
                        if ui.add(egui::DragValue::new(&mut self.season).range(0..=99)).changed() {
                            // Carry on from what this season already has, never over it.
                            self.first_episode = library::next_episode(&root, &self.show, self.season);
                        }
                        ui.label("First episode on this disc");
                        ui.add(egui::DragValue::new(&mut self.first_episode).range(1..=999));
                    });
                    ui.horizontal(|ui| {
                        ui.label("Typical episode length (min)");
                        ui.add(egui::DragValue::new(&mut self.settings.typical_episode_minutes).range(0.0..=120.0));
                        if ui.button("Guess episodes per title").clicked() {
                            for (row, t) in self.rows.iter_mut().zip(&scan.title_sets) {
                                if row.selected {
                                    row.episodes =
                                        split::guess_episodes(t.duration(), self.settings.typical_episode_minutes);
                                }
                            }
                        }
                    });
                    ui.small("Episodes set to auto are found from the disc's episode chains or long black gaps; anything that isn't episode-length goes to extras.");
                    let first_path = library::episode_path(&root, &self.show, self.season, self.first_episode);
                    ui.small(format!("→ from E{:02}, e.g. {}", self.first_episode, first_path.display()));
                }
                Mode::Auto => {
                    ui.horizontal(|ui| {
                        ui.label("Name");
                        ui.add(egui::TextEdit::singleline(&mut self.show).desired_width(260.0));
                        ui.label("Season if TV");
                        if ui.add(egui::DragValue::new(&mut self.season).range(0..=99)).changed() {
                            // Carry on from what this season already has, never over it.
                            self.first_episode = library::next_episode(&root, &self.show, self.season);
                        }
                        ui.label("First episode");
                        ui.add(egui::DragValue::new(&mut self.first_episode).range(1..=999));
                    });
                    ui.small("Filed as TV if the video splits into three or more matching episodes, otherwise as a film.");
                }
            }
            ui.add_space(8.0);
            let ready = !self.busy && self.rows.iter().any(|r| r.selected);
            if ui.add_enabled(ready, egui::Button::new(egui::RichText::new("  Rip  ").size(18.0))).clicked() {
                self.start_rip();
            }
        });
    }
}
