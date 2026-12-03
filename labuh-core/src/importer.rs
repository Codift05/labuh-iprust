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
    /// Every file on the source counted by lowercase extension, whether new
    /// or not. This is here so a surprising figure can be checked rather than
    /// taken on trust: if the Live Photo count looks wrong, the number of
    /// .mov files next to it says whether the detection or the library is the
    /// odd one.
    pub by_extension: Vec<(String, usize)>,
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
    let counted = entries.clone();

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
    result.by_extension = extension_counts(&counted);
    Ok(result)
}

fn extension_counts(entries: &[SourceEntry]) -> Vec<(String, usize)> {
    let mut counts: HashMap<String, usize> = HashMap::new();
    for entry in entries {
        let ext = entry.extension_lower();
        let ext = if ext.is_empty() { "(none)".to_string() } else { ext };
        *counts.entry(ext).or_default() += 1;
    }
    let mut out: Vec<(String, usize)> = counts.into_iter().collect();
    out.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    out
}

/// A Live Photo is an image and a video sitting in the same folder under the
/// same stem. Nothing else links them, so that is what we match on.
fn live_photo_groups(entries: &[SourceEntry]) -> HashMap<String, String> {
    let mut by_key: HashMap<String, (bool, bool)> = HashMap::new();
    for entry in entries {
        let slot = by_key.entry(group_key(entry)).or_insert((false, false));
        if entry.is_image() {
            slot.0 = true;
        }
        if entry.is_video() {
            slot.1 = true;
        }
    }

    by_key
        .into_iter()
        .filter(|(_, (has_image, has_video))| *has_image && *has_video)
        .map(|(key, _)| {
            let stem = key.rsplit('/').next().unwrap_or(&key).to_string();
            (key, stem)
        })
        .collect()
}

