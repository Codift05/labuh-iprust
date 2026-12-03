//! Decoding HEIC, writing JPEG, and making thumbnails.
//!
//! The rule that shapes this module: **decode once**. A HEIC is decoded a
//! single time and the resulting pixels are used for both the JPEG and the
//! thumbnail. Splitting those into two steps would decode the entire library
//! twice for no benefit, which on eight thousand photos is minutes of CPU
//! thrown away.
//!
//! libheif sits behind the `heic` feature. With it off, everything here except
//! [`decode_heic`] still compiles and is still tested, so the conversion
//! pipeline can be verified on a machine with no libheif-devel installed.

use std::io::BufWriter;
use std::path::Path;

use crate::error::{Error, Result};

/// Pixels in memory: tightly packed 8-bit RGB, no stride padding.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DecodedImage {
    pub width: u32,
    pub height: u32,
    /// `width * height * 3` bytes.
    pub rgb: Vec<u8>,
}

impl DecodedImage {
    pub fn new(width: u32, height: u32, rgb: Vec<u8>) -> Result<Self> {
        let expected = width as usize * height as usize * 3;
        if rgb.len() != expected {
            return Err(Error::Decode {
                path: String::new(),
                reason: format!("expected {expected} bytes of RGB, got {}", rgb.len()),
            });
        }
        Ok(Self { width, height, rgb })
    }
}

/// What one decode produced. Both outputs come from the same pixels.
#[derive(Debug)]
pub struct Converted {
    pub jpeg_bytes: usize,
    pub thumbnail_bytes: usize,
}

/// Thumbnails are ~256 px on the long edge, per the brief.
pub const THUMBNAIL_MAX_EDGE: u32 = 256;
/// Quality for the full-size JPEG. 90 is visually lossless for photographs
/// while staying well under the original HEIC's size advantage.
pub const JPEG_QUALITY: u8 = 90;
/// Thumbnails are small and are never looked at closely.
pub const THUMBNAIL_QUALITY: u8 = 80;

// ------------------------------------------------------------------- decoding

/// Decodes a HEIC file into packed RGB, and returns its raw EXIF block if the
/// file carries one.
///
/// The EXIF block comes back exactly as libheif stored it, minus the four-byte
/// offset prefix that the HEIF spec puts in front of it.
#[cfg(feature = "heic")]
pub fn decode_heic(path: &Path) -> Result<(DecodedImage, Option<Vec<u8>>)> {
    use libheif_rs::{ColorSpace, HeifContext, LibHeif, RgbChroma};

    let display = path.display().to_string();
    let fail = |reason: String| Error::Decode { path: display.clone(), reason };

    let lib = LibHeif::new();
    let ctx = HeifContext::read_from_file(&display).map_err(|e| fail(e.to_string()))?;
    let handle = ctx.primary_image_handle().map_err(|e| fail(e.to_string()))?;

    let exif = extract_exif_block(&handle);

    let image = lib
        .decode(&handle, ColorSpace::Rgb(RgbChroma::Rgb), None)
        .map_err(|e| fail(e.to_string()))?;

    let planes = image.planes();
    let plane = planes
        .interleaved
        .ok_or_else(|| fail("libheif returned no interleaved RGB plane".to_string()))?;

    // libheif pads each row to its own stride; the encoder wants packed rows.
    let width = plane.width;
    let height = plane.height;
    let row_bytes = width as usize * 3;
    let mut rgb = Vec::with_capacity(row_bytes * height as usize);
    for row in 0..height as usize {
        let start = row * plane.stride;
        let end = start + row_bytes;
        let slice = plane
            .data
            .get(start..end)
            .ok_or_else(|| fail(format!("row {row} runs past the decoded buffer")))?;
        rgb.extend_from_slice(slice);
    }

    let decoded = DecodedImage::new(width, height, rgb).map_err(|e| fail(e.to_string()))?;
    Ok((decoded, exif))
}

