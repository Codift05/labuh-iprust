//! The window: devices on the left, dashboard or photo grid on the right.
//!
//! There is no logic here beyond layout and formatting. Anything that could
//! take time already happened on the worker thread, so every method in this
//! file is cheap enough to run sixty times a second. That is the whole reason
//! the window never freezes: not care taken at each call site, but the fact
//! that nothing slow is reachable from here.

use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::time::Instant;

use eframe::egui;
use labuh_core::format_bytes;
use labuh_core::importer::{HeicMode, ImportOptions, ImportReport, Progress};
use labuh_core::source::SourceEntry;
use labuh_core::thumbs::ThumbnailCache;

use crate::grid::{self, Collection, CollectionEntry, GridState, Tile};
use crate::worker::{DeviceInfo, Request, Update, Worker};

/// What the window currently knows about the device. Updated only from worker
/// messages.
enum Device {
    Looking,
    Connected(Box<DeviceInfo>),
    Disconnected,
    Failed { message: String, next_step: String },
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Tab {
    Dashboard,
    Photos,
}

/// What the photo list is doing.
enum Library {
    Idle,
    Listing,
    Loaded,
}

pub struct LabuhApp {
    worker: Worker,
    device: Device,
    tab: Tab,
    library: Library,
    tiles: Vec<Tile>,
    grid: GridState,
    /// Bumped whenever the selection changes, so the grid knows its cached
    /// row plan is still good but its "select this month" labels are not.
    revision: u64,
    /// Show only what is not yet in the archive.
    hide_archived: bool,
    /// Which collection the grid is showing.
    collection: Collection,
    /// Where imports go, and the folder browser for changing it.
    archive: PathBuf,
    picking_archive: Option<PathBuf>,
    /// The left-hand list, and the counts the toolbar reads.
    ///
    /// Cached rather than recomputed per frame: working it out means a pass
    /// over every tile for every entry, which on a real library is a hundred
    /// thousand checks a frame and cost ten frames a second.
    collection_entries: Vec<CollectionEntry>,
    by_key: HashMap<String, usize>,
    heic: HeicMode,
    /// Set while an import is running; the UI stays live throughout.
    importing: Option<Progress>,
    last_report: Option<Box<ImportReport>>,

    /// When the process entered `main`, for the startup measurement.
    started: Instant,
    first_frame_done: bool,
    measure_startup: bool,
    run_seconds: Option<f64>,
    /// Rolling frame times, so the window can be honest about its own speed.
    frame_times: Vec<f32>,
    show_fps: bool,
    /// Scroll the grid automatically and report frame times. The only way to
    /// measure scrolling honestly without a hand on the mouse.
    measure_scroll: bool,
    /// Guards against printing the measurement twice: closing the window takes
    /// another frame or two, and those frames run `measurement_hooks` again.
    reported: bool,
    content_height: f32,
    /// Thumbnails waiting to become textures.
    ///
    /// Uploading every arrival in one frame is what turns a burst of finished
    /// thumbnails into a visible stutter, so they are spread over frames.
    pending_textures: VecDeque<(String, usize, usize, Vec<u8>)>,
}

impl LabuhApp {
    pub fn new(
        ctx: &egui::Context,
        options: ImportOptions,
        started: Instant,
        measure_startup: bool,
        run_seconds: Option<f64>,
    ) -> Self {
        let archive = options.archive_root.clone();
        Self {
            // Starting the worker here means the probe is already in flight
            // while the first frame draws. The window never waits for it.
            worker: Worker::start(ctx.clone(), options),
            archive,
            picking_archive: None,
            device: Device::Looking,
            tab: if std::env::var_os("LABUH_MEASURE_SCROLL").is_some() {
                Tab::Photos
            } else {
                Tab::Dashboard
            },
            library: Library::Idle,
            tiles: Vec::new(),
            grid: GridState::default(),
            revision: 0,
            hide_archived: false,
            // Measurement only: lets a run start on a chosen collection so
            // video thumbnails can be verified without a hand on the mouse.
            collection: match std::env::var("LABUH_COLLECTION").as_deref() {
                Ok("videos") => Collection::Videos,
                Ok("screenshots") => Collection::Screenshots,
                Ok("photos") => Collection::Photos,
                _ => Collection::Everything,
            },
            collection_entries: Vec::new(),
            by_key: HashMap::new(),
            heic: HeicMode::default(),
            importing: None,
            last_report: None,
            started,
            first_frame_done: false,
            measure_startup,
            run_seconds,
            frame_times: Vec::new(),
            show_fps: std::env::var_os("LABUH_SHOW_FPS").is_some(),
            measure_scroll: std::env::var_os("LABUH_MEASURE_SCROLL").is_some(),
            reported: false,
            content_height: 0.0,
            pending_textures: VecDeque::new(),
        }
    }

