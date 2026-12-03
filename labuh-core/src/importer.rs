//! The import engine.
//!
//! Order of operations per file, and why it is this order:
//!
//! 1. read from the source and stream straight to disk, hashing in the same
//!    pass — one pass over the slow side, which is the USB cable;
//! 2. re-read what landed and compare hashes, so a corrupt write is caught
//!    rather than assumed away;
//! 3. read EXIF to decide which dated folder it belongs in;
//! 4. move it into place;
//! 5. decode once, if conversion was asked for, and write the JPEG and the
//!    thumbnail from that single decode;
//! 6. record it in the manifest.
//!
//! Recording comes last on purpose. An interrupted run must never leave a row
//! claiming a file succeeded when it did not finish, because every later run
//! trusts those rows to decide what to skip.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rayon::prelude::*;

use crate::error::{Error, Result};
use crate::manifest::{DateSource, ImportStatus, Manifest, Record};
use crate::media;
use crate::source::{FileSource, SourceEntry};

/// 1 MiB at a time. Large enough that syscall overhead disappears, small
/// enough that a 4 GB video never sits in memory.
const COPY_BUFFER: usize = 1024 * 1024;

/// How many files are copied before the batch is handed to the parallel
/// conversion stage. Bounds how much disk the staging area can hold at once.
const BATCH: usize = 32;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum HeicMode {
    /// Keep the HEIC only.
    Original,
    /// Convert to JPEG and keep no HEIC.
    Jpeg,
    /// Keep both. The default: safest, costs about 1.5x the library size.
    #[default]
    Both,
}

impl HeicMode {
    pub fn parse(value: &str) -> Result<Self> {
        match value {
            "original" => Ok(HeicMode::Original),
            "jpeg" => Ok(HeicMode::Jpeg),
            "both" => Ok(HeicMode::Both),
            other => Err(Error::Config(format!(
                "unknown --heic mode {other:?}; expected original, jpeg or both"
            ))),
        }
    }

    fn keeps_original(self) -> bool {
        matches!(self, HeicMode::Original | HeicMode::Both)
    }

    fn wants_jpeg(self) -> bool {
        matches!(self, HeicMode::Jpeg | HeicMode::Both)
    }
}

/// How far along an import is. Reported per finished file so a progress bar
/// can move without the engine knowing anything about a progress bar.
#[derive(Clone, Debug)]
pub struct Progress {
    pub done: usize,
    pub total: usize,
    pub bytes_done: u64,
    pub bytes_total: u64,
    /// The file that just finished.
    pub current: String,
}

/// Called after each file. Must be cheap: it runs on a worker thread while
/// the next file is already being copied.
pub type ProgressFn<'a> = &'a (dyn Fn(Progress) + Send + Sync);

#[derive(Clone, Debug)]
pub struct ImportOptions {
    /// Root of the archive. Dated folders are created directly beneath it,
    /// so pointing it at `~/Foto` yields `~/Foto/2026/2026-11/`.
    pub archive_root: PathBuf,
    pub heic: HeicMode,
    /// On by default. BLAKE3 is fast enough that there is no reason to turn it
    /// off, and a backup that was not verified is only a backup you hope is
    /// intact.
    pub verify: bool,
    /// Import only these source paths. `None` means everything new, which is
    /// what the CLI does; the grid sets it when the user picks a subset.
    pub selection: Option<std::collections::HashSet<String>>,
}

impl ImportOptions {
    pub fn new(archive_root: impl Into<PathBuf>) -> Self {
        Self {
            archive_root: archive_root.into(),
            heic: HeicMode::default(),
            verify: true,
            selection: None,
        }
    }

    fn work_dir(&self) -> PathBuf {
        self.archive_root.join(".labuh")
    }

    fn staging_dir(&self) -> PathBuf {
        self.work_dir().join("incoming")
    }

    pub fn thumbnail_dir(&self) -> PathBuf {
        self.work_dir().join("thumbnails")
    }

    pub fn manifest_path(&self) -> PathBuf {
        self.work_dir().join(Manifest::FILE_NAME)
    }
}

/// What a scan found, without copying anything.
#[derive(Clone, Debug, Default)]
pub struct ScanResult {
    pub new: Vec<SourceEntry>,
    pub already_imported: usize,
    pub new_bytes: u64,
    /// Live Photo pairs among the new files.
    pub live_photo_groups: usize,
}