/// Decodes the small preview image a HEIC already carries, if it has one.
///
/// iPhone HEICs normally embed a thumbnail. Using it turns a twelve-megapixel
/// decode into a tiny one, which is the difference between a grid that fills
/// as you scroll and one that crawls. Fails when there is no embedded image,
/// or when the one on offer is smaller than the tile — the caller then pays
/// for the full decode rather than showing something blurry.
#[cfg(feature = "heic")]
pub fn decode_heic_thumbnail(path: &Path, min_edge: u32) -> Result<DecodedImage> {
    use libheif_rs::{ColorSpace, HeifContext, ItemId, LibHeif, RgbChroma};

    let display = path.display().to_string();
    let fail = |reason: String| Error::Decode { path: display.clone(), reason };

    let lib = LibHeif::new();
    let ctx = HeifContext::read_from_file(&display).map_err(|e| fail(e.to_string()))?;
    let handle = ctx.primary_image_handle().map_err(|e| fail(e.to_string()))?;

    let count = handle.number_of_thumbnails();
    if count == 0 {
        return Err(fail("no embedded thumbnail".to_string()));
    }

    let mut ids: Vec<ItemId> = vec![0; count];
    let found = handle.thumbnail_ids(&mut ids);
    ids.truncate(found);

    // Take the largest embedded thumbnail that is still at least tile sized.
    let mut best: Option<libheif_rs::ImageHandle> = None;
    for id in ids {
        let Ok(thumb) = handle.thumbnail(id) else { continue };
        if thumb.width().max(thumb.height()) < min_edge {
            continue;
        }
        let better = match &best {
            Some(current) => thumb.width() > current.width(),
            None => true,
        };
        if better {
            best = Some(thumb);
        }
    }

    let thumb = best.ok_or_else(|| fail("embedded thumbnail is smaller than a tile".to_string()))?;
    let image = lib
        .decode(&thumb, ColorSpace::Rgb(RgbChroma::Rgb), None)
        .map_err(|e| fail(e.to_string()))?;

    pack_interleaved(&image).map_err(|e| fail(e.to_string()))
}

/// Copies libheif's row-padded plane into a tightly packed RGB buffer.
#[cfg(feature = "heic")]
fn pack_interleaved(image: &libheif_rs::Image) -> Result<DecodedImage> {
    let planes = image.planes();
    let plane = planes.interleaved.ok_or_else(|| Error::Decode {
        path: String::new(),
        reason: "libheif returned no interleaved RGB plane".to_string(),
    })?;

    let row_bytes = plane.width as usize * 3;
    let mut rgb = Vec::with_capacity(row_bytes * plane.height as usize);
    for row in 0..plane.height as usize {
        let start = row * plane.stride;
        let slice = plane
            .data
            .get(start..start + row_bytes)
            .ok_or_else(|| Error::Decode {
                path: String::new(),
                reason: format!("row {row} runs past the decoded buffer"),
            })?;
        rgb.extend_from_slice(slice);
    }

    DecodedImage::new(plane.width, plane.height, rgb)
}

#[cfg(feature = "heic")]
fn extract_exif_block(handle: &libheif_rs::ImageHandle) -> Option<Vec<u8>> {
    for metadata in handle.all_metadata() {
        if metadata.item_type.0 == *b"Exif" {
            // HEIF prefixes the EXIF payload with a four-byte offset to the
            // TIFF header. JPEG's APP1 segment wants the payload itself.
            let raw = metadata.raw_data;
            if raw.len() > 4 {
                return Some(raw[4..].to_vec());
            }
        }
    }
    None
}

// ------------------------------------------------------------------ resizing