    fn absorb(&mut self) {
        for update in self.worker.drain() {
            match update {
                Update::Looking => self.device = Device::Looking,
                Update::Connected(info) => self.device = Device::Connected(info),
                Update::Disconnected => {
                    self.device = Device::Disconnected;
                    self.tiles.clear();
                    self.by_key.clear();
                    self.pending_textures.clear();
                    self.library = Library::Idle;
                }
                Update::Failed { message, next_step } => {
                    self.device = Device::Failed { message, next_step };
                }
                Update::Listing => self.library = Library::Listing,
                Update::Files { entries, archived } => {
                    self.rebuild_tiles(entries, &archived);
                    self.library = Library::Loaded;
                }
                Update::Thumbnail { key, width, height, rgb } => {
                    self.pending_textures.push_back((key, width, height, rgb));
                }
                Update::ThumbnailFailed { key } => {
                    if let Some(&index) = self.by_key.get(&key) {
                        self.tiles[index].failed = true;
                    }
                }
                Update::ImportProgress(progress) => self.importing = Some(progress),
                Update::ImportDone(report) => {
                    self.importing = None;
                    self.last_report = Some(report);
                }
            }
        }
    }

    /// Uploads at most a few thumbnails per frame.
    ///
    /// Converting pixels and handing them to the GPU is cheap once, but a
    /// burst of twenty finishing together is a dropped frame. Spreading them
    /// costs a few milliseconds of latency nobody can see and buys a scroll
    /// that never hitches.
    fn upload_some_textures(&mut self, ctx: &egui::Context) {
        const PER_FRAME: usize = 3;

        for _ in 0..PER_FRAME {
            let Some((key, width, height, rgb)) = self.pending_textures.pop_front() else {
                return;
            };
            if let Some(&index) = self.by_key.get(&key)
                && let Some(texture) = grid::make_texture(ctx, &key, width, height, &rgb)
            {
                self.tiles[index].texture = Some(texture);
            }
        }

        if !self.pending_textures.is_empty() {
            ctx.request_repaint();
        }
    }

    fn rebuild_tiles(&mut self, entries: Vec<SourceEntry>, archived: &std::collections::HashSet<String>) {
        let device_id = match &self.device {
            Device::Connected(info) => info.udid.clone(),
            _ => String::new(),
        };

        self.tiles = entries
            .into_iter()
            .filter(|entry| {
                // Sidecars are not photographs. The real library has 3406 of
                // them; showing them as tiles would bury the pictures.
                labuh_core::thumbs::previewable(&entry.file_name)
                    != labuh_core::thumbs::Previewable::NotMedia
            })
            .map(|entry| {
                let modified = entry
                    .modified
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_secs() as i64)
                    .unwrap_or(0);
                let key = ThumbnailCache::key(&device_id, &entry.path, entry.size, modified);
                let in_archive = archived.contains(&entry.path);
                Tile::new(entry, in_archive, key)
            })
            .collect();

        self.by_key = grid::index_by_key(&self.tiles);
        self.collection_entries = grid::collections(&self.tiles);
        // A new listing invalidates the row plan outright.
        self.grid = GridState::default();
        self.revision += 1;
    }
}

impl eframe::App for LabuhApp {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        self.absorb();
        self.upload_some_textures(&ctx);

        if self.measure_scroll && matches!(self.library, Library::Idle) {
            self.library = Library::Listing;
            self.worker.send(crate::worker::Request::ListFiles);
        }

        if self.show_fps || self.run_seconds.is_some() {
            let dt = ctx.input(|i| i.unstable_dt);
            self.frame_times.push(dt);
            if self.frame_times.len() > 240 {
                self.frame_times.remove(0);
            }
        }

        egui::Panel::left("devices")
            .resizable(false)
            .exact_size(220.0)
            .show(ui, |ui| self.sidebar(ui));

        egui::CentralPanel::default().show(ui, |ui| self.content(ui));
        self.archive_picker(&ctx);

        self.measurement_hooks(&ctx);
    }
}

