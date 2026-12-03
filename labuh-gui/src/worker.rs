//! The background thread that talks to the iPhone.
//!
//! This module exists to enforce one binding rule: **the UI thread never
//! touches the iPhone and never decodes an image.** Everything here runs on a
//! separate thread and reports back through a channel. That single rule is
//! what keeps the window from ever freezing, and to the person using it
//! "never freezes" is what smooth means.
//!
//! One thread, not a pool. There is one AFC connection and one USB cable, so
//! fetching in parallel would only make it slower; the parallelism that pays
//! is in the engine's conversion stage, which already has it.
//!
//! Thumbnail requests are deliberately droppable. Scrolling fast asks for
//! hundreds of tiles that leave the screen before their turn comes, so the
//! queue serves the newest first and forgets the oldest.

use std::collections::{HashSet, VecDeque};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::thread::JoinHandle;
use std::time::Duration;

use labuh_core::importer::{HeicMode, ImportOptions, ImportReport, Progress};
use labuh_core::source::SourceEntry;

#[cfg(feature = "device")]
pub use labuh_core::device::DeviceInfo;

/// Stand-in so the GUI still builds and lays out without device support.
#[cfg(not(feature = "device"))]
#[derive(Clone, Debug, Default)]
pub struct DeviceInfo {
    pub udid: String,
    pub name: Option<String>,
    pub model: Option<String>,
    pub ios_version: Option<String>,
    pub serial: Option<String>,
    pub storage_total: Option<u64>,
    pub storage_free: Option<u64>,
    pub battery_percent: Option<u64>,
    pub charging: Option<bool>,
    pub cycle_count: Option<u64>,
    pub design_capacity: Option<u64>,
    pub full_charge_capacity: Option<u64>,
}

#[cfg(not(feature = "device"))]
impl DeviceInfo {
    pub fn estimated_battery_health(&self) -> Option<f64> {
        None
    }
}

/// How often to look for a device when none is attached.
const POLL_INTERVAL: Duration = Duration::from_secs(2);
/// Cap on queued thumbnail work. Past this the oldest requests are dropped,
/// because they are for tiles already scrolled past.
const MAX_PENDING_THUMBS: usize = 240;

#[derive(Debug)]
pub enum Request {
    /// Look for a device now rather than waiting for the next poll.
    Refresh,
    /// Read DCIM and work out what is already in the archive.
    ListFiles,
    Thumbnail { key: String, path: String, file_name: String },
    Import { selection: HashSet<String>, heic: HeicMode },
    /// Point the archive somewhere else and reread what is already in it.
    SetArchive(std::path::PathBuf),
    Stop,
}

#[derive(Debug)]
pub enum Update {
    Looking,
    Connected(Box<DeviceInfo>),
    Disconnected,
    Failed { message: String, next_step: String },
    /// Reading DCIM, which takes a few seconds for a real library.
    Listing,
    Files { entries: Vec<SourceEntry>, archived: HashSet<String> },
    Thumbnail { key: String, width: usize, height: usize, rgb: Vec<u8> },
    ThumbnailFailed { key: String },
    ImportProgress(Progress),
    ImportDone(Box<ImportReport>),
}

/// Handle the UI side holds. Dropping it stops the thread.
pub struct Worker {
    requests: Sender<Request>,
    updates: Receiver<Update>,
    handle: Option<JoinHandle<()>>,
}

impl Worker {
    /// Starts the thread.
    ///
    /// `repaint` is an egui context used only to wake the UI when an update
    /// lands. Nothing is drawn from this thread.
    pub fn start(repaint: eframe::egui::Context, options: ImportOptions) -> Self {
        let (request_tx, request_rx) = channel::<Request>();
        let (update_tx, update_rx) = channel::<Update>();

        let handle = std::thread::Builder::new()
            .name("labuh-device".to_string())
            .spawn(move || run(request_rx, update_tx, repaint, options))
            .ok();

        Self { requests: request_tx, updates: update_rx, handle }
    }

    /// Everything that arrived since the last frame. Never blocks.
    pub fn drain(&self) -> Vec<Update> {
        let mut out = Vec::new();
        // Both error cases mean "nothing more to read": empty now, or the
        // worker has gone. Either way the UI draws what it already has.
        while let Ok(update) = self.updates.try_recv() {
            out.push(update);
        }
        out
    }

