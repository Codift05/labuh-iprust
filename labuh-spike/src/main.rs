//! Labuh M1 spike — answers one question and nothing else:
//!
//!   Can the `idevice` crate, over a USB cable, read the contents of DCIM?
//!
//! Everything else it prints (device identity, battery, storage) is there to
//! prove the lockdownd and diagnostics_relay paths work too, because those are
//! what F-2 will need. This crate is thrown away when M2 begins.
//!
//! Verified against idevice 0.1.68. Every API call here was read from that
//! crate's source, not guessed.

use anyhow::{Context, Result, bail};
use idevice::{
    IdeviceService,
    afc::AfcClient,
    diagnostics_relay::DiagnosticsRelayClient,
    lockdown::LockdownClient,
    provider::{IdeviceProvider, UsbmuxdProvider},
    usbmuxd::{Connection, UsbmuxdAddr, UsbmuxdDevice},
};

/// Label this client reports to lockdownd. Shows up in the device's logs.
const LABEL: &str = "labuh-spike";
/// How many filenames to print before falling back to counting only.
const PREVIEW_FILES: usize = 20;
/// AFC's root is the media directory, so DCIM sits directly beneath it.
const DCIM: &str = "/DCIM";

#[tokio::main]
async fn main() -> Result<()> {
    println!("Labuh M1 spike — idevice 0.1.68 over USB\n");

    let addr = usbmuxd_addr();
    let device = find_device(&addr).await?;
    let provider = device.to_provider(addr.clone(), LABEL);

    require_pairing(&provider, &device.udid).await?;
    print_device_info(&provider).await?;
    print_battery(&provider).await;
    let outcome = walk_dcim(&provider).await?;

    println!();
    if outcome.files == 0 {
        println!("RESULT: AFC works, but DCIM holds no files.");
        println!("        Open the Camera app once, or check that photos are not iCloud-only.");
    } else {
        println!("RESULT: AFC works. DCIM is readable over USB. M1 passes.");
    }
    Ok(())
}

// ----------------------------------------------------------------- discovery

fn usbmuxd_addr() -> UsbmuxdAddr {
    match UsbmuxdAddr::from_env_var() {
        Ok(addr) => addr,
        Err(e) => {
            eprintln!(
                "warning: USBMUXD_SOCKET_ADDRESS is set but unparseable ({e}); \
                 using the default socket instead. Unset it to silence this."
            );
            UsbmuxdAddr::default()
        }
    }
}

async fn find_device(addr: &UsbmuxdAddr) -> Result<UsbmuxdDevice> {
    let mut mux = addr.connect(0).await.context(
        "could not reach usbmuxd.\n\
         Next: start it with `sudo systemctl start usbmuxd`, then plug the iPhone back in.",
    )?;

    let devices = mux
        .get_devices()
        .await
        .context("usbmuxd answered, but listing devices failed. Next: `sudo systemctl restart usbmuxd`")?;

    let mut usb: Vec<UsbmuxdDevice> = devices
        .into_iter()
        .filter(|d| d.connection_type == Connection::Usb)
        .collect();

    if usb.is_empty() {
        bail!(
            "no iPhone found on USB.\n\
             Next, in this order:\n\
               1. Use a cable that carries data, not a charge-only cable.\n\
               2. Unlock the iPhone and keep it unlocked.\n\
               3. Tap Trust on the iPhone, then enter the passcode.\n\
               4. Check the kernel sees it at all: lsusb | grep -i apple\n\
               5. If `lsmod | grep ipheth` shows a non-zero use count, ipheth has taken\n\
                the USB interface: sudo modprobe -r ipheth && sudo systemctl restart usbmuxd"
        );
    }

    if let Ok(wanted) = std::env::var("LABUH_UDID") {
        match usb.into_iter().find(|d| d.udid == wanted) {
            Some(d) => return Ok(d),
            None => bail!(
                "LABUH_UDID={wanted} is not attached over USB.\n\
                 Next: unset LABUH_UDID, or run without it to see which device is found."
            ),
        }
    }

    if usb.len() > 1 {
        let list: Vec<&str> = usb.iter().map(|d| d.udid.as_str()).collect();
        bail!(
            "{} iOS devices are attached: {}\n\
             Next: unplug the others, or pick one with LABUH_UDID=<udid>",
            usb.len(),
            list.join(", ")
        );
    }

    let device = usb.remove(0);
    println!("Device    {} (usbmuxd id {})", device.udid, device.device_id);
    Ok(device)
}