/// A file that did not make it, kept so it can be chased down later rather
/// than merely counted.
#[derive(Clone, Debug)]
pub struct Skipped {
    pub source_path: String,
    pub file_name: String,
    pub reason: String,
    pub next_step: &'static str,
}

/// A file that was copied but whose conversion did not work out. The original
/// is safe; only the JPEG is missing.
#[derive(Clone, Debug)]
pub struct Warning {
    pub file_name: String,
    pub reason: String,
}

#[derive(Clone, Debug, Default)]
pub struct ImportReport {
    pub imported: usize,
    pub bytes: u64,
    pub live_photos: usize,
    pub jpegs_written: usize,
    pub already_imported: usize,
    /// Files whose content was already in the archive under a different path
    /// on the device. Copied, recognised by hash, then discarded.
    pub duplicates: usize,
    pub skipped: Vec<Skipped>,
    pub warnings: Vec<Warning>,
    pub verified: bool,
    pub duration: Duration,
}

impl ImportReport {
    /// The one-line summary the brief asks for.
    pub fn headline(&self) -> String {
        let mut parts = vec![
            format!("{} new files", self.imported),
            crate::format_bytes(self.bytes),
        ];
        if self.live_photos > 0 {
            parts.push(format!("{} Live Photos", self.live_photos));
        }
        if self.jpegs_written > 0 {
            parts.push(format!("{} JPEGs written", self.jpegs_written));
        }
        if !self.skipped.is_empty() {
            parts.push(format!("{} skipped because of errors", self.skipped.len()));
        }
        parts.push(
            if self.verified {
                "all verified".to_string()
            } else {
                "NOT verified".to_string()
            },
        );
        parts.join(", ")
    }
}

// ----------------------------------------------------------------- scanning

/// Works out what is new without copying a byte.
pub fn scan(source: &mut dyn FileSource, manifest: &Manifest) -> Result<ScanResult> {
    let entries = source.list()?;
    let device_id = source.device_id().to_string();
    scan_entries(entries, &device_id, manifest)
}

/// The listing is passed in rather than fetched, because listing a real device
/// over AFC costs one round trip per file and an import must not pay for it
/// twice.
fn scan_entries(
    entries: Vec<SourceEntry>,
    device_id: &str,
    manifest: &Manifest,
) -> Result<ScanResult> {
    let groups = live_photo_groups(&entries);

    let mut result = ScanResult::default();
    for entry in entries {
        if manifest.is_imported(device_id, &entry.file_name, entry.size)? {
            result.already_imported += 1;
            continue;
        }
        result.new_bytes += entry.size;
        result.new.push(entry);
    }

    let mut seen = std::collections::HashSet::new();
    for entry in &result.new {
        if let Some(group) = groups.get(&group_key(entry)) {
            seen.insert(group.clone());
        }
    }
    result.live_photo_groups = seen.len();
    Ok(result)
}

// ----------------------------------------------------------------- importing

/// Copies everything new, verifies it, converts it, and records it.
///
/// One file failing never stops the run: it lands in `report.skipped` with a
/// reason and a next step, and the import carries on.
pub fn import(
    source: &mut dyn FileSource,
    manifest: &Manifest,
    options: &ImportOptions,
) -> Result<ImportReport> {
    import_with_progress(source, manifest, options, &|_| {})
}