    pub fn send(&self, request: Request) {
        let _ = self.requests.send(request);
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        let _ = self.requests.send(Request::Stop);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

// --------------------------------------------------------------- the thread

fn run(
    requests: Receiver<Request>,
    updates: Sender<Update>,
    repaint: eframe::egui::Context,
    options: ImportOptions,
) {
    let mut state = DeviceState::new(options);
    let mut pending: VecDeque<(String, String, String)> = VecDeque::new();

    loop {
        // Block only when there is nothing queued; otherwise keep working.
        let request = if pending.is_empty() {
            match requests.recv_timeout(POLL_INTERVAL) {
                Ok(request) => Some(request),
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => None,
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return,
            }
        } else {
            match requests.try_recv() {
                Ok(request) => Some(request),
                Err(std::sync::mpsc::TryRecvError::Empty) => None,
                Err(std::sync::mpsc::TryRecvError::Disconnected) => return,
            }
        };

        match request {
            Some(Request::Stop) => return,
            Some(Request::Refresh) => {
                state.forget();
                pending.clear();
                if state.ensure_connected(&updates, &repaint) {
                    state.list(&updates, &repaint);
                }
            }
            Some(Request::ListFiles) => {
                if state.ensure_connected(&updates, &repaint) {
                    state.list(&updates, &repaint);
                }
            }
            Some(Request::Thumbnail { key, path, file_name }) => {
                pending.push_back((key, path, file_name));
                while pending.len() > MAX_PENDING_THUMBS {
                    // The oldest request is for a tile long since scrolled by.
                    pending.pop_front();
                }
            }
            Some(Request::SetArchive(root)) => {
                state.set_archive(root);
                pending.clear();
                if state.ensure_connected(&updates, &repaint) {
                    // The manifest moved, so what counts as already-archived
                    // moved with it.
                    state.list(&updates, &repaint);
                }
            }
            Some(Request::Import { selection, heic }) => {
                if state.ensure_connected(&updates, &repaint) {
                    // An import makes every queued thumbnail stale anyway.
                    pending.clear();
                    state.import(selection, heic, &updates, &repaint);
                    state.list(&updates, &repaint);
                }
            }
            None => {
                if !state.is_connected() {
                    state.ensure_connected(&updates, &repaint);
                }
            }
        }

        // Newest first: those are the tiles on screen right now.
        if let Some((key, path, file_name)) = pending.pop_back() {
            state.thumbnail(&key, &path, &file_name, &updates, &repaint);
        }
    }
}

#[cfg(feature = "device")]
struct Connected {
    source: labuh_core::device::AfcSource,
    manifest: labuh_core::manifest::Manifest,
    cache: labuh_core::thumbs::ThumbnailCache,
}

struct DeviceState {
    options: ImportOptions,
    #[cfg(feature = "device")]
    connected: Option<Connected>,
    announced_disconnected: bool,
}

impl DeviceState {
    fn new(options: ImportOptions) -> Self {
        Self {
            options,
            #[cfg(feature = "device")]
            connected: None,
            announced_disconnected: false,
        }
    }

    /// Switches archive. The device connection is kept; only the manifest and
    /// the thumbnail cache follow the archive.
    fn set_archive(&mut self, root: std::path::PathBuf) {
        self.options.archive_root = root;
        #[cfg(feature = "device")]
        {
            // Reopened lazily on the next connect check.
            self.connected = None;
        }
        self.announced_disconnected = false;
    }

    fn forget(&mut self) {
        #[cfg(feature = "device")]
        {
            self.connected = None;
        }
        self.announced_disconnected = false;
    }

    #[cfg(feature = "device")]
    fn is_connected(&self) -> bool {
        self.connected.is_some()
    }

    #[cfg(not(feature = "device"))]
    fn is_connected(&self) -> bool {
        false
    }
}

#[cfg(feature = "device")]
impl DeviceState {
    /// Connects if needed. Returns whether a device is usable afterwards.
    fn ensure_connected(
        &mut self,
        updates: &Sender<Update>,
        repaint: &eframe::egui::Context,
    ) -> bool {
        if self.connected.is_some() {
            return true;
        }

        if !self.announced_disconnected {
            let _ = updates.send(Update::Looking);
            repaint.request_repaint();
        }

        let source = match labuh_core::device::connect(None) {
            Ok(source) => source,
            Err(labuh_core::Error::NoDevice(_)) => {
                if !self.announced_disconnected {
                    self.announced_disconnected = true;
                    let _ = updates.send(Update::Disconnected);
                    repaint.request_repaint();
                }
                return false;
            }
            Err(error) => {
                self.announced_disconnected = true;
                send_failure(updates, repaint, &error);
                return false;
            }
        };

        let manifest = match open_manifest(&self.options) {
            Ok(manifest) => manifest,
            Err(error) => {
                send_failure(updates, repaint, &error);
                return false;
            }
        };

        let info = match source.info() {
            Ok(info) => info,
            Err(error) => {
                send_failure(updates, repaint, &error);
                return false;
            }
        };

        let cache = labuh_core::thumbs::ThumbnailCache::new(self.options.thumbnail_dir());
        self.connected = Some(Connected { source, manifest, cache });
        self.announced_disconnected = false;

        let _ = updates.send(Update::Connected(Box::new(info)));
        repaint.request_repaint();
        true
    }

    fn list(&mut self, updates: &Sender<Update>, repaint: &eframe::egui::Context) {
        use labuh_core::source::FileSource;

        let Some(connected) = self.connected.as_mut() else { return };

        let _ = updates.send(Update::Listing);
        repaint.request_repaint();

        let entries = match connected.source.list() {
            Ok(entries) => entries,
            Err(error) => {
                self.connected = None;
                send_failure(updates, repaint, &error);
                return;
            }
        };

        let device_id = connected.source.device_id().to_string();
        let mut archived = HashSet::new();
        for entry in &entries {
            if connected
                .manifest
                .is_imported(&device_id, &entry.file_name, entry.size)
                .unwrap_or(false)
            {
                archived.insert(entry.path.clone());
            }
        }

        let _ = updates.send(Update::Files { entries, archived });
        repaint.request_repaint();
    }

    /// Fetches one file and turns it into a thumbnail.
    ///
    /// The file is streamed to a scratch path, decoded there, then removed.
    /// None of this touches the archive, so browsing stays read-only.
    fn thumbnail(
        &mut self,
        key: &str,
        path: &str,
        file_name: &str,
        updates: &Sender<Update>,
        repaint: &eframe::egui::Context,
    ) {
        use labuh_core::source::FileSource;
        use std::io::Write;

        let Some(connected) = self.connected.as_mut() else { return };

        // Made on an earlier run: the whole point of caching.
        if let Some(jpeg) = connected.cache.load(key) {
            send_thumbnail(key, &jpeg, updates, repaint);
            return;
        }

        let scratch_dir = self.options.thumbnail_dir().join("incoming");
        if std::fs::create_dir_all(&scratch_dir).is_err() {
            let _ = updates.send(Update::ThumbnailFailed { key: key.to_string() });
            repaint.request_repaint();
            return;
        }
        let scratch = scratch_dir.join(format!("{key}.part"));

        let scratch_path = scratch.clone();
        let fetch = |source: &mut labuh_core::device::AfcSource,
                         remote: &str|
         -> labuh_core::Result<()> {
            let file = std::fs::File::create(&scratch_path).map_err(|e| {
                labuh_core::Error::WriteDestination { path: scratch_path.clone(), source: e }
            })?;
            let mut writer = std::io::BufWriter::new(file);
            source.copy_to(remote, &mut writer)?;
            writer.flush().map_err(|e| labuh_core::Error::WriteDestination {
                path: scratch_path.clone(),
                source: e,
            })
        };

        // iOS already made a thumbnail for every asset, videos included, and
        // it is tens of kilobytes rather than the several megabytes of the
        // original. Taking it is faster, far lighter on memory, and the only
        // way a video gets a picture at all without a video decoder.
        //
        // The fetched file is named for its format, not for the asset: a
        // thumbnail of IMG_0001.MOV is a JPEG.
        let mut built = None;
        if let Some(preview) = connected.source.preview_path(path) {
            if fetch(&mut connected.source, &preview).is_ok() {
                built = connected.cache.build_from_file(key, &scratch, "preview.jpg").ok();
            }
            // The phone does not always use the size we ask for first, so
            // check what it actually wrote before giving up on the shortcut.
            if built.is_none()
                && let Some(other) = connected.source.any_preview_in(path)
                && fetch(&mut connected.source, &other).is_ok()
            {
                built = connected.cache.build_from_file(key, &scratch, "preview.jpg").ok();
            }
        }

        // Nothing on the device: fetch the original and decode it. For a
        // video there is nothing to fall back to, and pulling a multi-
        // gigabyte file only to find we cannot decode it would be the worst
        // of both.
        let is_video = labuh_core::thumbs::previewable(file_name)
            == labuh_core::thumbs::Previewable::Video;
        let built = match built {
            Some(jpeg) => Ok(jpeg),
            None if is_video => Err(labuh_core::Error::Decode {
                path: path.to_string(),
                reason: "the device holds no thumbnail for this video".to_string(),
            }),
            None => fetch(&mut connected.source, path)
                .and_then(|()| connected.cache.build_from_file(key, &scratch, file_name)),
        };
        let _ = std::fs::remove_file(&scratch);

        match built {
            Ok(jpeg) => send_thumbnail(key, &jpeg, updates, repaint),
            Err(error) => {
                // Logged rather than swallowed: a tile that stays blank is
                // the kind of failure that is invisible until someone asks
                // why they cannot see anything.
                eprintln!("labuh: no thumbnail for {path}: {error}");
                let _ = updates.send(Update::ThumbnailFailed { key: key.to_string() });
                repaint.request_repaint();
            }
        }
    }

    fn import(
        &mut self,
        selection: HashSet<String>,
        heic: HeicMode,
        updates: &Sender<Update>,
        repaint: &eframe::egui::Context,
    ) {
        let Some(connected) = self.connected.as_mut() else { return };

        let mut options = self.options.clone();
        options.heic = heic;
        options.selection = Some(selection);

        let report = labuh_core::importer::import_with_progress(
            &mut connected.source,
            &connected.manifest,
            &options,
            &|progress| {
                let _ = updates.send(Update::ImportProgress(progress));
                repaint.request_repaint();
            },
        );

        match report {
            Ok(report) => {
                let _ = updates.send(Update::ImportDone(Box::new(report)));
            }
            Err(error) => send_failure(updates, repaint, &error),
        }
        repaint.request_repaint();
    }
}

#[cfg(not(feature = "device"))]
impl DeviceState {
    fn ensure_connected(
        &mut self,
        updates: &Sender<Update>,
        repaint: &eframe::egui::Context,
    ) -> bool {
        if !self.announced_disconnected {
            self.announced_disconnected = true;
            let _ = updates.send(Update::Failed {
                message: "this build has no device support".to_string(),
                next_step: "Rebuild with the \"device\" feature enabled.".to_string(),
            });
            repaint.request_repaint();
        }
        false
    }

    fn list(&mut self, _updates: &Sender<Update>, _repaint: &eframe::egui::Context) {}

    fn thumbnail(
        &mut self,
        _key: &str,
        _path: &str,
        _file_name: &str,
        _updates: &Sender<Update>,
        _repaint: &eframe::egui::Context,
    ) {
    }

    fn import(
        &mut self,
        _selection: HashSet<String>,
        _heic: HeicMode,
        _updates: &Sender<Update>,
        _repaint: &eframe::egui::Context,
    ) {
    }
}

#[cfg(feature = "device")]
fn open_manifest(options: &ImportOptions) -> labuh_core::Result<labuh_core::manifest::Manifest> {
    let path = options.manifest_path();
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|source| {
            labuh_core::Error::WriteDestination { path: parent.to_path_buf(), source }
        })?;
    }
    labuh_core::manifest::Manifest::open(path)
}

#[cfg(feature = "device")]
fn send_failure(
    updates: &Sender<Update>,
    repaint: &eframe::egui::Context,
    error: &labuh_core::Error,
) {
    let _ = updates.send(Update::Failed {
        message: error.to_string(),
        next_step: error.next_step().to_string(),
    });
    repaint.request_repaint();
}

/// Decodes the cached thumbnail here, on the worker, so the UI only uploads.
#[cfg(feature = "device")]
fn send_thumbnail(
    key: &str,
    jpeg: &[u8],
    updates: &Sender<Update>,
    repaint: &eframe::egui::Context,
) {
    let update = match labuh_core::thumbs::decode_cached(jpeg) {
        Ok(image) => Update::Thumbnail {
            key: key.to_string(),
            width: image.width as usize,
            height: image.height as usize,
            rgb: image.rgb,
        },
        Err(_) => Update::ThumbnailFailed { key: key.to_string() },
    };
    let _ = updates.send(update);
    repaint.request_repaint();
}