impl LabuhApp {
    fn measurement_hooks(&mut self, ctx: &egui::Context) {
        if !self.first_frame_done {
            self.first_frame_done = true;
            if self.measure_startup {
                println!(
                    "startup_to_first_frame_ms={:.1}",
                    self.started.elapsed().as_secs_f64() * 1000.0
                );
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            }
        }

        if let Some(limit) = self.run_seconds {
            if self.started.elapsed().as_secs_f64() >= limit && !self.reported {
                self.reported = true;
                // The first frames cover window creation and the compositor's
                // first callback, which can be hundreds of milliseconds and
                // say nothing about scrolling. Reporting them as the worst
                // frame would be a lie about the grid.
                let measured: Vec<f32> =
                    self.frame_times.iter().skip(10).copied().collect();
                if !measured.is_empty() {
                    let mut sorted = measured.clone();
                    sorted.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
                    let median = sorted[sorted.len() / 2];
                    let worst = sorted[sorted.len() - 1];
                    println!("median_frame_ms={:.2}", median * 1000.0);
                    println!("worst_frame_ms={:.2}", worst * 1000.0);
                    println!("median_fps={:.1}", 1.0 / median.max(0.0001));
                    // 16.67 ms is the vsync period itself, so counting
                    // frames "over 16 ms" mostly counts measurement jitter. A
                    // dropped frame is one that missed the next vsync, which
                    // means roughly 25 ms or more.
                    let p95 = sorted[(sorted.len() * 95) / 100];
                    let dropped = measured.iter().filter(|t| **t > 0.025).count();
                    println!("p95_frame_ms={:.2}", p95 * 1000.0);
                    println!(
                        "dropped_frames={dropped} of {} ({:.2}%)",
                        measured.len(),
                        100.0 * dropped as f32 / measured.len() as f32
                    );
                    println!("tiles={}", self.tiles.len());
                    println!(
                        "thumbnails_live={}",
                        self.tiles.iter().filter(|t| t.texture.is_some()).count()
                    );
                    println!("frames_measured={}", measured.len());
                }
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            }
            // A heartbeat so the auto-close check keeps running. Only ever on
            // when measuring; an idle window otherwise repaints on events.
            ctx.request_repaint_after(std::time::Duration::from_millis(16));
        }
    }

    fn sidebar(&mut self, ui: &mut egui::Ui) {
        ui.add_space(8.0);
        ui.heading("Labuh");
        ui.label(egui::RichText::new("iPhone photo archive").small().weak());
        ui.add_space(12.0);
        ui.separator();
        ui.add_space(8.0);

        ui.label(egui::RichText::new("DEVICES").small().weak());
        ui.add_space(4.0);

        match &self.device {
            Device::Connected(info) => {
                let label = info
                    .name
                    .clone()
                    .or_else(|| info.model.clone())
                    .unwrap_or_else(|| "iPhone".to_string());
                ui.label(egui::RichText::new(format!("  {label}")).strong());
                ui.label(egui::RichText::new("  connected over USB").small().weak());
            }
            Device::Looking => {
                ui.spinner();
                ui.label(egui::RichText::new("looking...").small().weak());
            }
            Device::Disconnected => {
                ui.label(egui::RichText::new("  none attached").weak());
            }
            Device::Failed { .. } => {
                ui.label(egui::RichText::new("  unavailable").weak());
            }
        }

        ui.add_space(16.0);
        ui.separator();
        ui.add_space(8.0);

        let connected = matches!(self.device, Device::Connected(_));
        ui.selectable_value(&mut self.tab, Tab::Dashboard, "Device");
        // Photos is unreachable without a device, and a tab that does nothing
        // when clicked is worse than one that is visibly unavailable.
        let photos_clicked = ui
            .add_enabled_ui(connected, |ui| {
                ui.selectable_label(self.tab == Tab::Photos, "Photos").clicked()
            })
            .inner;
        if photos_clicked {
            self.tab = Tab::Photos;
            if matches!(self.library, Library::Idle) {
                self.worker.send(Request::ListFiles);
            }
        }

        ui.add_space(16.0);
        if ui.button("Refresh").clicked() {
            self.library = Library::Idle;
            self.worker.send(Request::Refresh);
        }

        self.destination_row(ui);

        if self.tab == Tab::Photos && matches!(self.library, Library::Loaded) {
            self.collection_list(ui);
        }

        if self.show_fps && !self.frame_times.is_empty() {
            ui.add_space(12.0);
            let recent: f32 =
                self.frame_times.iter().rev().take(60).sum::<f32>() / 60.0_f32.min(self.frame_times.len() as f32);
            ui.label(
                egui::RichText::new(format!("{:.0} fps", 1.0 / recent.max(0.0001)))
                    .small()
                    .weak(),
            );
        }
    }

    /// Where imports land, and how much room is left there.
    ///
    /// Shown rather than hidden in a settings dialog because picking the
    /// wrong disk is the easiest way to get this wrong: the default sits on
    /// the root filesystem, which on a real machine had under two gigabytes
    /// free while the library was thirty.
    fn destination_row(&mut self, ui: &mut egui::Ui) {
        ui.add_space(16.0);
        ui.separator();
        ui.add_space(8.0);
        ui.label(egui::RichText::new("DESTINATION").small().weak());
        ui.add_space(4.0);

        let shown = shorten_path(&self.archive);
        ui.label(egui::RichText::new(shown).monospace().small())
            .on_hover_text(self.archive.display().to_string());

        match free_space(&self.archive) {
            Some(free) => {
                let text = format!("{} free", format_bytes(free));
                // Thirty gigabytes is what a real library needed; anything
                // under that is worth flagging before the import, not during.
                if free < 30_000_000_000 {
                    ui.label(
                        egui::RichText::new(format!("{text} — may not be enough"))
                            .small()
                            .color(ui.visuals().warn_fg_color),
                    );
                } else {
                    ui.label(egui::RichText::new(text).small().weak());
                }
            }
            None => {
                ui.label(egui::RichText::new("free space unknown").small().weak());
            }
        }

        ui.add_space(4.0);
        if ui.button("Change folder").clicked() {
            self.picking_archive = Some(self.archive.clone());
        }
    }