/// As [`import`], but reports each finished file so a caller can draw a
/// progress bar. The engine itself knows nothing about the UI.
pub fn import_with_progress(
    source: &mut dyn FileSource,
    manifest: &Manifest,
    options: &ImportOptions,
    progress: ProgressFn<'_>,
) -> Result<ImportReport> {
    let started = Instant::now();
    let device_id = source.device_id().to_string();

    let staging = options.staging_dir();
    std::fs::create_dir_all(&staging).map_err(|source| Error::WriteDestination {
        path: staging.clone(),
        source,
    })?;

    // One listing, used for both the new-file decision and Live Photo pairing.
    let entries = source.list()?;
    let groups = live_photo_groups(&entries);
    let mut scanned = scan_entries(entries, &device_id, manifest)?;

    // A chosen subset narrows what gets copied, but never what gets skipped:
    // files outside the selection are simply not this run's business.
    if let Some(selection) = &options.selection {
        scanned.new.retain(|entry| selection.contains(&entry.path));
        scanned.new_bytes = scanned.new.iter().map(|e| e.size).sum();
    }

    // A fresh run supersedes the previous run's failures for this device.
    manifest.clear_failures(&device_id)?;

    let mut report = ImportReport {
        already_imported: scanned.already_imported,
        verified: options.verify,
        ..Default::default()
    };
    let mut live_groups_seen = std::collections::HashSet::new();
    let total = scanned.new.len();
    let bytes_total: u64 = scanned.new.iter().map(|e| e.size).sum();
    let mut finished = 0usize;
    let mut bytes_done = 0u64;


    for batch in scanned.new.chunks(BATCH) {
        // Stage one, sequential: the source is a single USB connection and
        // reading it in parallel would only make it slower.
        let mut staged = Vec::with_capacity(batch.len());
        for entry in batch {
            match stage_one(source, entry, &staging) {
                Ok(item) => staged.push(item),
                Err(error) => report.skipped.push(skipped(entry, &error)),
            }
        }

        // Stage two, parallel: hashing, decoding and encoding are CPU bound,
        // which is the part Rust was chosen for.
        // The error half is boxed: it is far larger than the success half and
        // every element of the vector would otherwise be sized for the worst
        // case.
        type Outcome = std::result::Result<Option<Finished>, Box<(SourceEntry, Error)>>;
        let outcomes: Vec<Outcome> = staged
            .into_par_iter()
            .map(|item| {
                let entry = item.entry.clone();
                stage_two(item, &device_id, &groups, options, manifest)
                    .map_err(|error| Box::new((entry, error)))
            })
            .collect();

        for outcome in outcomes {
            let name = match &outcome {
                Ok(Some(done)) => done.file_name.clone(),
                Ok(None) => String::new(),
                Err(boxed) => boxed.0.file_name.clone(),
            };
            match outcome {
                Ok(Some(done)) => {
                    report.imported += 1;
                    report.bytes += done.size;
                    bytes_done += done.size;
                    if done.wrote_jpeg {
                        report.jpegs_written += 1;
                    }
                    if let Some(group) = done.live_group {
                        live_groups_seen.insert(group);
                    }
                    if let Some(warning) = done.warning {
                        report.warnings.push(warning);
                    }
                }
                Ok(None) => report.duplicates += 1,
                Err(boxed) => {
                    let (entry, error) = *boxed;
                    bytes_done += entry.size;
                    report.skipped.push(skipped(&entry, &error));
                }
            }
            finished += 1;
            progress(Progress {
                done: finished,
                total,
                bytes_done,
                bytes_total,
                current: name,
            });
        }
    }

    report.live_photos = live_groups_seen.len();

    // Record the failures so `labuh status` can list them later.
    {
        for skip in &report.skipped {
            let record = Record {
                device_id: device_id.clone(),
                source_path: skip.source_path.clone(),
                file_name: skip.file_name.clone(),
                size: 0,
                captured_at: 0,
                date_source: DateSource::FileModified,
                blake3: format!("failed:{}", skip.source_path),
                destination: PathBuf::new(),
                imported_at: now_secs(),
                status: ImportStatus::Failed,
                live_photo_group: None,
                error: Some(skip.reason.clone()),
            };
            manifest.record(&record)?;
        }
    }

    report.duration = started.elapsed();
    Ok(report)
}

fn skipped(entry: &SourceEntry, error: &Error) -> Skipped {
    Skipped {
        source_path: entry.path.clone(),
        file_name: entry.file_name.clone(),
        reason: error.to_string(),
        next_step: error.next_step(),
    }
}

/// A file that is on local disk but not yet in the archive.
#[derive(Debug)]
struct Staged {
    entry: SourceEntry,
    temp_path: PathBuf,
    blake3: String,
}

struct Finished {
    size: u64,
    file_name: String,
    wrote_jpeg: bool,
    live_group: Option<String>,
    warning: Option<Warning>,
}

/// A writer that hashes everything passing through it.
///
/// This is what makes "stream to disk and hash in one pass" literal: the bytes
/// are hashed on their way to the file, never read back to be hashed.
struct HashingWriter<W: Write> {
    inner: W,
    hasher: blake3::Hasher,
    written: u64,
}

impl<W: Write> Write for HashingWriter<W> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let n = self.inner.write(buf)?;
        self.hasher.update(&buf[..n]);
        self.written += n as u64;
        Ok(n)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

