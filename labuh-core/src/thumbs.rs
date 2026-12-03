//! Thumbnails for the grid: making them cheaply, and keeping them.
//!
//! Two ideas carry this module.
//!
//! **Decode as little as possible.** A grid tile is 256 px, so decoding a
//! 12-megapixel photo in full to shrink it is largely wasted work. HEIC files
//! usually carry their own small preview image, and that shortcut is taken.
//! JPEG has no such shortcut here: zune-jpeg 0.5.15 accepts a `JpegScale`
//! option but its decoder never reads it, so a JPEG is decoded in full and
//! then resized. Measured, not assumed — the test below would fail if a later
//! version started honouring the option, which would be the moment to use it.
//!
//! **Never build the same thumbnail twice.** Cached on disk under a key made
//! from the file's identity, so closing and reopening the app costs nothing.

use std::path::{Path, PathBuf};

use crate::error::{Error, Result};
use crate::media::{self, DecodedImage};

/// Grid tiles are 256 px on the long edge, per the brief.
pub const THUMBNAIL_EDGE: u32 = 256;
/// Thumbnails are small and glanced at, never studied.
const THUMBNAIL_QUALITY: u8 = 78;

/// What a file can offer the grid.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Previewable {
    /// We can decode it into a picture.
    Image,
    /// Real content, but a still frame would need a video decoder, which would
    /// mean dragging in ffmpeg. The grid draws a marked placeholder instead.
    Video,
    /// Sidecar data or a format we do not read. Never shown as a tile.
    NotMedia,
}

/// Decides, from the name alone, what the grid should do with a file.
///
/// Extension only, deliberately: this is called for every file in a library of
/// thousands before anything has been read, so it must not touch the device.
pub fn previewable(file_name: &str) -> Previewable {
    let ext = file_name
        .rsplit_once('.')
        .map(|(_, e)| e.to_ascii_lowercase())
        .unwrap_or_default();

    match ext.as_str() {
        "heic" | "heif" | "jpg" | "jpeg" | "png" => Previewable::Image,
        "mov" | "mp4" | "m4v" | "avi" => Previewable::Video,
        _ => Previewable::NotMedia,
    }
}

/// A thumbnail store on disk.
#[derive(Clone, Debug)]
pub struct ThumbnailCache {
    root: PathBuf,
}

impl ThumbnailCache {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    /// A stable name for one file's thumbnail.
    ///
    /// Built from what identifies the file rather than from its contents,
    /// because the contents are on the far side of a USB cable and hashing
    /// them would defeat the point. Size and modification time are in the key
    /// so an edited photo gets a new thumbnail instead of a stale one.
    pub fn key(device_id: &str, path: &str, size: u64, modified_secs: i64) -> String {
        let mut hasher = blake3::Hasher::new();
        hasher.update(device_id.as_bytes());
        hasher.update(b"\0");
        hasher.update(path.as_bytes());
        hasher.update(b"\0");
        hasher.update(&size.to_le_bytes());
        hasher.update(&modified_secs.to_le_bytes());
        hasher.finalize().to_hex().to_string()
    }

    /// Where a key's JPEG lives. Two hex characters of fan-out keeps any one
    /// directory to a few hundred entries for a library of tens of thousands.
    pub fn path_for(&self, key: &str) -> PathBuf {
        let prefix = &key[..2.min(key.len())];
        self.root.join(prefix).join(format!("{key}.jpg"))
    }

    pub fn contains(&self, key: &str) -> bool {
        self.path_for(key).is_file()
    }

    /// The cached JPEG bytes, if this thumbnail has been made before.
    pub fn load(&self, key: &str) -> Option<Vec<u8>> {
        std::fs::read(self.path_for(key)).ok()
    }

