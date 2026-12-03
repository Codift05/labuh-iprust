//! `labuh` — the terminal face of the import engine.
//!
//! This exists so the engine can be driven without a GUI, which is what makes
//! a scheduled backup possible later without touching any interface code. It
//! holds no logic of its own: every decision lives in `labuh-core`.

use std::path::PathBuf;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use labuh_core::format_bytes;
use labuh_core::importer::{self, HeicMode, ImportOptions};
use labuh_core::manifest::{DateSource, Manifest};
use labuh_core::source::{FileSource, LocalDirSource};

#[derive(Parser)]
#[command(
    name = "labuh",
    version,
    about = "Import and archive iPhone photos over USB, incrementally and verified.",
    long_about = "Every import copies only what is new, verifies each file against its \
                  BLAKE3 hash, and files it by capture date.\n\n\
                  Before the first import, check Settings > General > iPhone Storage > \
                  Photos on the iPhone. If that screen shows only a few GB while you have \
                  thousands of photos, \"Optimize iPhone Storage\" is on and the device \
                  holds previews, not originals."
)]
struct Cli {
    /// Archive root. Dated folders are created directly inside it.
    #[arg(long, global = true, default_value_os_t = default_archive_root())]
    archive: PathBuf,

    /// Import from a local folder instead of a device. Useful for re-importing
    /// an rsync archive, and it is what the test suite uses.
    #[arg(long, global = true, value_name = "DIR")]
    from_dir: Option<PathBuf>,

    /// Which iPhone, when more than one is attached.
    #[arg(long, global = true)]
    udid: Option<String>,

    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Show what is attached: model, iOS, storage, battery.
    Info,
    /// List what would be imported, without copying anything.
    Scan,
    /// Copy everything new into the archive.
    Import {
        /// original = keep HEIC only, jpeg = convert only, both = keep both.
        #[arg(long, default_value = "both")]
        heic: String,

        /// Turn off hash verification. Not recommended: an unverified backup
        /// is only a backup you hope is intact.
        #[arg(long)]
        no_verify: bool,
    },
    /// Re-hash the archive and compare against the manifest. Catches bit rot.
    Verify,
    /// Summarise the manifest.
    Status,
}

fn default_archive_root() -> PathBuf {
    match std::env::var_os("HOME") {
        Some(home) => PathBuf::from(home).join("Foto"),
        None => PathBuf::from("Foto"),
    }
}

fn main() {
    if let Err(error) = run() {
        eprintln!("\nError: {error:#}");
        std::process::exit(1);
    }
}

fn run() -> Result<()> {
    let cli = Cli::parse();
    let options = {
        let mut options = ImportOptions::new(&cli.archive);
        if let Command::Import { heic, no_verify } = &cli.command {
            options.heic = HeicMode::parse(heic).map_err(describe)?;
            options.verify = !no_verify;
        }
        options
    };

    match &cli.command {
        Command::Info => info(&cli),
        Command::Scan => scan(&cli, &options),
        Command::Import { .. } => import(&cli, &options),
        Command::Verify => verify(&options),
        Command::Status => status(&options),
    }
}

/// Turns an engine error into one that carries its own next step, so the user
/// never sees a bare failure with nothing to act on.
fn describe(error: labuh_core::Error) -> anyhow::Error {
    let next = error.next_step();
    anyhow::anyhow!("{error}\n\nWhat to do next: {next}")
}

fn open_manifest(options: &ImportOptions) -> Result<Manifest> {
    let path = options.manifest_path();
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("creating {}", parent.display()))?;
    }
    Manifest::open(&path)
        .map_err(describe)
        .with_context(|| format!("opening the manifest at {}", path.display()))
}