/// Scales an image down so its long edge is at most `max_edge`.
///
/// Images already small enough are returned unchanged rather than re-encoded,
/// because upscaling a thumbnail helps nobody.
pub fn thumbnail(image: &DecodedImage, max_edge: u32) -> Result<DecodedImage> {
    use fast_image_resize::images::Image as FirImage;
    use fast_image_resize::{PixelType, ResizeOptions, Resizer};

    let long_edge = image.width.max(image.height);
    if long_edge <= max_edge || long_edge == 0 {
        return Ok(image.clone());
    }

    let scale = max_edge as f64 / long_edge as f64;
    let width = ((image.width as f64 * scale).round() as u32).max(1);
    let height = ((image.height as f64 * scale).round() as u32).max(1);

    let fail = |reason: String| Error::Decode { path: String::new(), reason };

    let src = FirImage::from_vec_u8(image.width, image.height, image.rgb.clone(), PixelType::U8x3)
        .map_err(|e| fail(e.to_string()))?;
    let mut dst = FirImage::new(width, height, PixelType::U8x3);

    Resizer::new()
        .resize(&src, &mut dst, &ResizeOptions::new())
        .map_err(|e| fail(e.to_string()))?;

    DecodedImage::new(width, height, dst.into_vec())
}

// ------------------------------------------------------------------ encoding

/// Writes a JPEG, carrying the EXIF block across when there is one.
pub fn write_jpeg(
    image: &DecodedImage,
    exif: Option<&[u8]>,
    destination: &Path,
    quality: u8,
) -> Result<usize> {
    use jpeg_encoder::{ColorType, Encoder};

    let display = destination.display().to_string();
    let fail = |reason: String| Error::Encode { path: display.clone(), reason };

    let width = u16::try_from(image.width)
        .map_err(|_| fail(format!("image is {} px wide, too wide for JPEG", image.width)))?;
    let height = u16::try_from(image.height)
        .map_err(|_| fail(format!("image is {} px tall, too tall for JPEG", image.height)))?;

    if let Some(parent) = destination.parent() {
        std::fs::create_dir_all(parent).map_err(|source| Error::WriteDestination {
            path: parent.to_path_buf(),
            source,
        })?;
    }

    let mut buffer = Vec::new();
    let mut encoder = Encoder::new(BufWriter::new(&mut buffer), quality);

    if let Some(exif) = exif {
        // APP1 carries EXIF, and the payload must start with this signature.
        let mut segment = Vec::with_capacity(exif.len() + 6);
        segment.extend_from_slice(b"Exif\0\0");
        segment.extend_from_slice(exif);
        encoder.add_app_segment(1, segment).map_err(|e| fail(e.to_string()))?;
    }

    encoder
        .encode(&image.rgb, width, height, ColorType::Rgb)
        .map_err(|e| fail(e.to_string()))?;

    std::fs::write(destination, &buffer).map_err(|source| Error::WriteDestination {
        path: destination.to_path_buf(),
        source,
    })?;

    Ok(buffer.len())
}

/// The whole point of this module: one set of pixels, two outputs.
///
/// Takes already-decoded pixels rather than a path, so the caller decodes
/// exactly once and so this is testable without libheif.
pub fn write_jpeg_and_thumbnail(
    image: &DecodedImage,
    exif: Option<&[u8]>,
    jpeg_path: Option<&Path>,
    thumbnail_path: &Path,
) -> Result<Converted> {
    let jpeg_bytes = match jpeg_path {
        Some(path) => write_jpeg(image, exif, path, JPEG_QUALITY)?,
        None => 0,
    };

    let small = thumbnail(image, THUMBNAIL_MAX_EDGE)?;
    // No EXIF on thumbnails: it would be larger than the image itself.
    let thumbnail_bytes = write_jpeg(&small, None, thumbnail_path, THUMBNAIL_QUALITY)?;

    Ok(Converted { jpeg_bytes, thumbnail_bytes })
}