/// Streams one file to disk while hashing it in the same pass.
fn stage_one(
    source: &mut dyn FileSource,
    entry: &SourceEntry,
    staging: &Path,
) -> Result<Staged> {
    let temp_path = staging.join(staging_name(entry));

    let file = std::fs::File::create(&temp_path).map_err(|source| Error::WriteDestination {
        path: temp_path.clone(),
        source,
    })?;

    let mut sink = HashingWriter {
        inner: std::io::BufWriter::with_capacity(COPY_BUFFER, file),
        hasher: blake3::Hasher::new(),
        written: 0,
    };

    let copy_result = source.copy_to(&entry.path, &mut sink);

    let flushed = sink.flush().map_err(|source| Error::WriteDestination {
        path: temp_path.clone(),
        source,
    });

    let HashingWriter { hasher, written, .. } = sink;

    // Clean up the stub before reporting either failure, so a failed file
    // never leaves something behind that a later run might trust.
    if let Err(error) = copy_result.and(flushed.map(|()| 0)) {
        let _ = std::fs::remove_file(&temp_path);
        return Err(error);
    }

    // A size that does not match means iOS was still writing the file. Better
    // to skip it and catch it next run than to archive a truncated photo.
    if written != entry.size {
        let _ = std::fs::remove_file(&temp_path);
        return Err(Error::SizeChanged {
            path: entry.path.clone(),
            expected: entry.size,
            got: written,
        });
    }

    Ok(Staged {
        entry: entry.clone(),
        temp_path,
        blake3: hasher.finalize().to_hex().to_string(),
    })
}

fn staging_name(entry: &SourceEntry) -> String {
    let safe: String = entry
        .path
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '.' || c == '-' { c } else { '_' })
        .collect();
    // Keep the tail: the end of a path is what distinguishes files.
    let tail = if safe.len() > 160 { &safe[safe.len() - 160..] } else { &safe };
    format!("{tail}.labuh-part")
}

fn stage_two(
    staged: Staged,
    device_id: &str,
    groups: &HashMap<String, String>,
    options: &ImportOptions,
    manifest: &Manifest,
) -> Result<Option<Finished>> {
    let Staged { entry, temp_path, blake3 } = staged;

    if options.verify {
        let actual = hash_file(&temp_path)?;
        if actual != blake3 {
            let _ = std::fs::remove_file(&temp_path);
            return Err(Error::HashMismatch { path: temp_path });
        }
    }

    // Content already in the archive under another path on the device. Record
    // this path too, pointing at the file that already exists, so the next run
    // skips it during the scan instead of copying and hashing it all over
    // again. Over a USB cable that saving is the difference between a quick
    // import and minutes of pointless work on every single run.
    if let Some(existing) = manifest.destination_for_hash(device_id, &blake3)? {
        let _ = std::fs::remove_file(&temp_path);
        manifest.record(&Record {
            device_id: device_id.to_string(),
            source_path: entry.path.clone(),
            file_name: entry.file_name.clone(),
            size: entry.size,
            captured_at: 0,
            date_source: DateSource::FileModified,
            blake3,
            destination: existing,
            imported_at: now_secs(),
            status: ImportStatus::Imported,
            live_photo_group: groups.get(&group_key(&entry)).cloned(),
            error: None,
        })?;
        return Ok(None);
    }

    let (captured_at, date_source) = capture_time(&temp_path, &entry);
    let dated_dir = options.archive_root.join(dated_subdir(captured_at));
    std::fs::create_dir_all(&dated_dir).map_err(|source| Error::WriteDestination {
        path: dated_dir.clone(),
        source,
    })?;

    let keep_original = !entry.is_heic() || options.heic.keeps_original();
    let mut warning = None;
    let mut wrote_jpeg = false;

    // Decode once, before the original is possibly discarded, and use the
    // pixels for both the JPEG and the thumbnail.
    let thumbnail_path = thumbnail_path(options, &blake3);
    let jpeg_target = if entry.is_heic() && options.heic.wants_jpeg() {
        Some(reserve_unique_path(&dated_dir, &replace_extension(&entry.file_name, "jpg"))?)
    } else {
        None
    };

    if entry.is_heic() {
        match decode_for_conversion(&temp_path) {
            Ok((image, exif)) => {
                match media::write_jpeg_and_thumbnail(
                    &image,
                    exif.as_deref(),
                    jpeg_target.as_deref(),
                    &thumbnail_path,
                ) {
                    Ok(converted) => wrote_jpeg = converted.jpeg_bytes > 0,
                    Err(error) => {
                        warning = Some(Warning {
                            file_name: entry.file_name.clone(),
                            reason: error.to_string(),
                        })
                    }
                }
            }
            Err(error) => {
                // ProRAW, depth maps, bursts: anything we cannot decode is
                // still copied. A format we do not understand must never cost
                // the user a photo.
                warning = Some(Warning {
                    file_name: entry.file_name.clone(),
                    reason: error.to_string(),
                });
            }
        }
    }

    // A reserved JPEG name that never got written would otherwise leave an
    // empty file sitting in the archive looking like a photo.
    if !wrote_jpeg && let Some(path) = &jpeg_target {
        let empty = std::fs::metadata(path).map(|m| m.len() == 0).unwrap_or(false);
        if empty {
            let _ = std::fs::remove_file(path);
        }
    }

    // When conversion failed, the original is kept whatever the mode says,
    // because the alternative is losing the photo.
    let keep_original = keep_original || warning.is_some();

    let destination = if keep_original {
        let path = reserve_unique_path(&dated_dir, &entry.file_name)?;
        move_into_place(&temp_path, &path)?;
        set_modified(&path, entry.modified);
        path
    } else {
        // JPEG-only mode: the converted file is the archived one.
        let _ = std::fs::remove_file(&temp_path);
        match jpeg_target.clone() {
            Some(path) => {
                set_modified(&path, entry.modified);
                path
            }
            None => {
                return Err(Error::Encode {
                    path: entry.path.clone(),
                    reason: "no JPEG was produced and the original was dropped".to_string(),
                });
            }
        }
    };

    let relative = destination
        .strip_prefix(&options.archive_root)
        .unwrap_or(&destination)
        .to_path_buf();

    let live_group = groups.get(&group_key(&entry)).cloned();
    let record = Record {
        device_id: device_id.to_string(),
        source_path: entry.path.clone(),
        file_name: entry.file_name.clone(),
        size: entry.size,
        captured_at,
        date_source,
        blake3,
        destination: relative,
        imported_at: now_secs(),
        status: ImportStatus::Imported,
        live_photo_group: live_group.clone(),
        error: warning.as_ref().map(|w| w.reason.clone()),
    };

    // Last step, always.
    manifest.record(&record)?;

    Ok(Some(Finished {
        size: entry.size,
        file_name: entry.file_name.clone(),
        wrote_jpeg,
        live_group,
        warning,
    }))
}