/// Either a real iPhone or a folder standing in for one.
fn open_source(cli: &Cli) -> Result<Box<dyn FileSource>> {
    if let Some(dir) = &cli.from_dir {
        if !dir.is_dir() {
            anyhow::bail!(
                "{} is not a directory.\n\nWhat to do next: pass --from-dir a folder that \
                 contains a DCIM tree, or drop the flag to read an attached iPhone.",
                dir.display()
            );
        }
        // The folder's own path identifies it, so re-importing the same folder
        // stays incremental while a different folder is a different source.
        let id = format!("dir:{}", dir.display());
        return Ok(Box::new(LocalDirSource::new(dir, id)));
    }

    #[cfg(feature = "device")]
    {
        let source = labuh_core::device::connect(cli.udid.as_deref()).map_err(describe)?;
        Ok(Box::new(source))
    }

    #[cfg(not(feature = "device"))]
    {
        let _ = cli;
        anyhow::bail!(
            "this build has no device support.\n\nWhat to do next: use --from-dir to import \
             from a folder, or rebuild with the \"device\" feature enabled."
        )
    }
}

// ---------------------------------------------------------------- commands

fn info(cli: &Cli) -> Result<()> {
    if cli.from_dir.is_some() {
        anyhow::bail!(
            "info reads an attached iPhone and there is nothing to report for a folder.\
             \n\nWhat to do next: drop --from-dir, or use `labuh scan --from-dir ...` instead."
        );
    }

    #[cfg(feature = "device")]
    {
        let source = labuh_core::device::connect(cli.udid.as_deref()).map_err(describe)?;
        let info = source.info().map_err(describe)?;

        println!("{:<22}{}", "UDID", info.udid);
        print_opt("Name", info.name.as_deref());
        print_opt("Model", info.model.as_deref());
        print_opt("iOS", info.ios_version.as_deref());
        print_opt("Serial", info.serial.as_deref());

        match (info.storage_total, info.storage_free) {
            (Some(total), Some(free)) => println!(
                "{:<22}{} free of {}",
                "Storage",
                format_bytes(free),
                format_bytes(total)
            ),
            _ => println!("{:<22}not reported by this iOS version", "Storage"),
        }

        match info.battery_percent {
            Some(pct) => println!("{:<22}{pct}%", "Battery"),
            None => println!("{:<22}not reported", "Battery"),
        }
        match info.charging {
            Some(true) => println!("{:<22}charging or plugged in", "Power"),
            Some(false) => println!("{:<22}on battery", "Power"),
            None => println!("{:<22}not reported", "Power"),
        }
        match info.cycle_count {
            Some(count) => println!("{:<22}{count}", "Cycle count"),
            None => println!("{:<22}not reported by this iOS version", "Cycle count"),
        }
        match info.estimated_battery_health() {
            Some(health) => println!(
                "{:<22}{health:.1}%  <- ESTIMATE, not Apple's official figure",
                "Battery health"
            ),
            None => println!("{:<22}cannot be estimated (capacities missing)", "Battery health"),
        }
        Ok(())
    }

    #[cfg(not(feature = "device"))]
    {
        let _ = cli;
        anyhow::bail!(
            "this build has no device support.\n\nWhat to do next: rebuild with the \
             \"device\" feature enabled."
        )
    }
}

#[cfg(feature = "device")]
fn print_opt(label: &str, value: Option<&str>) {
    println!("{label:<22}{}", value.unwrap_or("not reported"));
}

fn scan(cli: &Cli, options: &ImportOptions) -> Result<()> {
    let manifest = open_manifest(options)?;
    let mut source = open_source(cli)?;

    let result = importer::scan(source.as_mut(), &manifest).map_err(describe)?;

    println!("Already in the archive   {}", result.already_imported);
    println!("New to import            {}", result.new.len());
    println!("New bytes                {}", format_bytes(result.new_bytes));
    println!("Live Photo pairs         {}", result.live_photo_groups);

    if !result.by_extension.is_empty() {
        println!("\nWhat is on the source, by file type:");
        for (ext, count) in result.by_extension.iter().take(12) {
            println!("  .{ext:<10}{count:>8}");
        }
    }

    if result.new.is_empty() {
        println!("\nNothing to do. The archive already holds everything on this source.");
        return Ok(());
    }

    println!("\nFirst files that would be copied:");
    for entry in result.new.iter().take(20) {
        println!("  {:<32}{:>12}", entry.file_name, format_bytes(entry.size));
    }
    if result.new.len() > 20 {
        println!("  ... and {} more", result.new.len() - 20);
    }
    println!("\nNothing was copied. Run `labuh import` to do it.");
    Ok(())
}

