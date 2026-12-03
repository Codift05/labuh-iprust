//! The record of what has already been imported.
//!
//! Everything incremental about Labuh rests on this table. The rule that makes
//! it work is the unique key: device id + file name + size + hash.
//!
//!   * hash is in the key, so the same photo moved to another folder on the
//!     device is recognised and not imported twice;
//!   * name and size are in the key, so two genuinely different photos that
//!     happen to share a name cannot overwrite each other.
//!
//! A row is written only after the file is fully on disk and verified. An
//! interrupted run therefore leaves no row claiming success for a file that
//! never finished.

use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};

use rusqlite::{Connection, OptionalExtension, params};

use crate::error::Result;

/// What happened to one file, as recorded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ImportStatus {
    /// Copied and verified.
    Imported,
    /// Tried and failed. Kept so the user can trace what was skipped.
    Failed,
}

impl ImportStatus {
    fn as_str(self) -> &'static str {
        match self {
            ImportStatus::Imported => "imported",
            ImportStatus::Failed => "failed",
        }
    }

    fn from_str(value: &str) -> Self {
        match value {
            "imported" => ImportStatus::Imported,
            _ => ImportStatus::Failed,
        }
    }
}

/// Where the capture date came from. Recorded because a date guessed from the
/// filesystem is worth less than one read from EXIF, and the user deserves to
/// know which photos are filed on a guess.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DateSource {
    Exif,
    FileModified,
}

impl DateSource {
    fn as_str(self) -> &'static str {
        match self {
            DateSource::Exif => "exif",
            DateSource::FileModified => "file_modified",
        }
    }

    fn from_str(value: &str) -> Self {
        match value {
            "exif" => DateSource::Exif,
            _ => DateSource::FileModified,
        }
    }
}

#[derive(Clone, Debug)]
pub struct Record {
    pub device_id: String,
    /// Where it came from on the device.
    pub source_path: String,
    pub file_name: String,
    pub size: u64,
    /// Capture time, seconds since the Unix epoch.
    pub captured_at: i64,
    pub date_source: DateSource,
    pub blake3: String,
    /// Where it landed, relative to the archive root.
    pub destination: PathBuf,
    /// When the import happened, seconds since the Unix epoch.
    pub imported_at: i64,
    pub status: ImportStatus,
    /// Shared stem of a Live Photo pair, e.g. `IMG_0001`. `None` otherwise.
    pub live_photo_group: Option<String>,
    /// Why it failed, when it failed.
    pub error: Option<String>,
}

/// Summary for `labuh status`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Summary {
    pub imported: u64,
    pub failed: u64,
    pub total_bytes: u64,
    pub live_photos: u64,
    pub dated_from_file: u64,
}

/// The connection lives behind a mutex so `&Manifest` can be handed to every
/// rayon worker. SQLite is a single connection here by choice — the writes are
/// tiny and serialising them costs nothing next to decoding a photo — and this
/// keeps that fact inside the module instead of leaking into the engine's API.
#[derive(Debug)]
pub struct Manifest {
    conn: Mutex<Connection>,
}

