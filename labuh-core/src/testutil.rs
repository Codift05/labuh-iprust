//! A scratch directory for tests.
//!
//! This exists instead of a `tempfile` dev-dependency so the crate's dependency
//! list stays exactly the list that was approved. It is compiled only under
//! `cfg(test)`, so it never reaches a release build.

use std::path::{Path, PathBuf};

pub struct Scratch {
    path: PathBuf,
}

impl Scratch {
    pub fn new(label: &str) -> Self {
        // Process id plus a counter keeps parallel test threads apart without
        // needing a random number generator.
        use std::sync::atomic::{AtomicU32, Ordering};
        static COUNTER: AtomicU32 = AtomicU32::new(0);
        let unique = COUNTER.fetch_add(1, Ordering::Relaxed);

        let path = std::env::temp_dir().join(format!(
            "labuh-test-{label}-{}-{unique}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).expect("test scratch directory can be created");
        Self { path }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn join(&self, relative: &str) -> PathBuf {
        self.path.join(relative)
    }

    /// Writes a file, creating parent directories as needed.
    pub fn file(&self, relative: &str, contents: &[u8]) -> PathBuf {
        let full = self.join(relative);
        if let Some(parent) = full.parent() {
            std::fs::create_dir_all(parent).expect("parent directory can be created");
        }
        std::fs::write(&full, contents).expect("test file can be written");
        full
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        // Best effort: a leftover directory under /tmp is harmless, and a
        // panicking Drop would hide the real test failure.
        let _ = std::fs::remove_dir_all(&self.path);
    }
}
