//! Where files come from.
//!
//! The engine never talks to an iPhone directly: it talks to a [`FileSource`].
//! That is what lets the whole importer be tested against a fixture directory,
//! and it is also the escape hatch if AFC turns out not to work — an ifuse
//! source would be a third implementation and the engine would not change.
//!
//! The trait is deliberately synchronous even though `idevice` is async. The
//! transfer stage is sequential anyway (it is bound by the USB cable, not by
//! the CPU), and a sync trait keeps the importer, its rayon stage and its tests
//! free of runtime plumbing. The AFC implementation owns a Tokio runtime and
//! blocks on it internally.

use std::io::Write;
use std::path::Path;
use std::time::SystemTime;

use crate::error::{Error, Result};

/// One file seen on the source, before anything has been copied.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SourceEntry {
    /// Path as the source names it, e.g. `/DCIM/100APPLE/IMG_0001.HEIC`.
    pub path: String,
    /// Basename, e.g. `IMG_0001.HEIC`.
    pub file_name: String,
    pub size: u64,
    pub modified: SystemTime,
}

impl SourceEntry {
    /// The filename without its extension. Live Photos are an image and a
    /// video sharing this stem, which is the only link between them.
    pub fn stem(&self) -> &str {
        match self.file_name.rsplit_once('.') {
            Some((stem, _)) => stem,
            None => &self.file_name,
        }
    }

    pub fn extension_lower(&self) -> String {
        match self.file_name.rsplit_once('.') {
            Some((_, ext)) => ext.to_ascii_lowercase(),
            None => String::new(),
        }
    }

    pub fn is_image(&self) -> bool {
        matches!(
            self.extension_lower().as_str(),
            "heic" | "heif" | "jpg" | "jpeg" | "png" | "dng" | "tif" | "tiff"
        )
    }

    pub fn is_video(&self) -> bool {
        matches!(self.extension_lower().as_str(), "mov" | "mp4" | "m4v" | "avi")
    }

    pub fn is_heic(&self) -> bool {
        matches!(self.extension_lower().as_str(), "heic" | "heif")
    }
}

/// A place files can be read from.
pub trait FileSource: Send {
    /// Stable identifier for the device or folder behind this source. It goes
    /// into the manifest, so the same photo on two different iPhones stays two
    /// separate records.
    fn device_id(&self) -> &str;

    /// Every file worth importing, already excluding the caches we never want.
    fn list(&mut self) -> Result<Vec<SourceEntry>>;

    /// Streams one file into `sink`, returning how many bytes were written.
    ///
    /// Push-based rather than handing back a reader, for two reasons: it makes
    /// it impossible to accidentally buffer a whole file — a 4K iPhone video
    /// is several gigabytes — and it lets a device-backed source close its
    /// file handle properly instead of leaking one per file across an import
    /// of thousands.
    fn copy_to(&mut self, path: &str, sink: &mut dyn Write) -> Result<u64>;

    /// A small preview the source already holds for this file, if any.
    ///
    /// iOS keeps a thumbnail for every asset, videos included, which is why
    /// the grid can show a video at all: pulling a still frame out of an MOV
    /// would mean a video decoder, and a 56 KB JPEG the phone already made is
    /// both free and better. Sources with nothing to offer return None and
    /// the caller falls back to fetching the original.
    fn preview_path(&self, _path: &str) -> Option<String> {
        None
    }
}

/// PhotoData holds thumbnails and caches. Copying it can double the size of
/// the archive for no benefit, so no source ever returns anything from it.
pub const EXCLUDED_DIRS: [&str; 3] = ["PhotoData", ".Trashes", ".labuh-partial"];

fn is_excluded(path: &str) -> bool {
    path.split('/')
        .any(|part| EXCLUDED_DIRS.contains(&part))
}

// ------------------------------------------------------------- local fixture

/// A directory on this machine standing in for a device.
///
/// This is what the test suite imports from, and it is also genuinely useful:
/// it is how the M0 rsync archive can be re-imported into the real layout
/// without plugging anything in.
#[derive(Debug)]
pub struct LocalDirSource {
    root: std::path::PathBuf,
    device_id: String,
}

impl LocalDirSource {
    pub fn new(root: impl AsRef<Path>, device_id: impl Into<String>) -> Self {
        Self {
            root: root.as_ref().to_path_buf(),
            device_id: device_id.into(),
        }
    }

    fn walk(&self, dir: &Path, out: &mut Vec<SourceEntry>) -> Result<()> {
        let entries = std::fs::read_dir(dir).map_err(|source| Error::ReadSource {
            path: dir.display().to_string(),
            source,
        })?;

        for entry in entries {
            let entry = entry.map_err(|source| Error::ReadSource {
                path: dir.display().to_string(),
                source,
            })?;
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().into_owned();

            if EXCLUDED_DIRS.contains(&name.as_str()) {
                continue;
            }

            let meta = match entry.metadata() {
                Ok(meta) => meta,
                // A file that vanished mid-scan is not a reason to abort the
                // whole scan; the importer's rule is skip and carry on.
                Err(_) => continue,
            };

            if meta.is_dir() {
                self.walk(&path, out)?;
            } else if meta.is_file() {
                out.push(SourceEntry {
                    path: path.to_string_lossy().into_owned(),
                    file_name: name,
                    size: meta.len(),
                    modified: meta.modified().unwrap_or(SystemTime::UNIX_EPOCH),
                });
            }
        }
        Ok(())
    }
}