/// The spike does not create pair records itself — that needs the crate's
/// `pair` feature plus a UUID generator, and adding dependencies is a decision
/// for the owner, not for a spike. M0 already paired via `idevicepair`, so here
/// we only confirm the record exists and say exactly what to do when it does not.
async fn require_pairing(provider: &UsbmuxdProvider, udid: &str) -> Result<()> {
    match provider.get_pairing_file().await {
        Ok(_) => {
            println!("Pairing   record found in usbmuxd");
            Ok(())
        }
        Err(e) => bail!(
            "no usable pairing record for {udid} ({e}).\n\
             Next:\n\
               1. Unlock the iPhone.\n\
               2. Run: idevicepair -u {udid} pair\n\
               3. Tap Trust on the iPhone and enter the passcode.\n\
               4. Confirm with: idevicepair -u {udid} validate\n\
             Then run this spike again."
        ),
    }
}

// --------------------------------------------------------------- device info

async fn print_device_info(provider: &UsbmuxdProvider) -> Result<()> {
    let mut lockdown = LockdownClient::connect(provider)
        .await
        .context("could not open lockdownd. Next: unlock the iPhone and run the spike again")?;

    let pairing = provider.get_pairing_file().await?;
    lockdown.start_session(&pairing).await.context(
        "lockdownd refused the session.\n\
         Next: the pair record is stale — run `idevicepair unpair && idevicepair pair`, \
         then tap Trust on the iPhone.",
    )?;

    println!();
    println!("--- device ---------------------------------------------");
    for (label, key) in [
        ("Name", "DeviceName"),
        ("Model", "ProductType"),
        ("iOS", "ProductVersion"),
        ("Serial", "SerialNumber"),
    ] {
        let value = string_value(&mut lockdown, key, None).await;
        println!("{label:<10}{}", value.unwrap_or_else(|| "not reported".into()));
    }

    let domain = Some("com.apple.disk_usage");
    let total = int_value(&mut lockdown, "TotalDataCapacity", domain).await;
    let free = int_value(&mut lockdown, "TotalDataAvailable", domain).await;
    match (total, free) {
        (Some(total), Some(free)) => println!(
            "{:<10}{} free of {} ({} used)",
            "Storage",
            bytes(free),
            bytes(total),
            bytes(total.saturating_sub(free))
        ),
        _ => println!("{:<10}not reported by this iOS version", "Storage"),
    }

    // Leaving the session open would keep lockdownd busy for the next connect.
    let _ = lockdown.stop_session().await;
    Ok(())
}

async fn string_value(client: &mut LockdownClient, key: &str, domain: Option<&str>) -> Option<String> {
    client
        .get_value(Some(key), domain)
        .await
        .ok()?
        .as_string()
        .map(str::to_owned)
}

async fn int_value(client: &mut LockdownClient, key: &str, domain: Option<&str>) -> Option<u64> {
    let value = client.get_value(Some(key), domain).await.ok()?;
    value
        .as_unsigned_integer()
        .or_else(|| value.as_signed_integer().and_then(|v| u64::try_from(v).ok()))
}

// ------------------------------------------------------------------- battery