#[cfg(feature = "heic")]
fn decode_for_conversion(path: &Path) -> Result<(media::DecodedImage, Option<Vec<u8>>)> {
    media::decode_heic(path)
}

#[cfg(not(feature = "heic"))]
fn decode_for_conversion(path: &Path) -> Result<(media::DecodedImage, Option<Vec<u8>>)> {
    Err(Error::Decode {
        path: path.display().to_string(),
        reason: "this build has no HEIC support (feature \"heic\" was disabled)".to_string(),
    })
}

fn thumbnail_path(options: &ImportOptions, blake3: &str) -> PathBuf {
    // Two hex characters of fan-out keeps directories to a sane size for a
    // library of tens of thousands of photos.
    let prefix = &blake3[..2.min(blake3.len())];
    options.thumbnail_dir().join(prefix).join(format!("{blake3}.jpg"))
}

fn hash_file(path: &Path) -> Result<String> {
    let mut file = std::fs::File::open(path).map_err(|source| Error::ReadSource {
        path: path.display().to_string(),
        source,
    })?;
    let mut hasher = blake3::Hasher::new();
    let mut buffer = vec![0u8; COPY_BUFFER];
    loop {
        let read = file.read(&mut buffer).map_err(|source| Error::ReadSource {
            path: path.display().to_string(),
            source,
        })?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(hasher.finalize().to_hex().to_string())
}

/// Capture time from EXIF where it exists, from the file's own timestamp
/// otherwise. Which one was used is recorded, because a date read from the
/// filesystem is a guess and the user deserves to know.
fn capture_time(path: &Path, entry: &SourceEntry) -> (i64, DateSource) {
    if let Some(seconds) = exif_capture_time(path, entry) {
        return (seconds, DateSource::Exif);
    }
    let seconds = entry
        .modified
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    (seconds, DateSource::FileModified)
}

fn exif_capture_time(path: &Path, entry: &SourceEntry) -> Option<i64> {
    use nom_exif::{ExifTag, TrackInfoTag};

    if entry.is_video() {
        let info = nom_exif::read_track(path).ok()?;
        let value = info.get(TrackInfoTag::CreateDate)?;
        return value.as_datetime().map(|dt| dt.into_naive().and_utc().timestamp());
    }

    let exif = nom_exif::read_exif(path).ok()?;
    for tag in [ExifTag::DateTimeOriginal, ExifTag::CreateDate, ExifTag::ModifyDate] {
        if let Some(value) = exif.get(tag)
            && let Some(dt) = value.as_datetime()
        {
            return Some(match dt.aware() {
                Some(aware) => aware.timestamp(),
                None => dt.into_naive().and_utc().timestamp(),
            });
        }
    }
    None
}

/// `2026/2026-11`, exactly the shape the brief asks for.
fn dated_subdir(captured_at: i64) -> PathBuf {
    use chrono::{DateTime, Datelike};
    let when = DateTime::from_timestamp(captured_at, 0).unwrap_or_else(|| {
        DateTime::from_timestamp(0, 0).unwrap_or(DateTime::UNIX_EPOCH)
    });
    let year = when.year();
    let month = when.month();
    PathBuf::from(format!("{year:04}")).join(format!("{year:04}-{month:02}"))
}

fn replace_extension(file_name: &str, extension: &str) -> String {
    match file_name.rsplit_once('.') {
        Some((stem, _)) => format!("{stem}.{extension}"),
        None => format!("{file_name}.{extension}"),
    }
}

/// Claims a free filename, atomically.
///
/// Checking `exists()` and writing later is a race: two workers converting two
/// different photos that share a name would both see the name free and the
/// second would overwrite the first. `create_new` makes the claim and the
/// check the same operation, so only one worker can win a given name. The
/// empty placeholder it leaves is replaced by the real file moments later.
fn reserve_unique_path(dir: &Path, file_name: &str) -> Result<PathBuf> {
    let (stem, extension) = match file_name.rsplit_once('.') {
        Some((stem, ext)) => (stem.to_string(), format!(".{ext}")),
        None => (file_name.to_string(), String::new()),
    };

    for n in 0..10_000 {
        let candidate = if n == 0 {
            dir.join(file_name)
        } else {
            dir.join(format!("{stem}-{n}{extension}"))
        };
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(_) => return Ok(candidate),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(source) => {
                return Err(Error::WriteDestination { path: candidate, source });
            }
        }
    }

    Err(Error::WriteDestination {
        path: dir.join(file_name),
        source: std::io::Error::other("too many files with this name already in this folder"),
    })
}