    /// A folder browser, built here rather than pulled in.
    ///
    /// A native dialog would mean a desktop portal or GTK as a dependency,
    /// and the one thing this needs that a native dialog does not show is the
    /// free space on each candidate.
    fn archive_picker(&mut self, ctx: &egui::Context) {
        let Some(mut here) = self.picking_archive.clone() else { return };
        let mut open = true;
        let mut chosen = None;

        egui::Window::new("Choose where imports go")
            .collapsible(false)
            .resizable(true)
            .default_width(520.0)
            .open(&mut open)
            .show(ctx, |ui| {
                ui.label(egui::RichText::new(here.display().to_string()).monospace().small());
                match free_space(&here) {
                    Some(free) => ui.label(format!("{} free here", format_bytes(free))),
                    None => ui.label("free space unknown"),
                };
                ui.add_space(6.0);

                ui.horizontal(|ui| {
                    if ui.button("⬆ Up").clicked()
                        && let Some(parent) = here.parent()
                    {
                        here = parent.to_path_buf();
                    }
                    if ui.button("Home").clicked()
                        && let Some(home) = std::env::var_os("HOME")
                    {
                        here = PathBuf::from(home);
                    }
                });

                ui.add_space(6.0);
                ui.separator();

                egui::ScrollArea::vertical().max_height(300.0).show(ui, |ui| {
                    for entry in subdirectories(&here) {
                        let name = entry
                            .file_name()
                            .map(|n| n.to_string_lossy().into_owned())
                            .unwrap_or_default();
                        if ui.selectable_label(false, format!("📁 {name}")).clicked() {
                            here = entry;
                        }
                    }
                });

                ui.separator();
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    if ui.button("Use this folder").clicked() {
                        chosen = Some(here.join("Foto"));
                    }
                    ui.label(
                        egui::RichText::new("imports go into a Foto folder here")
                            .small()
                            .weak(),
                    );
                });
            });

        if let Some(root) = chosen {
            self.archive = root.clone();
            self.worker.send(Request::SetArchive(root));
            self.library = Library::Idle;
            self.picking_archive = None;
            return;
        }
        self.picking_archive = if open { Some(here) } else { None };
    }

    /// The left-hand list of collections.
    ///
    /// This is what makes the library browsable: pick one and only that is
    /// laid out, instead of scrolling from the first photo to the last.
    fn collection_list(&mut self, ui: &mut egui::Ui) {
        ui.add_space(16.0);
        ui.separator();
        ui.add_space(8.0);
        ui.label(egui::RichText::new("COLLECTIONS").small().weak());
        ui.add_space(4.0);

        let mut chosen = None;

        egui::ScrollArea::vertical()
            .auto_shrink([false, false])
            .show(ui, |ui| {
                let mut months_started = false;
                for entry in &self.collection_entries {
                    // A rule between the fixed entries and the months.
                    if !months_started && matches!(entry.collection, Collection::Month(_, _)) {
                        months_started = true;
                        ui.add_space(6.0);
                        ui.separator();
                        ui.add_space(6.0);
                    }

                    let selected = self.collection == entry.collection;
                    let count = if self.hide_archived { entry.fresh } else { entry.total };
                    let text = format!("{}  ({count})", entry.label);
                    if ui.selectable_label(selected, text).clicked() {
                        chosen = Some(entry.collection);
                    }
                }
            });

        if let Some(collection) = chosen
            && collection != self.collection
        {
            self.collection = collection;
            // A different collection is a different row plan.
            self.revision += 1;
        }
    }

    fn content(&mut self, ui: &mut egui::Ui) {
        match self.tab {
            Tab::Dashboard => self.dashboard_tab(ui),
            Tab::Photos => self.photos_tab(ui),
        }
    }

    fn dashboard_tab(&mut self, ui: &mut egui::Ui) {
        match &self.device {
            Device::Connected(info) => {
                let info = info.clone();
                dashboard(ui, &info);
            }
            Device::Looking => {
                centered(ui, |ui| {
                    ui.spinner();
                    ui.add_space(8.0);
                    ui.label("Looking for an iPhone...");
                });
            }
            Device::Disconnected => {
                EmptyState {
                    headline: "No iPhone attached",
                    steps: &[
                        "Plug the iPhone in with a cable that carries data, not a charge-only cable.",
                        "Unlock the iPhone and keep it unlocked.",
                        "Tap Trust on the iPhone, then enter the passcode.",
                    ],
                    footnote: Some(
                        "Before the first import, check Settings > General > iPhone Storage > \
                         Photos. If that shows only a few GB while you have thousands of photos, \
                         \"Optimize iPhone Storage\" is on and the device holds previews, not \
                         originals.",
                    ),
                }
                .show(ui);
            }
            Device::Failed { message, next_step } => {
                let message = message.clone();
                let next_step = next_step.clone();
                centered(ui, |ui| {
                    ui.heading("Could not read the device");
                    ui.add_space(8.0);
                    ui.label(&message);
                    ui.add_space(12.0);
                    ui.label(egui::RichText::new("What to do next").strong());
                    ui.label(&next_step);
                });
            }
        }
    }

    fn photos_tab(&mut self, ui: &mut egui::Ui) {
        match self.library {
            Library::Idle => {
                centered(ui, |ui| {
                    ui.label("Nothing read from the device yet.");
                    ui.add_space(8.0);
                    if ui.button("Read DCIM").clicked() {
                        self.worker.send(Request::ListFiles);
                    }
                });
                return;
            }
            Library::Listing => {
                centered(ui, |ui| {
                    ui.spinner();
                    ui.add_space(8.0);
                    ui.label("Reading DCIM. For a large library this takes a few seconds.");
                });
                return;
            }
            Library::Loaded => {}
        }

        let busy = self.importing.is_some();
        self.toolbar(ui, busy);
        ui.add_space(6.0);
        ui.separator();
        ui.add_space(6.0);

        // While measuring, sweep the whole library at a steady speed so the
        // frame times describe a real scroll rather than a still picture.
        let forced = if self.measure_scroll && self.content_height > 0.0 {
            let elapsed = self.started.elapsed().as_secs_f32();
            // Speed is tunable so the same build can measure both a fast
            // sweep and a stationary grid filling with thumbnails.
            let speed = std::env::var("LABUH_SCROLL_SPEED")
                .ok()
                .and_then(|v| v.parse::<f32>().ok())
                .unwrap_or(1800.0);
            let sweep = (elapsed - 1.0).max(0.0) * speed;
            Some(sweep % self.content_height.max(1.0))
        } else {
            None
        };

        let outcome = grid::show(
            ui,
            &mut self.grid,
            &mut self.tiles,
            busy,
            self.hide_archived,
            self.collection,
            self.revision,
            forced,
        );
        self.content_height = outcome.content_height;
        for index in outcome.want_thumbnails {
            let tile = &self.tiles[index];
            self.worker.send(Request::Thumbnail {
                key: tile.key.clone(),
                path: tile.entry.path.clone(),
                file_name: tile.entry.file_name.clone(),
            });
        }
    }

    fn toolbar(&mut self, ui: &mut egui::Ui, busy: bool) {
        let (selected, bytes) = grid::selection_summary(&self.tiles);
        // Read from the cached list rather than counting again: the numbers
        // are the same ones the sidebar already worked out.
        let here = self
            .collection_entries
            .iter()
            .find(|e| e.collection == self.collection);
        let (shown, new_count) = here.map_or((0, 0), |e| (e.total, e.fresh));
        let label = grid::collection_label(self.collection);

        ui.horizontal_wrapped(|ui| {
            ui.label(
                egui::RichText::new(format!(
                    "{label}  ·  {shown} items  ·  {new_count} not yet in the archive"
                ))
                .small()
                .weak(),
            );
        });

        ui.add_space(4.0);

        ui.horizontal_wrapped(|ui| {
            if ui.add_enabled(!busy, egui::Button::new("Select all new")).clicked() {
                grid::set_all_selected(&mut self.tiles, true, self.collection);
            }
            if ui.add_enabled(!busy && selected > 0, egui::Button::new("Clear")).clicked() {
                grid::set_all_selected(&mut self.tiles, false, self.collection);
            }

            ui.separator();
            if ui
                .checkbox(&mut self.hide_archived, "Hide what is already in the archive")
                .changed()
            {
                // Hiding a month can empty it, so the plan must be rebuilt.
                self.revision += 1;
            }

            ui.separator();
            ui.label(egui::RichText::new("HEIC").small().weak());
            ui.add_enabled_ui(!busy, |ui| {
                egui::ComboBox::from_id_salt("heic-mode")
                    .selected_text(match self.heic {
                        HeicMode::Original => "keep original",
                        HeicMode::Jpeg => "convert to JPEG",
                        HeicMode::Both => "keep both",
                    })
                    .show_ui(ui, |ui| {
                        ui.selectable_value(&mut self.heic, HeicMode::Both, "keep both");
                        ui.selectable_value(&mut self.heic, HeicMode::Original, "keep original");
                        ui.selectable_value(&mut self.heic, HeicMode::Jpeg, "convert to JPEG");
                    });
            });

            ui.separator();
            let label = if selected == 0 {
                "Import".to_string()
            } else {
                format!("Import {selected} ({})", format_bytes(bytes))
            };
            if ui
                .add_enabled(!busy && selected > 0, egui::Button::new(label))
                .clicked()
            {
                self.last_report = None;
                self.worker.send(Request::Import {
                    selection: grid::selected_paths(&self.tiles),
                    heic: self.heic,
                });
            }
        });

        if let Some(progress) = &self.importing {
            ui.add_space(6.0);
            let fraction = if progress.total == 0 {
                0.0
            } else {
                progress.done as f32 / progress.total as f32
            };
            ui.add(
                egui::ProgressBar::new(fraction)
                    .text(format!(
                        "{} of {}  ·  {}",
                        progress.done,
                        progress.total,
                        format_bytes(progress.bytes_done)
                    ))
                    .desired_width(ui.available_width().min(520.0)),
            );
            ui.label(
                egui::RichText::new(format!("copying {}", progress.current))
                    .small()
                    .weak(),
            );
        }

        if let Some(report) = &self.last_report {
            ui.add_space(6.0);
            ui.label(egui::RichText::new(report.headline()).strong());
            if !report.skipped.is_empty() {
                ui.label(
                    egui::RichText::new(format!(
                        "{} skipped; run `labuh status` to see which and why",
                        report.skipped.len()
                    ))
                    .small()
                    .weak(),
                );
            }
        }
    }
}