/// Battery is best-effort on purpose: the keys differ between iOS versions and
/// a missing cycle count must never stop the spike.
async fn print_battery(provider: &UsbmuxdProvider) {
    println!();
    println!("--- battery --------------------------------------------");

    let mut diag = match DiagnosticsRelayClient::connect(provider).await {
        Ok(d) => d,
        Err(e) => {
            println!("diagnostics_relay unavailable ({e})");
            println!("Not fatal: F-2 will show the dashboard without these fields.");
            return;
        }
    };

    // AppleSmartBattery is the IORegistry entry libimobiledevice reads too.
    // GasGauge is the fallback where that entry is not exposed.
    let mut battery = diag
        .ioregistry(None, Some("AppleSmartBattery"), None)
        .await
        .ok()
        .flatten();
    if battery.is_none() {
        battery = diag.gasguage().await.ok().flatten();
        if battery.is_some() {
            println!("(AppleSmartBattery not exposed; using GasGauge)");
        }
    }

    let Some(battery) = battery else {
        println!("no battery data on this iOS version");
        let _ = diag.goodbye().await;
        return;
    };

    let num = |key: &str| -> Option<u64> {
        let value = battery.get(key)?;
        value
            .as_unsigned_integer()
            .or_else(|| value.as_signed_integer().and_then(|v| u64::try_from(v).ok()))
    };
    let flag = |key: &str| -> Option<bool> { battery.get(key)?.as_boolean() };

    match num("CurrentCapacity") {
        Some(pct) => println!("{:<22}{pct}%", "Charge"),
        None => println!("{:<22}not reported", "Charge"),
    }
    let charging = match (flag("IsCharging"), flag("ExternalConnected")) {
        (Some(true), _) => "charging".to_string(),
        (Some(false), Some(true)) => "plugged in, not charging".to_string(),
        (Some(false), _) => "on battery".to_string(),
        (None, Some(true)) => "plugged in".to_string(),
        _ => "not reported".to_string(),
    };
    println!("{:<22}{charging}", "State");

    for (label, key) in [
        ("Cycle count", "CycleCount"),
        ("Design capacity", "DesignCapacity"),
        ("Full charge capacity", "AppleRawMaxCapacity"),
        ("Nominal capacity", "NominalChargeCapacity"),
    ] {
        match num(key) {
            Some(v) => println!("{label:<22}{v}"),
            None => println!("{label:<22}not reported by this iOS version"),
        }
    }

    // Prefer the raw measured capacity; NominalChargeCapacity is Apple's own
    // smoothed figure and MaxCapacity is a percentage on some versions.
    let full = num("AppleRawMaxCapacity").or_else(|| num("NominalChargeCapacity"));
    match (full, num("DesignCapacity")) {
        (Some(full), Some(design)) if design > 0 => {
            let health = (full as f64 / design as f64) * 100.0;
            println!("{:<22}{health:.1}%  <- ESTIMATE, not Apple's official figure", "Battery health");
        }
        _ => println!("{:<22}cannot be estimated (capacity values missing)", "Battery health"),
    }

    let _ = diag.goodbye().await;
}

// ---------------------------------------------------------------- DCIM, AFC

struct DcimOutcome {
    folders: usize,
    files: usize,
    bytes: u64,
}

