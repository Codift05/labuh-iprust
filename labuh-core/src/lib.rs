//! Labuh's engine: incremental, verified photo import.
//!
//! This crate must stay usable without a GUI. It is a plain library with a
//! headless CLI on top, and that is not a formality — scheduled backups have
//! to remain possible later without touching any interface code.
//!
//! The pieces:
//!
//! * [`source`] — where files come from. A trait, so the engine never knows
//!   whether it is reading an iPhone over AFC or a folder on disk.
//! * [`manifest`] — what has already been imported. The whole incremental
//!   story lives here.
//! * [`media`] — HEIC in, JPEG and thumbnail out, decoding exactly once.
//! * [`importer`] — the pipeline that ties them together.
//! * [`device`] — talking to a real iPhone. Behind the `device` feature.

pub mod error;
pub mod importer;
pub mod manifest;
pub mod media;
pub mod source;
pub mod thumbs;

#[cfg(feature = "device")]
pub mod device;

#[cfg(test)]
mod testutil;

pub use error::{Error, Result};

/// Human-readable byte counts, using the decimal units people actually read
/// sizes in. 1.2 GB here means the same thing it means on a storage label.
pub fn format_bytes(bytes: u64) -> String {
    const UNITS: [(&str, u64); 4] = [
        ("TB", 1_000_000_000_000),
        ("GB", 1_000_000_000),
        ("MB", 1_000_000),
        ("kB", 1_000),
    ];
    for (unit, scale) in UNITS {
        if bytes >= scale {
            return format!("{:.1} {unit}", bytes as f64 / scale as f64);
        }
    }
    format!("{bytes} B")
}

#[cfg(test)]
mod tests {
    use super::format_bytes;

    #[test]
    fn formats_sizes_the_way_the_report_quotes_them() {
        assert_eq!(format_bytes(0), "0 B");
        assert_eq!(format_bytes(999), "999 B");
        assert_eq!(format_bytes(1_000), "1.0 kB");
        // The brief's own example: 1.2 GB.
        assert_eq!(format_bytes(1_288_490_188), "1.3 GB");
        assert_eq!(format_bytes(1_200_000_000), "1.2 GB");
        assert_eq!(format_bytes(60_000_000_000), "60.0 GB");
    }
}