impl FileSource for LocalDirSource {
    fn device_id(&self) -> &str {
        &self.device_id
    }

    fn list(&mut self) -> Result<Vec<SourceEntry>> {
        let mut out = Vec::new();
        self.walk(&self.root.clone(), &mut out)?;
        out.retain(|entry| !is_excluded(&entry.path));
        out.sort_by(|a, b| a.path.cmp(&b.path));
        Ok(out)
    }

    fn copy_to(&mut self, path: &str, sink: &mut dyn Write) -> Result<u64> {
        let mut file = std::fs::File::open(path).map_err(|source| Error::ReadSource {
            path: path.to_string(),
            source,
        })?;
        // io::copy streams through a fixed buffer; it never holds the file.
        std::io::copy(&mut file, sink).map_err(|source| Error::ReadSource {
            path: path.to_string(),
            source,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::Scratch;

    fn entry(name: &str) -> SourceEntry {
        SourceEntry {
            path: format!("/DCIM/100APPLE/{name}"),
            file_name: name.to_string(),
            size: 1,
            modified: SystemTime::UNIX_EPOCH,
        }
    }

    #[test]
    fn classifies_apple_media_by_extension() {
        assert!(entry("IMG_0001.HEIC").is_heic());
        assert!(entry("IMG_0001.HEIC").is_image());
        assert!(entry("IMG_0001.heic").is_heic());
        assert!(entry("IMG_0002.JPG").is_image());
        assert!(!entry("IMG_0002.JPG").is_heic());
        assert!(entry("IMG_0001.MOV").is_video());
        assert!(!entry("IMG_0001.MOV").is_image());
        assert!(!entry("IMG_0002.AAE").is_image());
        assert!(!entry("IMG_0002.AAE").is_video());
    }

    #[test]
    fn live_photo_halves_share_a_stem() {
        assert_eq!(entry("IMG_0001.HEIC").stem(), "IMG_0001");
        assert_eq!(entry("IMG_0001.MOV").stem(), "IMG_0001");
        assert_eq!(entry("noextension").stem(), "noextension");
    }

    #[test]
    fn lists_recursively_and_skips_photodata() {
        let scratch = Scratch::new("source-list");
        scratch.file("DCIM/100APPLE/IMG_0001.HEIC", b"a");
        scratch.file("DCIM/100APPLE/IMG_0001.MOV", b"bb");
        scratch.file("DCIM/101APPLE/IMG_0002.JPG", b"ccc");
        scratch.file("DCIM/PhotoData/junk.cache", b"dddd");
        scratch.file("PhotoData/Thumbnails/big.cache", b"eeeee");

        let mut source = LocalDirSource::new(scratch.path(), "fixture");
        let listed = source.list().expect("listing a fixture directory works");

        let names: Vec<&str> = listed.iter().map(|e| e.file_name.as_str()).collect();
        assert_eq!(names, ["IMG_0001.HEIC", "IMG_0001.MOV", "IMG_0002.JPG"]);
        assert!(listed.iter().all(|e| !e.path.contains("PhotoData")));
        assert_eq!(listed[1].size, 2);
    }

    #[test]
    fn streams_a_file_into_a_sink() {
        let scratch = Scratch::new("source-copy");
        scratch.file("DCIM/100APPLE/IMG_0001.HEIC", b"hello");

        let mut source = LocalDirSource::new(scratch.path(), "fixture");
        let listed = source.list().expect("listing works");

        let mut sink = Vec::new();
        let written = source
            .copy_to(&listed[0].path, &mut sink)
            .expect("copying works");
        assert_eq!(written, 5);
        assert_eq!(sink, b"hello");
    }

    #[test]
    fn copying_a_missing_file_reports_where_it_failed() {
        let scratch = Scratch::new("source-missing");
        let mut source = LocalDirSource::new(scratch.path(), "fixture");
        let mut sink = Vec::new();
        let error = source
            .copy_to("/does/not/exist/IMG_0001.HEIC", &mut sink)
            .expect_err("a missing file is an error");
        assert!(error.to_string().contains("IMG_0001.HEIC"));
        assert!(!error.next_step().is_empty());
    }

    #[test]
    fn excluded_dirs_are_matched_as_whole_path_segments() {
        assert!(is_excluded("/DCIM/PhotoData/x.cache"));
        assert!(is_excluded("/PhotoData/x.cache"));
        // A folder that merely starts with the same letters is not a cache.
        assert!(!is_excluded("/DCIM/PhotoDataOfMine/IMG_0001.HEIC"));
        assert!(!is_excluded("/DCIM/100APPLE/IMG_0001.HEIC"));
    }
}