struct EmptyState<'a> {
    headline: &'a str,
    steps: &'a [&'a str],
    footnote: Option<&'a str>,
}

impl EmptyState<'_> {
    fn show(&self, ui: &mut egui::Ui) {
        centered(ui, |ui| {
            ui.heading(self.headline);
            ui.add_space(12.0);
            for (n, step) in self.steps.iter().enumerate() {
                ui.label(format!("{}. {step}", n + 1));
                ui.add_space(2.0);
            }
            if let Some(footnote) = self.footnote {
                ui.add_space(16.0);
                ui.separator();
                ui.add_space(8.0);
                ui.label(egui::RichText::new(footnote).small().weak());
            }
        });
    }
}

/// Free bytes on the filesystem holding `path`, walking up to the nearest
/// parent that exists: the archive folder itself may not be created yet.
fn free_space(path: &std::path::Path) -> Option<u64> {
    let mut probe = path;
    loop {
        if probe.exists() {
            break;
        }
        probe = probe.parent()?;
    }
    // -P and --output are mutually exclusive, so take the portable format
    // and read the fourth column. The same mistake once broke the M0 script.
    let output = std::process::Command::new("df").arg("-Pk").arg(probe).output().ok()?;
    let text = String::from_utf8_lossy(&output.stdout);
    let kb: u64 = text.lines().nth(1)?.split_whitespace().nth(3)?.parse().ok()?;
    Some(kb * 1024)
}