fn move_into_place(from: &Path, to: &Path) -> Result<()> {
    if std::fs::rename(from, to).is_ok() {
        return Ok(());
    }
    // Rename fails across filesystems, which happens when the archive is on an
    // external disk and the staging area is not.
    std::fs::copy(from, to).map_err(|source| Error::WriteDestination {
        path: to.to_path_buf(),
        source,
    })?;
    let _ = std::fs::remove_file(from);
    Ok(())
}

/// Keeps the original capture timestamp on the archived file. Best effort: a
/// filesystem that refuses is not a reason to fail the import.
fn set_modified(path: &Path, modified: SystemTime) {
    if let Ok(file) = std::fs::OpenOptions::new().write(true).open(path) {
        let _ = file.set_modified(modified);
    }
}

fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

// ------------------------------------------------------------- verifying

#[derive(Clone, Debug, Default)]
pub struct VerifyReport {
    pub checked: usize,
    pub ok: usize,
    pub corrupt: Vec<PathBuf>,
    pub missing: Vec<PathBuf>,
    pub duration: Duration,
}

/// Re-reads every archived file and compares it with its recorded hash. This
/// is what catches bit rot, which is silent by definition.
pub fn verify(manifest: &Manifest, options: &ImportOptions) -> Result<VerifyReport> {
    let started = Instant::now();
    // Several manifest rows can point at one archived file, when the same
    // photo appeared under more than one path on the device. Hash it once.
    let mut records = manifest.imported()?;
    records.sort_by(|a, b| a.destination.cmp(&b.destination));
    records.dedup_by(|a, b| a.destination == b.destination);

    let results: Vec<(PathBuf, Option<bool>)> = records
        .par_iter()
        .map(|record| {
            let full = options.archive_root.join(&record.destination);
            if !full.exists() {
                return (record.destination.clone(), None);
            }
            match hash_file(&full) {
                Ok(hash) => (record.destination.clone(), Some(hash == record.blake3)),
                Err(_) => (record.destination.clone(), None),
            }
        })
        .collect();

    let mut report = VerifyReport { checked: results.len(), ..Default::default() };
    for (path, outcome) in results {
        match outcome {
            Some(true) => report.ok += 1,
            Some(false) => report.corrupt.push(path),
            None => report.missing.push(path),
        }
    }
    report.duration = started.elapsed();
    Ok(report)
}