/// Builds a real HEIF file for tests, using libheif's own encoder.
///
/// Returns `None` when this machine has no encoder plugin, so a test can skip
/// rather than fail for a reason that has nothing to do with our code.
#[cfg(all(test, feature = "heic"))]
pub(crate) fn write_test_heif(path: &Path, width: u32, height: u32) -> Option<()> {
    use libheif_rs::{
        Channel, ColorSpace, CompressionFormat, EncoderQuality, HeifContext, Image as HeifImage,
        LibHeif, RgbChroma,
    };

    let lib = LibHeif::new();
    // Fedora ships an AV1 encoder plugin for libheif but no HEVC one. The
    // container and our decode path are the same either way.
    let mut encoder = lib.encoder_for_format(CompressionFormat::Av1).ok()?;
    encoder.set_quality(EncoderQuality::LossLess).ok()?;

    let mut image = HeifImage::new(width, height, ColorSpace::Rgb(RgbChroma::Rgb)).ok()?;
    image.create_plane(Channel::Interleaved, width, height, 8).ok()?;
    {
        let mut planes = image.planes_mut();
        let plane = planes.interleaved.as_mut()?;
        let stride = plane.stride;
        for y in 0..height as usize {
            for x in 0..width as usize {
                let at = y * stride + x * 3;
                // Left half red, right half blue: a stride mistake moves this
                // boundary, which the assertions can then catch.
                let (r, b) = if x < (width / 2) as usize { (255, 0) } else { (0, 255) };
                plane.data[at] = r;
                plane.data[at + 1] = 0;
                plane.data[at + 2] = b;
            }
        }
    }

    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).ok()?;
    }
    let mut ctx = HeifContext::new().ok()?;
    ctx.encode_image(&image, &mut encoder, None).ok()?;
    ctx.write_to_file(&path.display().to_string()).ok()?;
    Some(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::Scratch;

    fn gradient(width: u32, height: u32) -> DecodedImage {
        let mut rgb = Vec::with_capacity((width * height * 3) as usize);
        for y in 0..height {
            for x in 0..width {
                rgb.push((x % 256) as u8);
                rgb.push((y % 256) as u8);
                rgb.push(128);
            }
        }
        DecodedImage::new(width, height, rgb).expect("gradient is well formed")
    }

    #[test]
    fn rejects_a_buffer_that_does_not_match_its_dimensions() {
        assert!(DecodedImage::new(2, 2, vec![0; 11]).is_err());
        assert!(DecodedImage::new(2, 2, vec![0; 12]).is_ok());
    }

    #[test]
    fn thumbnail_fits_the_long_edge_and_keeps_aspect_ratio() {
        let image = gradient(1024, 768);
        let small = thumbnail(&image, 256).expect("resize works");
        assert_eq!(small.width, 256);
        assert_eq!(small.height, 192);
        assert_eq!(small.rgb.len(), 256 * 192 * 3);
    }

    #[test]
    fn thumbnail_handles_a_portrait_image() {
        let image = gradient(600, 1200);
        let small = thumbnail(&image, 256).expect("resize works");
        assert_eq!(small.height, 256);
        assert_eq!(small.width, 128);
    }

    #[test]
    fn an_image_already_small_is_not_upscaled() {
        let image = gradient(100, 50);
        let small = thumbnail(&image, 256).expect("resize works");
        assert_eq!((small.width, small.height), (100, 50));
    }

    #[test]
    fn writes_a_real_jpeg() {
        let scratch = Scratch::new("media-jpeg");
        let path = scratch.join("out/photo.jpg");
        let written = write_jpeg(&gradient(64, 48), None, &path, JPEG_QUALITY)
            .expect("encoding works");

        let bytes = std::fs::read(&path).expect("file exists");
        assert_eq!(bytes.len(), written);
        // SOI marker: every JPEG starts with these two bytes.
        assert_eq!(&bytes[0..2], &[0xFF, 0xD8]);
        // EOI marker.
        assert_eq!(&bytes[bytes.len() - 2..], &[0xFF, 0xD9]);
    }

    #[test]
    fn carries_the_exif_block_into_the_jpeg() {
        let scratch = Scratch::new("media-exif");
        let path = scratch.join("photo.jpg");
        // A minimal little-endian TIFF header is enough to prove the bytes
        // travel; parsing it back is nom-exif's job, not ours.
        let exif: Vec<u8> = b"II\x2a\x00\x08\x00\x00\x00LABUHMARKER".to_vec();

        write_jpeg(&gradient(32, 32), Some(&exif), &path, JPEG_QUALITY)
            .expect("encoding works");

        let bytes = std::fs::read(&path).expect("file exists");
        let needle = b"Exif\0\0";
        assert!(
            bytes.windows(needle.len()).any(|w| w == needle),
            "the APP1 Exif signature is missing"
        );
        assert!(
            bytes.windows(11).any(|w| w == b"LABUHMARKER"),
            "the EXIF payload did not survive into the JPEG"
        );
    }

    #[test]
    fn one_decode_produces_both_outputs() {
        let scratch = Scratch::new("media-both");
        let jpeg = scratch.join("2026/2026-11/IMG_0001.jpg");
        let thumb = scratch.join("cache/IMG_0001.jpg");

        let converted =
            write_jpeg_and_thumbnail(&gradient(800, 600), None, Some(&jpeg), &thumb)
                .expect("conversion works");

        assert!(jpeg.exists(), "full size JPEG was written");
        assert!(thumb.exists(), "thumbnail was written");
        assert!(converted.jpeg_bytes > converted.thumbnail_bytes);
        assert!(converted.thumbnail_bytes > 0);
    }

    /// Decodes a real HEIF file produced by libheif itself.
    ///
    /// This is the only way to exercise the decode path without an iPhone, and
    /// it is worth the trouble: the stride de-padding is the most bug-prone
    /// code in this crate, and a stride mistake smears rows sideways in a way
    /// only real decoded output reveals.
    #[cfg(feature = "heic")]
    #[test]
    fn decodes_a_real_heif_file_with_rows_in_the_right_place() {
        const WIDTH: u32 = 64;
        const HEIGHT: u32 = 32;

        let scratch = Scratch::new("media-heif-roundtrip");
        let path = scratch.join("fixture.heif");
        if write_test_heif(&path, WIDTH, HEIGHT).is_none() {
            eprintln!("skipped: libheif has no usable encoder plugin on this machine");
            return;
        }

        let (decoded, _exif) = decode_heic(&path).expect("our own decoder reads it back");

        assert_eq!(decoded.width, WIDTH);
        assert_eq!(decoded.height, HEIGHT);
        assert_eq!(
            decoded.rgb.len(),
            (WIDTH * HEIGHT * 3) as usize,
            "the de-strided buffer must be exactly packed"
        );

        let pixel = |x: u32, y: u32| -> (u8, u8, u8) {
            let at = ((y * WIDTH + x) * 3) as usize;
            (decoded.rgb[at], decoded.rgb[at + 1], decoded.rgb[at + 2])
        };
        // Corners, away from the chroma-subsampled boundary.
        for (x, y) in [(2, 2), (2, HEIGHT - 3)] {
            let (r, _g, b) = pixel(x, y);
            assert!(r > 180 && b < 80, "({x},{y}) should be red, got {:?}", pixel(x, y));
        }
        for (x, y) in [(WIDTH - 3, 2), (WIDTH - 3, HEIGHT - 3)] {
            let (r, _g, b) = pixel(x, y);
            assert!(b > 180 && r < 80, "({x},{y}) should be blue, got {:?}", pixel(x, y));
        }

        // And the whole point: that one decode feeds both outputs.
        let jpeg = scratch.join("out.jpg");
        let thumb = scratch.join("thumb.jpg");
        let converted = write_jpeg_and_thumbnail(&decoded, None, Some(&jpeg), &thumb)
            .expect("conversion works on real decoded pixels");
        assert!(converted.jpeg_bytes > 0 && converted.thumbnail_bytes > 0);
    }

    #[test]
    fn heic_original_mode_still_writes_a_thumbnail() {
        // --heic=original keeps no JPEG, but the grid in M4 still needs a
        // thumbnail, so passing no JPEG path must not skip it.
        let scratch = Scratch::new("media-thumb-only");
        let thumb = scratch.join("cache/IMG_0002.jpg");

        let converted = write_jpeg_and_thumbnail(&gradient(400, 400), None, None, &thumb)
            .expect("conversion works");

        assert_eq!(converted.jpeg_bytes, 0);
        assert!(thumb.exists());
    }
}