/// Directories inside `path`, hidden ones left out, sorted by name.
fn subdirectories(path: &std::path::Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(path) else {
        return Vec::new();
    };
    let mut dirs: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_dir())
        .filter(|p| {
            !p.file_name()
                .map(|n| n.to_string_lossy().starts_with('.'))
                .unwrap_or(true)
        })
        .collect();
    dirs.sort();
    dirs
}

/// Keeps a long path readable in a narrow sidebar by dropping the middle.
fn shorten_path(path: &std::path::Path) -> String {
    let full = path.display().to_string();
    if full.len() <= 30 {
        return full;
    }
    let tail: String = full.chars().rev().take(27).collect::<Vec<_>>().into_iter().rev().collect();
    format!("…{tail}")
}

fn centered(ui: &mut egui::Ui, contents: impl FnOnce(&mut egui::Ui)) {
    ui.vertical_centered(|ui| {
        ui.add_space(60.0);
        ui.allocate_ui_with_layout(
            egui::vec2(460.0, ui.available_height()),
            egui::Layout::top_down(egui::Align::LEFT),
            contents,
        );
    });
}

fn dashboard(ui: &mut egui::Ui, info: &DeviceInfo) {
    ui.add_space(8.0);
    ui.heading(
        info.name
            .clone()
            .or_else(|| info.model.clone())
            .unwrap_or_else(|| "iPhone".to_string()),
    );
    ui.add_space(12.0);

    egui::Grid::new("identity")
        .num_columns(2)
        .spacing([24.0, 6.0])
        .show(ui, |ui| {
            row(ui, "Model", info.model.as_deref());
            row(ui, "iOS", info.ios_version.as_deref());
            row(ui, "Serial", info.serial.as_deref());
            row(ui, "UDID", Some(info.udid.as_str()));
        });

    ui.add_space(20.0);
    ui.label(egui::RichText::new("STORAGE").small().weak());
    ui.add_space(6.0);
    storage_bar(ui, info);

    ui.add_space(20.0);
    ui.label(egui::RichText::new("BATTERY").small().weak());
    ui.add_space(6.0);
    egui::Grid::new("battery")
        .num_columns(2)
        .spacing([24.0, 6.0])
        .show(ui, |ui| {
            match info.battery_percent {
                Some(pct) => row(ui, "Charge", Some(&format!("{pct}%"))),
                None => row(ui, "Charge", None),
            }
            let power = match info.charging {
                Some(true) => Some("charging or plugged in".to_string()),
                Some(false) => Some("on battery".to_string()),
                None => None,
            };
            row(ui, "Power", power.as_deref());
            row(ui, "Cycle count", info.cycle_count.map(|c| c.to_string()).as_deref());
        });

    ui.add_space(10.0);
    match info.estimated_battery_health() {
        Some(health) => {
            ui.horizontal(|ui| {
                ui.label(egui::RichText::new("Battery health").strong());
                ui.label(format!("{health:.0}%"));
            });
            // The brief is explicit: this number is derived from two capacity
            // readings and must never be presented as Apple's own figure.
            ui.label(
                egui::RichText::new(
                    "Estimate, not Apple's official figure. Calculated from the device's \
                     reported full-charge and design capacities.",
                )
                .small()
                .weak(),
            );
        }
        None => {
            ui.label(egui::RichText::new("Battery health").strong());
            ui.label(
                egui::RichText::new(
                    "Cannot be estimated: this iOS version did not report both the \
                     full-charge and design capacities.",
                )
                .small()
                .weak(),
            );
        }
    }
}