    pub fn store(&self, key: &str, jpeg: &[u8]) -> Result<()> {
        let path = self.path_for(key);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|source| Error::WriteDestination {
                path: parent.to_path_buf(),
                source,
            })?;
        }
        std::fs::write(&path, jpeg).map_err(|source| Error::WriteDestination {
            path,
            source,
        })
    }

    /// Makes the thumbnail for a local file and stores it, returning the JPEG.
    ///
    /// `file_name` is the name the file has on the device, which is not
    /// necessarily the name of `source`: a file fetched for previewing lands
    /// in a scratch path with a neutral extension. The format is decided from
    /// `file_name`, because that is the one that says what the bytes are.
    ///
    /// The caller is expected to have already checked [`Self::load`]; this
    /// always does the work.
    pub fn build_from_file(&self, key: &str, source: &Path, file_name: &str) -> Result<Vec<u8>> {
        let image = decode_for_thumbnail(source, file_name)?;
        let small = media::thumbnail(&image, THUMBNAIL_EDGE)?;

        let jpeg_path = self.path_for(key);
        media::write_jpeg(&small, None, &jpeg_path, THUMBNAIL_QUALITY)?;

        std::fs::read(&jpeg_path).map_err(|source| Error::ReadSource {
            path: jpeg_path.display().to_string(),
            source,
        })
    }
}

/// Decodes a cached thumbnail's JPEG bytes back into pixels.
///
/// Lives here rather than in the GUI so that the front end never needs an
/// image decoder of its own: it receives pixels and uploads them. That is
/// what keeps "the UI thread never decodes an image" true rather than merely
/// intended.
pub fn decode_cached(jpeg: &[u8]) -> Result<DecodedImage> {
    use zune_jpeg::JpegDecoder;
    use zune_jpeg::zune_core::colorspace::ColorSpace;
    use zune_jpeg::zune_core::options::DecoderOptions;

    let fail = |reason: String| Error::Decode { path: "<cached thumbnail>".into(), reason };

    let options = DecoderOptions::default().jpeg_set_out_colorspace(ColorSpace::RGB);
    let mut decoder = JpegDecoder::new_with_options(std::io::Cursor::new(jpeg), options);
    let pixels = decoder.decode().map_err(|e| fail(e.to_string()))?;
    let info = decoder.info().ok_or_else(|| fail("no JPEG header".to_string()))?;

    DecodedImage::new(u32::from(info.width), u32::from(info.height), pixels)
        .map_err(|e| fail(e.to_string()))
}

/// Decodes a file to pixels, taking the cheapest route each format offers.
///
/// The format comes from `file_name`, not from `path`. They differ whenever a
/// file is fetched into a scratch location to be previewed, and trusting the
/// scratch name instead would mean refusing every single file as "not an
/// image" — which is exactly what happened before this parameter existed.
pub fn decode_for_thumbnail(path: &Path, file_name: &str) -> Result<DecodedImage> {
    let name = file_name.to_string();

    match previewable(&name) {
        Previewable::Image => {}
        Previewable::Video => {
            return Err(Error::Decode {
                path: path.display().to_string(),
                reason: "video thumbnails would need a video decoder".to_string(),
            });
        }
        Previewable::NotMedia => {
            return Err(Error::Decode {
                path: path.display().to_string(),
                reason: "not an image".to_string(),
            });
        }
    }

    let ext = name
        .rsplit_once('.')
        .map(|(_, e)| e.to_ascii_lowercase())
        .unwrap_or_default();

    match ext.as_str() {
        "heic" | "heif" => decode_heic_small(path),
        "png" => decode_png(path),
        _ => decode_jpeg_small(path),
    }
}

/// HEIC, preferring the thumbnail image the file already carries.
#[cfg(feature = "heic")]
fn decode_heic_small(path: &Path) -> Result<DecodedImage> {
    match media::decode_heic_thumbnail(path, THUMBNAIL_EDGE) {
        Ok(image) => Ok(image),
        // No embedded thumbnail, or one too small to be useful: pay for the
        // full decode rather than show nothing.
        Err(_) => media::decode_heic(path).map(|(image, _exif)| image),
    }
}

#[cfg(not(feature = "heic"))]
fn decode_heic_small(path: &Path) -> Result<DecodedImage> {
    Err(Error::Decode {
        path: path.display().to_string(),
        reason: "this build has no HEIC support (feature \"heic\" was disabled)".to_string(),
    })
}