fn import(cli: &Cli, options: &ImportOptions) -> Result<()> {
    let manifest = open_manifest(options)?;
    let mut source = open_source(cli)?;

    if !options.verify {
        eprintln!(
            "warning: verification is off. Every file will be copied without being checked."
        );
    }

    println!("Importing into {}", options.archive_root.display());
    let report = importer::import(source.as_mut(), &manifest, options).map_err(describe)?;

    println!("\n{}", report.headline());
    println!("Took {:.1}s", report.duration.as_secs_f64());
    if report.already_imported > 0 {
        println!("Skipped {} already in the archive", report.already_imported);
    }
    if report.duplicates > 0 {
        println!(
            "{} files were already in the archive under another path on the device",
            report.duplicates
        );
    }

    if !report.warnings.is_empty() {
        println!("\nCopied, but not converted ({}):", report.warnings.len());
        for warning in &report.warnings {
            println!("  {:<32}{}", warning.file_name, warning.reason);
        }
        println!("  The originals are safe; only the JPEGs are missing.");
    }

    if !report.skipped.is_empty() {
        println!("\nSkipped ({}):", report.skipped.len());
        for skip in &report.skipped {
            println!("  {}", skip.source_path);
            println!("    {}", skip.reason);
            println!("    Next: {}", skip.next_step);
        }
        println!("\nRun `labuh import` again to retry the skipped files.");
    }

    Ok(())
}

fn verify(options: &ImportOptions) -> Result<()> {
    let manifest = open_manifest(options)?;
    println!("Re-hashing {}", options.archive_root.display());

    let report = importer::verify(&manifest, options).map_err(describe)?;

    println!("\nChecked   {}", report.checked);
    println!("Intact    {}", report.ok);
    println!("Corrupt   {}", report.corrupt.len());
    println!("Missing   {}", report.missing.len());
    println!("Took      {:.1}s", report.duration.as_secs_f64());

    for path in &report.corrupt {
        println!("  CORRUPT  {}", path.display());
    }
    for path in &report.missing {
        println!("  MISSING  {}", path.display());
    }

    if report.corrupt.is_empty() && report.missing.is_empty() {
        println!("\nEvery archived file still matches its recorded hash.");
        return Ok(());
    }

    println!(
        "\nWhat to do next: a corrupt file means the archived copy no longer matches what \
         was read from the device, so restore it from another backup or re-import it from \
         the iPhone if the original is still there. A missing file was moved or deleted \
         outside Labuh."
    );
    Ok(())
}

fn status(options: &ImportOptions) -> Result<()> {
    let manifest = open_manifest(options)?;
    let summary = manifest.summary().map_err(describe)?;

    println!("Archive            {}", options.archive_root.display());
    println!("Imported           {}", summary.imported);
    println!("Total size         {}", format_bytes(summary.total_bytes));
    println!("Live Photos        {}", summary.live_photos);
    println!("Failed             {}", summary.failed);
    println!(
        "Dated from file    {}  (no EXIF date; filed by file timestamp)",
        summary.dated_from_file
    );

    if summary.failed > 0 {
        let failures = manifest.failures().map_err(describe)?;
        println!("\nFiles that failed, so they can be chased down:");
        for record in &failures {
            println!("  {:<32}{}", record.file_name, record.source_path);
            if let Some(error) = &record.error {
                println!("    {error}");
            }
        }
        println!("\nWhat to do next: run `labuh import` again to retry these.");
    }

    if summary.dated_from_file > 0 {
        let records = manifest.imported().map_err(describe)?;
        let guessed: Vec<_> = records
            .iter()
            .filter(|r| r.date_source == DateSource::FileModified)
            .take(10)
            .collect();
        println!("\nFiled by file timestamp rather than EXIF (first {}):", guessed.len());
        for record in guessed {
            println!("  {:<32}{}", record.file_name, record.destination.display());
        }
    }

    Ok(())
}