/// Storage as a plain bar. The brief rules out a colourful chart, and a bar is
/// also simply the honest shape for one number out of another.
fn storage_bar(ui: &mut egui::Ui, info: &DeviceInfo) {
    match (info.storage_total, info.storage_free) {
        (Some(total), Some(free)) if total > 0 => {
            let used = total.saturating_sub(free);
            let fraction = (used as f32 / total as f32).clamp(0.0, 1.0);
            ui.add(
                egui::ProgressBar::new(fraction)
                    .desired_width(420.0)
                    .text(format!(
                        "{} used of {}",
                        format_bytes(used),
                        format_bytes(total)
                    )),
            );
            ui.label(
                egui::RichText::new(format!("{} free", format_bytes(free)))
                    .small()
                    .weak(),
            );
        }
        _ => {
            ui.label(
                egui::RichText::new("Not reported by this iOS version")
                    .small()
                    .weak(),
            );
        }
    }
}

fn row(ui: &mut egui::Ui, label: &str, value: Option<&str>) {
    ui.label(egui::RichText::new(label).weak());
    match value {
        Some(value) => {
            ui.label(value);
        }
        None => {
            ui.label(egui::RichText::new("not reported").weak().italics());
        }
    }
    ui.end_row();
}

#[cfg(test)]
mod tests {
    use super::*;

    fn info() -> DeviceInfo {
        DeviceInfo {
            udid: "00008110-001234567890ABCD".to_string(),
            name: Some("iPhone".to_string()),
            model: Some("iPhone14,2".to_string()),
            ios_version: Some("18.1".to_string()),
            serial: Some("ABCDEF".to_string()),
            storage_total: Some(128_000_000_000),
            storage_free: Some(45_200_000_000),
            battery_percent: Some(82),
            charging: Some(false),
            cycle_count: Some(412),
            design_capacity: Some(3_200),
            full_charge_capacity: Some(2_880),
        }
    }

    /// Runs the real layout code in a headless egui context and returns every
    /// piece of text it painted.
    ///
    /// This is what makes the window testable without opening one: the
    /// assertions below check what the dashboard actually says, not what we
    /// hope it says.
    fn rendered(build: impl Fn(&mut egui::Ui)) -> String {
        let ctx = egui::Context::default();

        // Two passes on purpose. A `Grid` has to measure its columns before it
        // can place them, so on the first appearance egui discards that pass
        // and asks for another. Collecting from the first pass would therefore
        // see nothing at all.
        let mut text = Vec::new();
        for _ in 0..2 {
            let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
                egui::CentralPanel::default().show(ui, &build);
            });
            // epaint insists its texture deltas are consumed; there is no
            // renderer here, so discard them explicitly rather than panic.
            output.textures_delta.clear();