impl Manifest {
    pub const FILE_NAME: &'static str = "labuh-manifest.sqlite";

    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let conn = Connection::open(path)?;
        Self::from_connection(conn)
    }

    #[cfg(test)]
    pub fn in_memory() -> Result<Self> {
        Self::from_connection(Connection::open_in_memory()?)
    }

    fn from_connection(conn: Connection) -> Result<Self> {
        // WAL keeps a reader (the GUI, later) from blocking the importer.
        // A failure here is not fatal: the default journal still works.
        let _ = conn.pragma_update(None, "journal_mode", "WAL");
        conn.pragma_update(None, "synchronous", "NORMAL")?;

        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS files (
                 id               INTEGER PRIMARY KEY,
                 device_id        TEXT    NOT NULL,
                 source_path      TEXT    NOT NULL,
                 file_name        TEXT    NOT NULL,
                 size             INTEGER NOT NULL,
                 captured_at      INTEGER NOT NULL,
                 date_source      TEXT    NOT NULL,
                 blake3           TEXT    NOT NULL,
                 destination      TEXT    NOT NULL,
                 imported_at      INTEGER NOT NULL,
                 status           TEXT    NOT NULL,
                 live_photo_group TEXT,
                 error            TEXT,
                 UNIQUE (device_id, file_name, size, blake3)
             );
             CREATE INDEX IF NOT EXISTS files_skip_lookup
                 ON files (device_id, file_name, size, status);
             CREATE INDEX IF NOT EXISTS files_live_photo
                 ON files (device_id, live_photo_group);",
        )?;
        Ok(Self { conn: Mutex::new(conn) })
    }

    fn conn(&self) -> Result<MutexGuard<'_, Connection>> {
        self.conn.lock().map_err(|_| crate::error::Error::ManifestPoisoned)
    }

    /// Records one finished file. Called last in the pipeline, never earlier.
    ///
    /// Returns false when the row was already there, which happens when the
    /// same content is reached by a second path on the device.
    pub fn record(&self, record: &Record) -> Result<bool> {
        let changed = self.conn()?.execute(
            "INSERT OR IGNORE INTO files (
                 device_id, source_path, file_name, size, captured_at, date_source,
                 blake3, destination, imported_at, status, live_photo_group, error
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
            params![
                record.device_id,
                record.source_path,
                record.file_name,
                record.size as i64,
                record.captured_at,
                record.date_source.as_str(),
                record.blake3,
                record.destination.to_string_lossy(),
                record.imported_at,
                record.status.as_str(),
                record.live_photo_group,
                record.error,
            ],
        )?;
        Ok(changed > 0)
    }

    /// The cheap pre-copy check: has this exact file already been imported?
    ///
    /// Hash is not available before copying, so the scan matches on device,
    /// name and size. Two different photos sharing both a name and an exact
    /// byte size on one device would be missed here; the unique key is what
    /// catches that, and `labuh verify` is what surfaces it.
    pub fn is_imported(&self, device_id: &str, file_name: &str, size: u64) -> Result<bool> {
        let found: Option<i64> = self
            .conn()?
            .query_row(
                "SELECT 1 FROM files
                 WHERE device_id = ?1 AND file_name = ?2 AND size = ?3 AND status = 'imported'
                 LIMIT 1",
                params![device_id, file_name, size as i64],
                |row| row.get(0),
            )
            .optional()?;
        Ok(found.is_some())
    }

    /// Where this content already lives in the archive, if it does.
    ///
    /// Used when the same photo turns up under a second path on the device:
    /// the new path still gets a manifest row pointing at the existing file,
    /// so later runs skip it during the scan instead of copying and hashing it
    /// again every single time.
    pub fn destination_for_hash(
        &self,
        device_id: &str,
        blake3: &str,
    ) -> Result<Option<PathBuf>> {
        let found: Option<String> = self
            .conn()?
            .query_row(
                "SELECT destination FROM files
                 WHERE device_id = ?1 AND blake3 = ?2 AND status = 'imported'
                 LIMIT 1",
                params![device_id, blake3],
                |row| row.get(0),
            )
            .optional()?;
        Ok(found.map(PathBuf::from))
    }

    pub fn has_hash(&self, device_id: &str, blake3: &str) -> Result<bool> {
        let found: Option<i64> = self
            .conn()?
            .query_row(
                "SELECT 1 FROM files WHERE device_id = ?1 AND blake3 = ?2 AND status = 'imported' LIMIT 1",
                params![device_id, blake3],
                |row| row.get(0),
            )
            .optional()?;
        Ok(found.is_some())
    }

    /// Everything recorded as imported, for `labuh verify`.
    pub fn imported(&self) -> Result<Vec<Record>> {
        self.select("status = 'imported'")
    }

    /// Everything that failed, so a skipped file can be traced rather than
    /// merely counted.
    pub fn failures(&self) -> Result<Vec<Record>> {
        self.select("status = 'failed'")
    }

    fn select(&self, predicate: &str) -> Result<Vec<Record>> {
        let sql = format!(
            "SELECT device_id, source_path, file_name, size, captured_at, date_source,
                    blake3, destination, imported_at, status, live_photo_group, error
             FROM files WHERE {predicate} ORDER BY destination"
        );
        let conn = self.conn()?;
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map([], |row| {
            Ok(Record {
                device_id: row.get(0)?,
                source_path: row.get(1)?,
                file_name: row.get(2)?,
                size: row.get::<_, i64>(3)? as u64,
                captured_at: row.get(4)?,
                date_source: DateSource::from_str(&row.get::<_, String>(5)?),
                blake3: row.get(6)?,
                destination: PathBuf::from(row.get::<_, String>(7)?),
                imported_at: row.get(8)?,
                status: ImportStatus::from_str(&row.get::<_, String>(9)?),
                live_photo_group: row.get(10)?,
                error: row.get(11)?,
            })
        })?;

        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    /// Replaces the failure rows for one device, so a retry does not pile up
    /// duplicate failures for the same file. Imported rows are never touched.
    pub fn clear_failures(&self, device_id: &str) -> Result<()> {
        self.conn()?.execute(
            "DELETE FROM files WHERE device_id = ?1 AND status = 'failed'",
            params![device_id],
        )?;
        Ok(())
    }

    pub fn summary(&self) -> Result<Summary> {
        let conn = self.conn()?;
        let (imported, total_bytes): (u64, u64) = conn.query_row(
            "SELECT COUNT(*), COALESCE(SUM(size), 0) FROM files WHERE status = 'imported'",
            [],
            |row| Ok((row.get::<_, i64>(0)? as u64, row.get::<_, i64>(1)? as u64)),
        )?;
        let failed: u64 = conn.query_row(
            "SELECT COUNT(*) FROM files WHERE status = 'failed'",
            [],
            |row| Ok(row.get::<_, i64>(0)? as u64),
        )?;
        // A Live Photo is one thing to a person even though it is two files.
        let live_photos: u64 = conn.query_row(
            "SELECT COUNT(DISTINCT live_photo_group) FROM files
             WHERE status = 'imported' AND live_photo_group IS NOT NULL",
            [],
            |row| Ok(row.get::<_, i64>(0)? as u64),
        )?;
        let dated_from_file: u64 = conn.query_row(
            "SELECT COUNT(*) FROM files WHERE status = 'imported' AND date_source = 'file_modified'",
            [],
            |row| Ok(row.get::<_, i64>(0)? as u64),
        )?;

        Ok(Summary { imported, failed, total_bytes, live_photos, dated_from_file })
    }
}
