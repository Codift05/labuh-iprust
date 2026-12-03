//! The window: devices on the left, dashboard or photo grid on the right.
//!
//! There is no logic here beyond layout and formatting. Anything that could
//! take time already happened on the worker thread, so every method in this
//! file is cheap enough to run sixty times a second. That is the whole reason
//! the window never freezes: not care taken at each call site, but the fact
//! that nothing slow is reachable from here.

use std::collections::{HashMap, VecDeque};
use std::time::Instant;

use eframe::egui;
use labuh_core::format_bytes;
use labuh_core::importer::{HeicMode, ImportOptions, ImportReport, Progress};
use labuh_core::source::SourceEntry;
use labuh_core::thumbs::ThumbnailCache;

use crate::grid::{self, GridState, Tile};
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
        Self {
            // Starting the worker here means the probe is already in flight
            // while the first frame draws. The window never waits for it.
            worker: Worker::start(ctx.clone(), options),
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
        let new_count = self.tiles.iter().filter(|t| !t.in_archive).count();

        ui.horizontal_wrapped(|ui| {
            ui.label(
                egui::RichText::new(format!(
                    "{} items  ·  {new_count} not yet in the archive",
                    self.tiles.len()
                ))
                .small()
                .weak(),
            );
        });

        ui.add_space(4.0);

        ui.horizontal_wrapped(|ui| {
            if ui.add_enabled(!busy, egui::Button::new("Select all new")).clicked() {
                grid::set_all_selected(&mut self.tiles, true);
            }
            if ui.add_enabled(!busy && selected > 0, egui::Button::new("Clear")).clicked() {
                grid::set_all_selected(&mut self.tiles, false);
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