            text.clear();
            for shape in output.shapes {
                collect_text(&shape.shape, &mut text);
            }
        }
        text.join(" ")
    }

    fn collect_text(shape: &egui::epaint::Shape, out: &mut Vec<String>) {
        match shape {
            egui::epaint::Shape::Text(t) => out.push(t.galley.text().to_string()),
            egui::epaint::Shape::Vec(shapes) => {
                for s in shapes {
                    collect_text(s, out);
                }
            }
            _ => {}
        }
    }

    #[test]
    fn free_space_is_read_from_the_nearest_existing_parent() {
        // The archive folder usually does not exist yet, so the figure has to
        // come from whatever filesystem would hold it.
        let scratch = scratch_dir();
        let missing = scratch.join("not/created/yet/Foto");
        assert!(free_space(&missing).is_some(), "should walk up to a real parent");
        assert!(free_space(std::path::Path::new("/")).unwrap_or(0) > 0);
    }

    #[test]
    fn the_folder_browser_skips_hidden_directories() {
        let scratch = scratch_dir();
        std::fs::create_dir_all(scratch.join("Pictures")).expect("dir");
        std::fs::create_dir_all(scratch.join(".cache")).expect("dir");
        std::fs::write(scratch.join("afile.txt"), b"x").expect("file");

        let names: Vec<String> = subdirectories(&scratch)
            .into_iter()
            .map(|p| p.file_name().unwrap_or_default().to_string_lossy().into_owned())
            .collect();

        assert_eq!(names, ["Pictures"], "hidden dirs and plain files are not folders to pick");
    }

    #[test]
    fn long_destinations_stay_readable_in_a_narrow_sidebar() {
        let short = std::path::Path::new("/home/mip/Foto");
        assert_eq!(shorten_path(short), "/home/mip/Foto");

        let long = std::path::Path::new("/home/mip/Data/Project Startup/somewhere/deep/Foto");
        let shown = shorten_path(long);
        assert!(shown.len() <= 31, "{shown}");
        assert!(shown.ends_with("Foto"), "the end is the part that identifies it: {shown}");
    }

    /// A scratch directory for the two filesystem tests above.
    pub(super) fn scratch_dir() -> std::path::PathBuf {
        use std::sync::atomic::{AtomicU32, Ordering};
        static N: AtomicU32 = AtomicU32::new(0);
        let p = std::env::temp_dir().join(format!(
            "labuh-gui-test-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).expect("scratch");
        p
    }

    #[test]
    fn battery_health_is_always_labelled_an_estimate() {
        let text = rendered(|ui| dashboard(ui, &info()));

        assert!(text.contains("90%"), "health should be 2880/3200: {text}");
        assert!(
            text.contains("Estimate, not Apple's official figure"),
            "the estimate disclaimer is missing: {text}"
        );
    }

    #[test]
    fn a_device_that_reports_no_capacities_says_so_instead_of_guessing() {
        let mut info = info();
        info.full_charge_capacity = None;
        info.cycle_count = None;

        let text = rendered(|ui| dashboard(ui, &info));

        assert!(text.contains("Cannot be estimated"), "{text}");
        assert!(text.contains("not reported"), "cycle count should say so: {text}");
    }

    #[test]
    fn storage_is_shown_as_used_out_of_total() {
        let text = rendered(|ui| storage_bar(ui, &info()));

        assert!(text.contains("82.8 GB used of 128.0 GB"), "{text}");
        assert!(text.contains("45.2 GB free"), "{text}");
    }

    #[test]
    fn storage_that_was_not_reported_is_not_drawn_as_an_empty_bar() {
        let mut info = info();
        info.storage_total = None;
        info.storage_free = None;

        let text = rendered(|ui| storage_bar(ui, &info));

        assert!(text.contains("Not reported by this iOS version"), "{text}");
        assert!(!text.contains("used of"), "no bar should be drawn: {text}");
    }

    #[test]
    fn identity_rows_show_what_is_missing_rather_than_a_blank() {
        let mut info = info();
        info.serial = None;
        info.ios_version = None;

        let text = rendered(|ui| dashboard(ui, &info));

        assert!(text.contains("not reported"), "{text}");
        assert!(text.contains("iPhone14,2"), "what IS known is still shown: {text}");
    }

    #[test]
    fn the_empty_state_tells_the_person_what_to_do() {
        let empty = EmptyState {
            headline: "No iPhone attached",
            steps: &["Plug the iPhone in.", "Unlock it.", "Tap Trust."],
            footnote: Some("Check Optimize iPhone Storage."),
        };

        let text = rendered(|ui| empty.show(ui));

        assert!(text.contains("No iPhone attached"), "{text}");
        assert!(text.contains("1. Plug the iPhone in."), "steps are numbered: {text}");
        assert!(text.contains("Check Optimize iPhone Storage."), "{text}");
    }
}
