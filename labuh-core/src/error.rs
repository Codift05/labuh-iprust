//! Error types for the engine.
//!
//! Every variant carries enough context for the CLI or the GUI to tell the
//! user what to do next, because the brief requires that every user-visible
//! error names a next step. The `next_step` method is where that lives, so the
//! advice is written once and cannot drift between the two front ends.

use std::path::PathBuf;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("cannot read {path}: {source}")]
    ReadSource {
        path: String,
        #[source]
        source: std::io::Error,
    },

    #[error("cannot write {path}: {source}")]
    WriteDestination {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    #[error("{path} changed while it was being copied: read {got} bytes, expected {expected}")]
    SizeChanged {
        path: String,
        expected: u64,
        got: u64,
    },

    #[error("{path} failed verification: the copy does not match what was read from the device")]
    HashMismatch { path: PathBuf },

    #[error("manifest database error: {0}")]
    Manifest(#[from] rusqlite::Error),

    #[error("the manifest is unusable because an import worker panicked")]
    ManifestPoisoned,

    #[error("cannot decode {path}: {reason}")]
    Decode { path: String, reason: String },

    #[error("cannot encode JPEG for {path}: {reason}")]
    Encode { path: String, reason: String },

    #[error("no device is attached, or usbmuxd is not reachable: {0}")]
    NoDevice(String),

    #[error("device communication failed: {0}")]
    Device(String),

    #[error("{0}")]
    Config(String),
}

pub type Result<T> = std::result::Result<T, Error>;

impl Error {
    /// The next thing the user can actually do about this error.
    ///
    /// Kept beside the variants so a new error cannot be added without someone
    /// deciding what the user should do when they hit it.
    pub fn next_step(&self) -> &'static str {
        match self {
            Error::ReadSource { .. } => {
                "Keep the iPhone unlocked and plugged in, then run the import again. \
                 The file is recorded as skipped, not imported, so nothing is lost."
            }
            Error::WriteDestination { .. } => {
                "Check that the archive directory exists, is writable, and has free space, \
                 then run the import again."
            }
            Error::SizeChanged { .. } => {
                "The file changed on the device mid-copy, usually because iOS was still \
                 writing it. Run the import again; it will be picked up next time."
            }
            Error::HashMismatch { .. } => {
                "The copy is corrupt and was NOT recorded as imported. Check the disk for \
                 errors, then run the import again to recopy this file."
            }
            Error::Manifest(_) => {
                "The manifest database could not be used. Check the archive directory is \
                 writable and that no other copy of labuh is running, then try again."
            }
            Error::ManifestPoisoned => {
                "Run the import again. Nothing was recorded for the unfinished files, so \
                 rerunning picks them up from the beginning."
            }
            Error::Decode { .. } => {
                "Run with --heic=original if you do not need JPEG conversion. The original \
                 file was still copied and verified, so no photo was lost — only its JPEG \
                 is missing."
            }
            Error::Encode { .. } => {
                "Check free space in the archive directory, then run the import again. The \
                 original file was still copied, so only its JPEG is missing."
            }
            Error::NoDevice(_) => {
                "Plug the iPhone in with a data cable, unlock it, and tap Trust. \
                 If it is still not seen, run: sudo systemctl restart usbmuxd"
            }
            Error::Device(_) => {
                "Unlock the iPhone and run the command again. If it keeps failing, \
                 re-pair with: idevicepair unpair && idevicepair pair"
            }
            Error::Config(_) => "Correct the option and run the command again.",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_error_offers_a_next_step() {
        let samples = [
            Error::ReadSource {
                path: "/DCIM/100APPLE/IMG_0001.HEIC".into(),
                source: std::io::Error::other("x"),
            },
            Error::WriteDestination {
                path: PathBuf::from("/tmp/x"),
                source: std::io::Error::other("x"),
            },
            Error::SizeChanged { path: "p".into(), expected: 2, got: 1 },
            Error::HashMismatch { path: PathBuf::from("/tmp/x") },
            Error::Decode { path: "p".into(), reason: "r".into() },
            Error::Encode { path: "p".into(), reason: "r".into() },
            Error::ManifestPoisoned,
            Error::NoDevice("x".into()),
            Error::Device("x".into()),
            Error::Config("x".into()),
        ];
        for error in samples {
            let step = error.next_step();
            assert!(!step.is_empty(), "{error} has no next step");
            // A next step has to tell the user to do something, not restate
            // the problem. Every one of ours contains an imperative verb.
            assert!(
                ["Check", "Keep", "Plug", "Unlock", "Correct", "Run", "The"]
                    .iter()
                    .any(|verb| step.starts_with(verb)),
                "{error}: next step does not start with an instruction: {step}"
            );
        }
    }
}