async fn walk_dcim(provider: &UsbmuxdProvider) -> Result<DcimOutcome> {
    println!();
    println!("--- DCIM over AFC --------------------------------------");

    let mut afc = AfcClient::connect(provider).await.context(
        "AFC refused the connection.\n\
         Next: unlock the iPhone, tap Trust if asked, and run the spike again. \
         If this keeps failing, M1 has failed — report it rather than working around it.",
    )?;

    if let Ok(info) = afc.get_device_info().await {
        println!(
            "AFC sees {} with {} free of {}\n",
            info.model,
            bytes(info.free_bytes as u64),
            bytes(info.total_bytes as u64)
        );
    }

    // What else is at the AFC root? Albums are not in DCIM, so this answers
    // whether the Photos library database is reachable at all.
    if let Ok(root) = afc.list_dir("/").await {
        println!("\nAFC ROOT:");
        for name in root.iter().filter(|n| *n != "." && *n != "..") {
            let path = format!("/{name}");
            let kind = match afc.get_file_info(&path).await {
                Ok(i) => format!("{} {}", i.st_ifmt, bytes(i.size as u64)),
                Err(_) => "unreadable".to_string(),
            };
            println!("  {name:<22}{kind}");
        }
        for probe in ["/PhotoData/Photos.sqlite", "/PhotoData/Photos.sqlite-wal", "/PhotoData/AlbumsMetadata"] {
            match afc.get_file_info(probe).await {
                Ok(i) => println!("  PROBE OK   {probe}  {}", bytes(i.size as u64)),
                Err(e) => println!("  PROBE FAIL {probe}  {e}"),
            }
        }
    }

    let entries = afc.list_dir(DCIM).await.with_context(|| {
        format!(
            "could not list {DCIM}.\n\
             Next: confirm the folder exists with `ifuse /mnt/iphone && ls /mnt/iphone/DCIM`. \
             If ifuse sees it but AFC does not, that is an idevice finding worth reporting."
        )
    })?;

    let mut folders: Vec<String> = Vec::new();
    for name in entries {
        if name == "." || name == ".." {
            continue;
        }
        let path = format!("{DCIM}/{name}");
        match afc.get_file_info(&path).await {
            Ok(info) if info.st_ifmt == "S_IFDIR" => folders.push(name),
            Ok(_) => {}
            Err(e) => eprintln!("  skipped {path}: {e}"),
        }
    }
    folders.sort();

    println!("Subfolders ({}):", folders.len());
    for folder in &folders {
        println!("  {folder}");
    }

    // Does the AFC file date match the real capture date? That decides
    // whether the grid can group by mtime for free, or must pay to read EXIF.
    println!("\nEXIF VS MTIME (sampel):");
    {
        use idevice::afc::opcode::AfcFopenMode;
        let mut checked = 0usize;
        let mut same = 0usize;
        let mut worst = 0i64;
        for folder in folders.iter().take(4) {
            let dir = format!("{DCIM}/{folder}");
            let Ok(names) = afc.list_dir(&dir).await else { continue };
            for name in names.into_iter().filter(|n| {
                let l = n.to_ascii_lowercase();
                l.ends_with(".jpg") || l.ends_with(".heic") || l.ends_with(".jpeg")
            }).take(6) {
                let path = format!("{dir}/{name}");
                let Ok(info) = afc.get_file_info(&path).await else { continue };
                // EXIF lives near the start of the file; 128 KB is plenty.
                let Ok(mut fd) = afc.open(&path, AfcFopenMode::RdOnly).await else { continue };
                let head = fd.read_n(128 * 1024).await.unwrap_or_default();
                let _ = fd.close().await;

                let tmp = std::env::temp_dir().join("labuh-exif-probe.jpg");
                if std::fs::write(&tmp, &head).is_err() { continue; }
                let Ok(exif) = nom_exif::read_exif(&tmp) else { continue };
                let Some(dt) = exif.get(nom_exif::ExifTag::DateTimeOriginal)
                    .and_then(|v| v.as_datetime()) else { continue };

                let exif_secs = dt.into_naive().and_utc().timestamp();
                let mtime_secs = info.modified.and_utc().timestamp();
                let diff = (exif_secs - mtime_secs).abs();
                checked += 1;
                if diff <= 86_400 { same += 1; }
                if diff > worst { worst = diff; }
                if checked <= 8 {
                    println!("  {name:<20} exif {} | mtime {} | selisih {} hari",
                        dt.into_naive().format("%Y-%m-%d"),
                        info.modified.format("%Y-%m-%d"),
                        diff / 86_400);
                }
            }
        }
        let _ = std::fs::remove_file(std::env::temp_dir().join("labuh-exif-probe.jpg"));
        if checked > 0 {
            println!("  --> {same}/{checked} dalam 1 hari yang sama; selisih terbesar {} hari",
                worst / 86_400);
        } else {
            println!("  (tidak ada berkas yang bisa dibaca EXIF-nya)");
        }
    }

    // PULL_PHOTOS_DB: fetch the Photos library database so its schema can be
    // inspected offline. Only runs when asked, because it is 415 MB.
    if std::env::var_os("LABUH_PULL_PHOTOS_DB").is_some() {
        use idevice::afc::opcode::AfcFopenMode;
        use std::io::Write;
        for name in ["Photos.sqlite", "Photos.sqlite-wal", "Photos.sqlite-shm"] {
            let remote = format!("/PhotoData/{name}");
            let Ok(info) = afc.get_file_info(&remote).await else { continue };
            let out = std::path::Path::new("/tmp/labuh-photosdb").join(name);
            let _ = std::fs::create_dir_all("/tmp/labuh-photosdb");
            let Ok(file) = std::fs::File::create(&out) else { continue };
            let mut w = std::io::BufWriter::new(file);
            let Ok(mut fd) = afc.open(&remote, AfcFopenMode::RdOnly).await else { continue };
            let mut total = 0usize;
            loop {
                match fd.read_n(1024 * 1024).await {
                    Ok(chunk) if chunk.is_empty() => break,
                    Ok(chunk) => { let _ = w.write_all(&chunk); total += chunk.len(); }
                    Err(_) => break,
                }
            }
            let _ = fd.close().await;
            let _ = w.flush();
            println!("  pulled {name}: {} of {}", bytes(total as u64), bytes(info.size as u64));
        }
    }

    // LABUH_LS=<path>: list any AFC directory, for exploring what the device
    // actually exposes.
    if let Ok(target) = std::env::var("LABUH_LS") {
        println!("\nLS {target}");
        match afc.list_dir(&target).await {
            Ok(names) => {
                for name in names.iter().filter(|n| *n != "." && *n != "..").take(40) {
                    let path = if target.ends_with('/') {
                        format!("{target}{name}")
                    } else {
                        format!("{target}/{name}")
                    };
                    match afc.get_file_info(&path).await {
                        Ok(i) => println!("  {:<40} {:<10} {}", name, i.st_ifmt, bytes(i.size as u64)),
                        Err(_) => println!("  {name:<40} unreadable"),
                    }
                }
                println!("  ({} entries total)", names.len());
            }
            Err(e) => println!("  cannot list: {e}"),
        }
    }

    let started = std::time::Instant::now();
    let mut outcome = DcimOutcome { folders: folders.len(), files: 0, bytes: 0 };
    let mut shown = 0usize;

    println!("\nFirst {PREVIEW_FILES} files:");
    for folder in &folders {
        let dir = format!("{DCIM}/{folder}");
        let names = match afc.list_dir(&dir).await {
            Ok(names) => names,
            Err(e) => {
                eprintln!("  skipped {dir}: {e}");
                continue;
            }
        };
        for name in names {
            if name == "." || name == ".." {
                continue;
            }
            let path = format!("{dir}/{name}");
            let info = match afc.get_file_info(&path).await {
                Ok(info) => info,
                Err(e) => {
                    eprintln!("  skipped {path}: {e}");
                    continue;
                }
            };
            if info.st_ifmt != "S_IFREG" {
                continue;
            }
            outcome.files += 1;
            outcome.bytes += info.size as u64;
            if shown < PREVIEW_FILES {
                println!("  {:<28}{:>10}  {}", name, bytes(info.size as u64), info.modified);
                shown += 1;
            }
        }
    }

    let elapsed = started.elapsed();
    println!();
    println!("Subfolders      {}", outcome.folders);
    println!("Files           {}", outcome.files);
    println!("Total size      {}", bytes(outcome.bytes));
    println!("Stat time       {:.1}s for {} files", elapsed.as_secs_f64(), outcome.files);
    if outcome.files > 0 {
        let per_file = elapsed.as_secs_f64() * 1000.0 / outcome.files as f64;
        println!("Per-file stat   {per_file:.2} ms  (budget input for M2's scan step)");
    }

    Ok(outcome)
}

// ------------------------------------------------------------------- helpers

fn bytes(n: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut value = n as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{n} B")
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

#[cfg(test)]
mod tests {
    use super::bytes;

    #[test]
    fn formats_bytes_at_each_scale() {
        assert_eq!(bytes(0), "0 B");
        assert_eq!(bytes(512), "512 B");
        assert_eq!(bytes(1024), "1.0 KB");
        assert_eq!(bytes(2_600_000), "2.5 MB");
        assert_eq!(bytes(64 * 1024 * 1024 * 1024), "64.0 GB");
    }
}