fn group_key(entry: &SourceEntry) -> String {
    let parent = match entry.path.rsplit_once('/') {
        Some((parent, _)) => parent,
        None => "",
    };
    format!("{parent}/{}", entry.stem())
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

/// The earliest date a photograph from a phone could plausibly carry.
///
/// QuickTime counts seconds from 1904, and a video with no creation date set
/// reports exactly that. Taken at face value it files the video under
/// `1904/1904-01/`, which is how a stray 1904 folder appeared in a real
/// archive. Anything this old is a missing date, not an old photograph.
const EARLIEST_PLAUSIBLE: i64 = 631_152_000; // 1990-01-01

fn plausible(seconds: i64) -> Option<i64> {
    // Also refuse the future: a clock set wrong forward would scatter photos
    // into folders that sort above everything real.
    let ceiling = now_secs() + 86_400 * 2;
    (EARLIEST_PLAUSIBLE..ceiling).contains(&seconds).then_some(seconds)
}

fn exif_capture_time(path: &Path, entry: &SourceEntry) -> Option<i64> {
    use nom_exif::{ExifTag, TrackInfoTag};

    if entry.is_video() {
        let info = nom_exif::read_track(path).ok()?;
        let value = info.get(TrackInfoTag::CreateDate)?;
        return value
            .as_datetime()
            .map(|dt| dt.into_naive().and_utc().timestamp())
            .and_then(plausible);
    }

    let exif = nom_exif::read_exif(path).ok()?;
    for tag in [ExifTag::DateTimeOriginal, ExifTag::CreateDate, ExifTag::ModifyDate] {
        if let Some(value) = exif.get(tag)
            && let Some(dt) = value.as_datetime()
        {
            let seconds = match dt.aware() {
                Some(aware) => aware.timestamp(),
                None => dt.into_naive().and_utc().timestamp(),
            };
            if let Some(seconds) = plausible(seconds) {
                return Some(seconds);
            }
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::source::LocalDirSource;
    use crate::testutil::Scratch;

    /// Minimal but real JPEG bytes, so nom-exif has something valid to refuse
    /// rather than something malformed to choke on.
    fn jpeg_bytes(seed: u8) -> Vec<u8> {
        let image = media::DecodedImage::new(8, 8, vec![seed; 8 * 8 * 3])
            .expect("test image is well formed");
        let scratch = Scratch::new("jpeg-seed");
        let path = scratch.join("seed.jpg");
        media::write_jpeg(&image, None, &path, 80).expect("encoding works");
        std::fs::read(&path).expect("file exists")
    }

    fn fixture() -> Scratch {
        let scratch = Scratch::new("importer");
        scratch.file("device/DCIM/100APPLE/IMG_0001.JPG", &jpeg_bytes(10));
        scratch.file("device/DCIM/100APPLE/IMG_0001.MOV", b"a fake live photo video");
        scratch.file("device/DCIM/100APPLE/IMG_0002.JPG", &jpeg_bytes(20));
        scratch.file("device/DCIM/101APPLE/IMG_0003.JPG", &jpeg_bytes(30));
        scratch.file("device/DCIM/PhotoData/cache.bin", b"must never be copied");
        scratch
    }

    fn options(scratch: &Scratch) -> ImportOptions {
        ImportOptions::new(scratch.join("archive"))
    }

    fn open_manifest(options: &ImportOptions) -> Manifest {
        std::fs::create_dir_all(options.manifest_path().parent().unwrap_or(Path::new(".")))
            .expect("work dir can be created");
        Manifest::open(options.manifest_path()).expect("manifest opens")
    }

    #[test]
    fn heic_mode_parses_and_rejects_nonsense() {
        assert_eq!(HeicMode::parse("both").expect("valid"), HeicMode::Both);
        assert_eq!(HeicMode::parse("jpeg").expect("valid"), HeicMode::Jpeg);
        assert_eq!(HeicMode::parse("original").expect("valid"), HeicMode::Original);
        assert_eq!(HeicMode::default(), HeicMode::Both);
        let error = HeicMode::parse("webp").expect_err("invalid mode is refused");
        assert!(error.to_string().contains("original, jpeg or both"));
    }

    #[test]
    fn an_implausible_date_is_refused_rather_than_filed_under_1904() {
        // QuickTime's epoch. A video with no creation date reports this, and
        // taking it at face value put a 1904 folder in a real archive.
        assert_eq!(plausible(-2_082_844_800), None);
        assert_eq!(plausible(0), None, "the Unix epoch is not a capture date either");
        // A clock set years forward would sort above everything real.
        assert_eq!(plausible(now_secs() + 86_400 * 400), None);
        // And a date that could actually be a photograph survives.
        assert_eq!(plausible(1_794_700_800), Some(1_794_700_800));
    }

    #[test]
    fn dated_subdir_matches_the_agreed_layout() {
        // 2026-11-15T00:00:00Z
        let path = dated_subdir(1_794_700_800);
        assert_eq!(path, PathBuf::from("2026").join("2026-11"));
    }

    #[test]
    fn scan_reports_what_the_library_is_made_of() {
        let scratch = fixture();
        let options = options(&scratch);
        let manifest = open_manifest(&options);
        let mut source = LocalDirSource::new(scratch.join("device"), "DEVICE-A");

        let result = scan(&mut source, &manifest).expect("scan works");
        let counts: HashMap<&str, usize> = result
            .by_extension
            .iter()
            .map(|(ext, n)| (ext.as_str(), *n))
            .collect();

        assert_eq!(counts.get("jpg"), Some(&3));
        assert_eq!(counts.get("mov"), Some(&1));
        assert_eq!(counts.get("bin"), None, "PhotoData is excluded from the breakdown too");
        // Sorted by count, descending: the biggest group is first.
        assert_eq!(result.by_extension[0].0, "jpg");
    }

    #[test]
    fn scan_finds_everything_then_nothing() {
        let scratch = fixture();
        let options = options(&scratch);
        let manifest = open_manifest(&options);
        let mut source = LocalDirSource::new(scratch.join("device"), "DEVICE-A");

        let first = scan(&mut source, &manifest).expect("scan works");
        assert_eq!(first.new.len(), 4, "four media files, PhotoData excluded");
        assert_eq!(first.already_imported, 0);
        assert_eq!(first.live_photo_groups, 1, "IMG_0001 is a Live Photo pair");

        import(&mut source, &manifest, &options).expect("import works");

        let second = scan(&mut source, &manifest).expect("scan works");
        assert_eq!(second.new.len(), 0);
        assert_eq!(second.already_imported, 4);
        assert_eq!(second.new_bytes, 0);
    }

    #[test]
    fn second_import_copies_nothing_and_everything_stays_verified() {
        let scratch = fixture();
        let options = options(&scratch);
        let manifest = open_manifest(&options);
        let mut source = LocalDirSource::new(scratch.join("device"), "DEVICE-A");

        let first = import(&mut source, &manifest, &options).expect("import works");
        assert_eq!(first.imported, 4);
        assert!(first.skipped.is_empty(), "nothing should fail: {:?}", first.skipped);
        assert!(first.verified);

        let second = import(&mut source, &manifest, &options).expect("second import works");
        assert_eq!(second.imported, 0, "the definition of done for M2");
        assert_eq!(second.already_imported, 4);

        let verified = verify(&manifest, &options).expect("verify works");
        assert_eq!(verified.checked, 4);
        assert_eq!(verified.ok, 4);
        assert!(verified.corrupt.is_empty());
        assert!(verified.missing.is_empty());
    }

    #[test]
    fn photodata_is_never_copied() {
        let scratch = fixture();
        let options = options(&scratch);
        let manifest = open_manifest(&options);
        let mut source = LocalDirSource::new(scratch.join("device"), "DEVICE-A");
        import(&mut source, &manifest, &options).expect("import works");

        let mut found = Vec::new();
        walk(&options.archive_root, &mut found);
        assert!(
            found.iter().all(|p| !p.to_string_lossy().contains("cache.bin")),
            "PhotoData leaked into the archive: {found:?}"
        );
    }

    #[test]
    fn files_land_in_dated_folders_and_keep_their_timestamps() {
        let scratch = fixture();
        let options = options(&scratch);
        let manifest = open_manifest(&options);

        let source_file = scratch.join("device/DCIM/100APPLE/IMG_0002.JPG");
        let original = std::fs::metadata(&source_file)
            .and_then(|m| m.modified())
            .expect("source has a timestamp");

        let mut source = LocalDirSource::new(scratch.join("device"), "DEVICE-A");
        import(&mut source, &manifest, &options).expect("import works");

        let records = manifest.imported().expect("query works");
        let record = records
            .iter()
            .find(|r| r.file_name == "IMG_0002.JPG")
            .expect("the file was recorded");

        // Two path components: YYYY then YYYY-MM.
        let parts: Vec<_> = record.destination.components().collect();
        assert_eq!(parts.len(), 3, "expected YYYY/YYYY-MM/file, got {:?}", record.destination);

        let archived = options.archive_root.join(&record.destination);
        let kept = std::fs::metadata(&archived)
            .and_then(|m| m.modified())
            .expect("archived file has a timestamp");
        let drift = kept
            .duration_since(original)
            .or_else(|_| original.duration_since(kept))
            .expect("timestamps are comparable");
        assert!(drift < Duration::from_secs(2), "timestamp was not preserved: {drift:?}");
    }

    #[test]
    fn live_photo_pair_is_marked_as_one_item() {
        let scratch = fixture();
        let options = options(&scratch);
        let manifest = open_manifest(&options);
        let mut source = LocalDirSource::new(scratch.join("device"), "DEVICE-A");

        let report = import(&mut source, &manifest, &options).expect("import works");
        assert_eq!(report.live_photos, 1);

        let records = manifest.imported().expect("query works");
        let grouped: Vec<_> = records
            .iter()
            .filter(|r| r.live_photo_group.as_deref() == Some("IMG_0001"))
            .collect();
        assert_eq!(grouped.len(), 2, "both halves carry the group marker");
        assert_eq!(manifest.summary().expect("summary works").live_photos, 1);
    }

    #[test]
    fn duplicate_names_in_different_folders_both_survive() {
        let scratch = Scratch::new("importer-dupes");
        // Same name, different content, different folders: both are real
        // photos and neither may overwrite the other.
        scratch.file("device/DCIM/100APPLE/IMG_0001.JPG", &jpeg_bytes(1));
        scratch.file("device/DCIM/101APPLE/IMG_0001.JPG", &jpeg_bytes(200));

        let options = ImportOptions::new(scratch.join("archive"));
        let manifest = open_manifest(&options);
        let mut source = LocalDirSource::new(scratch.join("device"), "DEVICE-A");

        let report = import(&mut source, &manifest, &options).expect("import works");
        assert_eq!(report.imported, 2, "both files were imported: {:?}", report.skipped);

        let records = manifest.imported().expect("query works");
        let destinations: std::collections::HashSet<_> =
            records.iter().map(|r| r.destination.clone()).collect();
        assert_eq!(destinations.len(), 2, "they went to different paths");
    }

    /// A source where one chosen file always fails to read, the way a device
    /// behaves when a photo is mid-write or the cable glitches.
    struct FlakySource {
        inner: LocalDirSource,
        fails: String,
    }

    impl FileSource for FlakySource {
        fn device_id(&self) -> &str {
            self.inner.device_id()
        }

        fn list(&mut self) -> Result<Vec<SourceEntry>> {
            self.inner.list()
        }

        fn copy_to(&mut self, path: &str, sink: &mut dyn Write) -> Result<u64> {
            if path.ends_with(&self.fails) {
                return Err(Error::ReadSource {
                    path: path.to_string(),
                    source: std::io::Error::other("device stopped responding"),
                });
            }
            self.inner.copy_to(path, sink)
        }
    }

    #[test]
    fn one_failing_file_is_skipped_with_a_next_step_and_the_rest_continue() {
        let scratch = Scratch::new("importer-partial-failure");
        scratch.file("device/DCIM/100APPLE/IMG_0001.JPG", &jpeg_bytes(5));
        scratch.file("device/DCIM/100APPLE/IMG_0002.JPG", &jpeg_bytes(6));
        scratch.file("device/DCIM/100APPLE/IMG_0003.JPG", &jpeg_bytes(7));

        let options = ImportOptions::new(scratch.join("archive"));
        let manifest = open_manifest(&options);
        let mut source = FlakySource {
            inner: LocalDirSource::new(scratch.join("device"), "DEVICE-A"),
            fails: "IMG_0002.JPG".to_string(),
        };

        let report = import(&mut source, &manifest, &options).expect("import does not abort");
        assert_eq!(report.imported, 2, "the other two still made it");
        assert_eq!(report.skipped.len(), 1);
        assert_eq!(report.skipped[0].file_name, "IMG_0002.JPG");
        assert!(!report.skipped[0].next_step.is_empty(), "a skip must say what to do");

        // And the skip is traceable afterwards, not merely counted.
        let failures = manifest.failures().expect("query works");
        assert_eq!(failures.len(), 1);
        assert_eq!(failures[0].file_name, "IMG_0002.JPG");

        // Nothing half-written was left in the archive for the failed file.
        let mut found = Vec::new();
        walk(&options.archive_root, &mut found);
        assert!(
            found.iter().all(|p| !p.to_string_lossy().contains("IMG_0002")),
            "the failed file left something behind: {found:?}"
        );
    }

    #[test]
    fn a_name_can_only_be_claimed_once_even_under_contention() {
        // This is the race the importer must not have: two workers converting
        // two different photos that happen to share a filename.
        let scratch = Scratch::new("importer-reserve");
        let dir = scratch.join("dated");
        std::fs::create_dir_all(&dir).expect("dir can be created");

        let claimed: Vec<PathBuf> = (0..8)
            .into_par_iter()
            .map(|_| reserve_unique_path(&dir, "IMG_0001.JPG").expect("a name is claimed"))
            .collect();

        let distinct: std::collections::HashSet<_> = claimed.iter().collect();
        assert_eq!(distinct.len(), 8, "every worker got its own name: {claimed:?}");
    }

    #[test]
    fn a_truncated_read_is_refused_rather_than_archived() {
        let scratch = Scratch::new("importer-truncated");
        let path = scratch.file("device/DCIM/100APPLE/IMG_0001.JPG", &jpeg_bytes(9));

        let options = ImportOptions::new(scratch.join("archive"));
        let mut source = LocalDirSource::new(scratch.join("device"), "DEVICE-A");
        let mut listed = source.list().expect("listing works");

        // Claim the file is bigger than it is, the way iOS does when it is
        // still writing. The copy must be rejected, not silently accepted.
        listed[0].size += 1_000;
        let staging = options.staging_dir();
        std::fs::create_dir_all(&staging).expect("staging can be created");
        let error = stage_one(&mut source, &listed[0], &staging)
            .expect_err("a short read must be an error");
        assert!(matches!(error, Error::SizeChanged { .. }), "got {error}");
        assert!(error.next_step().contains("again"));
        let _ = path;
    }

    #[test]
    fn verify_notices_corruption_and_a_missing_file() {
        let scratch = fixture();
        let options = options(&scratch);
        let manifest = open_manifest(&options);
        let mut source = LocalDirSource::new(scratch.join("device"), "DEVICE-A");
        import(&mut source, &manifest, &options).expect("import works");

        let records = manifest.imported().expect("query works");
        let first = options.archive_root.join(&records[0].destination);
        let second = options.archive_root.join(&records[1].destination);

        // Simulate bit rot, and a file deleted behind our back.
        std::fs::write(&first, b"rotted").expect("the file can be overwritten");
        std::fs::remove_file(&second).expect("the file can be removed");

        let report = verify(&manifest, &options).expect("verify works");
        assert_eq!(report.corrupt.len(), 1, "corruption was detected");
        assert_eq!(report.missing.len(), 1, "the missing file was detected");
        assert_eq!(report.ok, report.checked - 2);
    }

    #[test]
    fn nothing_is_left_in_the_staging_area_after_a_clean_run() {
        let scratch = fixture();
        let options = options(&scratch);
        let manifest = open_manifest(&options);
        let mut source = LocalDirSource::new(scratch.join("device"), "DEVICE-A");
        import(&mut source, &manifest, &options).expect("import works");

        let mut leftovers = Vec::new();
        walk(&options.staging_dir(), &mut leftovers);
        assert!(leftovers.is_empty(), "staged files were left behind: {leftovers:?}");
    }

    /// All three --heic modes, driven through the real engine with a real
    /// HEIF file. This is what proves the mode semantics rather than assuming
    /// them: what is kept, what is converted, and that a thumbnail always
    /// exists for the grid in M4.
    #[cfg(feature = "heic")]
    #[test]
    fn heic_modes_keep_exactly_what_they_promise() {
        for (mode, keeps_heic, wants_jpeg) in [
            (HeicMode::Original, true, false),
            (HeicMode::Jpeg, false, true),
            (HeicMode::Both, true, true),
        ] {
            let scratch = Scratch::new("importer-heic-mode");
            let heic = scratch.join("device/DCIM/100APPLE/IMG_0100.HEIC");
            if crate::media::write_test_heif(&heic, 64, 48).is_none() {
                eprintln!("skipped: libheif has no usable encoder plugin on this machine");
                return;
            }

            let mut options = ImportOptions::new(scratch.join("archive"));
            options.heic = mode;
            let manifest = open_manifest(&options);
            let mut source = LocalDirSource::new(scratch.join("device"), "DEVICE-A");

            let report = import(&mut source, &manifest, &options).expect("import works");
            assert_eq!(report.imported, 1, "{mode:?} imported nothing: {:?}", report.skipped);
            assert!(
                report.warnings.is_empty(),
                "{mode:?} produced conversion warnings: {:?}",
                report.warnings
            );

            let mut archived = Vec::new();
            walk(&options.archive_root, &mut archived);
            let names: Vec<String> = archived
                .iter()
                .filter(|p| !p.to_string_lossy().contains(".labuh"))
                .map(|p| p.file_name().unwrap_or_default().to_string_lossy().into_owned())
                .collect();

            assert_eq!(
                names.iter().any(|n| n == "IMG_0100.HEIC"),
                keeps_heic,
                "{mode:?}: wrong decision about keeping the original, archive holds {names:?}"
            );
            assert_eq!(
                names.iter().any(|n| n == "IMG_0100.jpg"),
                wants_jpeg,
                "{mode:?}: wrong decision about the JPEG, archive holds {names:?}"
            );
            assert_eq!(
                report.jpegs_written,
                usize::from(wants_jpeg),
                "{mode:?}: jpegs_written disagrees with the archive"
            );

            // Whatever the mode, the grid still needs a thumbnail.
            let mut thumbs = Vec::new();
            walk(&options.thumbnail_dir(), &mut thumbs);
            assert_eq!(thumbs.len(), 1, "{mode:?}: expected one cached thumbnail");

            // And the archived file is the one the manifest points at.
            let records = manifest.imported().expect("query works");
            assert_eq!(records.len(), 1);
            let pointed_at = options.archive_root.join(&records[0].destination);
            assert!(
                pointed_at.exists(),
                "{mode:?}: manifest points at {} which is not there",
                pointed_at.display()
            );
        }
    }

    /// A HEIC the decoder cannot read must still reach the archive. Losing a
    /// photo because we could not make a JPEG of it would be the worst
    /// possible trade.
    #[test]
    fn an_undecodable_heic_is_still_copied_and_only_warned_about() {
        let scratch = Scratch::new("importer-bad-heic");
        // Valid-looking name, contents libheif cannot possibly decode. This is
        // what ProRAW or an unknown Apple variant looks like to us.
        scratch.file("device/DCIM/100APPLE/IMG_0200.HEIC", b"not really a HEIC file at all");

        let options = ImportOptions::new(scratch.join("archive"));
        let manifest = open_manifest(&options);
        let mut source = LocalDirSource::new(scratch.join("device"), "DEVICE-A");

        let report = import(&mut source, &manifest, &options).expect("import works");
        assert_eq!(report.imported, 1, "the file still has to be archived");
        assert!(report.skipped.is_empty(), "a decode failure is not a skip");
        assert_eq!(report.warnings.len(), 1, "but it is reported");
        assert_eq!(report.jpegs_written, 0);

        let records = manifest.imported().expect("query works");
        let archived = options.archive_root.join(&records[0].destination);
        assert!(archived.exists(), "the original must be on disk");
        assert_eq!(
            archived.file_name().unwrap_or_default(),
            "IMG_0200.HEIC",
            "the original keeps its name"
        );

        // No empty JPEG left sitting in the archive pretending to be a photo.
        let mut archived_all = Vec::new();
        walk(&options.archive_root, &mut archived_all);
        assert!(
            archived_all.iter().all(|p| p.extension().unwrap_or_default() != "jpg"
                || p.to_string_lossy().contains(".labuh")),
            "an empty JPEG placeholder was left behind: {archived_all:?}"
        );
    }

    #[test]
    fn headline_reads_like_the_brief_asks() {
        let report = ImportReport {
            imported: 327,
            bytes: 1_200_000_000,
            live_photos: 4,
            skipped: vec![Skipped {
                source_path: "/DCIM/100APPLE/IMG_9999.HEIC".into(),
                file_name: "IMG_9999.HEIC".into(),
                reason: "decode failed".into(),
                next_step: "Run it again.",
            }],
            verified: true,
            ..Default::default()
        };
        let headline = report.headline();
        assert!(headline.contains("327 new files"), "{headline}");
        assert!(headline.contains("1.2 GB"), "{headline}");
        assert!(headline.contains("4 Live Photos"), "{headline}");
        assert!(headline.contains("1 skipped because of errors"), "{headline}");
        assert!(headline.contains("all verified"), "{headline}");
    }

    fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
        let Ok(entries) = std::fs::read_dir(dir) else { return };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                walk(&path, out);
            } else {
                out.push(path);
            }
        }
    }
}