/// JPEG, forced to plain RGB.
///
/// Decoded in full and resized afterwards. zune-jpeg 0.5.15 exposes a
/// `JpegScale` option through zune-core but its decoder never reads it, so
/// asking for an eighth-scale decode silently returns the full image. Rather
/// than ship a comment claiming a saving that does not happen, this decodes
/// honestly; `scaled_decoding_is_not_available_yet` below is the tripwire for
/// when that changes.
fn decode_jpeg_small(path: &Path) -> Result<DecodedImage> {
    use zune_jpeg::JpegDecoder;
    use zune_jpeg::zune_core::colorspace::ColorSpace;
    use zune_jpeg::zune_core::options::DecoderOptions;

    let display = path.display().to_string();
    let fail = |reason: String| Error::Decode { path: display.clone(), reason };

    let bytes = std::fs::read(path).map_err(|source| Error::ReadSource {
        path: display.clone(),
        source,
    })?;

    // Forcing RGB means the caller never has to care what the file used.
    let options = DecoderOptions::default().jpeg_set_out_colorspace(ColorSpace::RGB);

    // zune's reader wants Seek, so the bytes go through a cursor.
    let mut decoder =
        JpegDecoder::new_with_options(std::io::Cursor::new(bytes.as_slice()), options);
    let pixels = decoder.decode().map_err(|e| fail(e.to_string()))?;
    let info = decoder
        .info()
        .ok_or_else(|| fail("no JPEG header".to_string()))?;

    DecodedImage::new(u32::from(info.width), u32::from(info.height), pixels)
        .map_err(|e| fail(e.to_string()))
}

/// PNG. Screenshots are a large part of a real iPhone library, and they are
/// all PNG, so this path matters as much as the photo ones.
fn decode_png(path: &Path) -> Result<DecodedImage> {
    use png::{ColorType, Transformations};

    let display = path.display().to_string();
    let fail = |reason: String| Error::Decode { path: display.clone(), reason };

    let file = std::fs::File::open(path).map_err(|source| Error::ReadSource {
        path: display.clone(),
        source,
    })?;

    let mut decoder = png::Decoder::new(std::io::BufReader::new(file));
    // Expand palettes and low bit depths, and bring 16-bit down to 8, so what
    // comes out is always plain 8-bit samples.
    decoder.set_transformations(Transformations::EXPAND | Transformations::STRIP_16);

    let mut reader = decoder.read_info().map_err(|e| fail(e.to_string()))?;
    let buffer_size = reader
        .output_buffer_size()
        .ok_or_else(|| fail("PNG reports no output size".to_string()))?;
    let mut buffer = vec![0u8; buffer_size];
    let info = reader.next_frame(&mut buffer).map_err(|e| fail(e.to_string()))?;

    let pixels = &buffer[..info.buffer_size()];
    let count = (info.width as usize) * (info.height as usize);

    // Flatten whatever came out to packed RGB. Alpha is dropped rather than
    // composited: a thumbnail on an opaque tile has nothing to blend with.
    let rgb = match info.color_type {
        ColorType::Rgb => pixels.to_vec(),
        ColorType::Rgba => {
            let mut out = Vec::with_capacity(count * 3);
            for px in pixels.as_chunks::<4>().0 {
                out.extend_from_slice(&px[..3]);
            }
            out
        }
        ColorType::Grayscale => {
            let mut out = Vec::with_capacity(count * 3);
            for g in pixels {
                out.extend_from_slice(&[*g, *g, *g]);
            }
            out
        }
        ColorType::GrayscaleAlpha => {
            let mut out = Vec::with_capacity(count * 3);
            for px in pixels.as_chunks::<2>().0 {
                out.extend_from_slice(&[px[0], px[0], px[0]]);
            }
            out
        }
        other => {
            return Err(fail(format!("unsupported PNG colour type {other:?}")));
        }
    };

    DecodedImage::new(info.width, info.height, rgb).map_err(|e| fail(e.to_string()))
}
