//! Talking to a real iPhone.
//!
//! Everything device-specific is confined here. The importer only ever sees a
//! [`FileSource`], so if AFC turns out to be unusable this module is the only
//! one that changes — an ifuse-backed source would slot in beside it.
//!
//! `idevice` is async; this module owns a Tokio runtime and blocks on it. That
//! keeps the engine, its rayon stage and its tests free of async plumbing. The
//! transfer is bound by the USB cable anyway, so there is nothing to gain from
//! concurrency on this side.
//!
//! Verified against idevice 0.1.68, reading the crate's source rather than
//! guessing. Not exercised against a physical device.

use std::io::Write;

use idevice::afc::AfcClient;
use idevice::afc::opcode::AfcFopenMode;
use idevice::diagnostics_relay::DiagnosticsRelayClient;
use idevice::lockdown::LockdownClient;
use idevice::provider::{IdeviceProvider, UsbmuxdProvider};
use idevice::usbmuxd::{Connection, UsbmuxdAddr};
use idevice::IdeviceService;

use crate::error::{Error, Result};
use crate::source::{EXCLUDED_DIRS, FileSource, SourceEntry};

/// Label reported to lockdownd; appears in the device's own logs.
const LABEL: &str = "labuh";
/// AFC's root is the media directory, so DCIM sits directly beneath it.
const DCIM: &str = "/DCIM";
/// iOS keeps a thumbnail per asset, mirroring the DCIM tree, under here. The
/// leaf is a directory named after the asset holding one or more JPEGs.
const THUMB_ROOT: &str = "/PhotoData/Thumbnails/V2";
/// The size iOS writes for the grid-sized thumbnail. Checked first; if it is
/// not there the directory is listed and whatever JPEG is present is used.
const THUMB_PREFERRED: &str = "5005.JPG";
/// Bytes requested per AFC read. Large enough to keep the cable busy, small
/// enough that memory use is flat regardless of file size.
const AFC_CHUNK: usize = 512 * 1024;

/// What the dashboard in M3 will show. Everything optional, because which
/// values a device exposes varies by iOS version.
#[derive(Clone, Debug, Default)]
pub struct DeviceInfo {
    pub udid: String,
    pub name: Option<String>,
    pub model: Option<String>,
    pub ios_version: Option<String>,
    pub serial: Option<String>,
    pub storage_total: Option<u64>,
    pub storage_free: Option<u64>,
    pub battery_percent: Option<u64>,
    pub charging: Option<bool>,
    pub cycle_count: Option<u64>,
    pub design_capacity: Option<u64>,
    pub full_charge_capacity: Option<u64>,
}

impl DeviceInfo {
    /// Battery health as a percentage, or `None` when the device did not give
    /// us both numbers.
    ///
    /// This is an estimate derived from two capacity readings. It is not
    /// Apple's official figure and must always be presented as an estimate.
    pub fn estimated_battery_health(&self) -> Option<f64> {
        let full = self.full_charge_capacity?;
        let design = self.design_capacity?;
        if design == 0 {
            return None;
        }
        Some((full as f64 / design as f64) * 100.0)
    }
}

/// Finds the single iPhone attached over USB.
///
/// `wanted_udid` picks one when several are plugged in.
pub fn connect(wanted_udid: Option<&str>) -> Result<AfcSource> {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .map_err(|e| Error::Device(format!("could not start the async runtime: {e}")))?;

    let addr = UsbmuxdAddr::from_env_var().unwrap_or_else(|_| UsbmuxdAddr::default());

    let provider = runtime.block_on(async {
        let mut mux = addr
            .connect(0)
            .await
            .map_err(|e| Error::NoDevice(e.to_string()))?;

        let devices = mux
            .get_devices()
            .await
            .map_err(|e| Error::NoDevice(e.to_string()))?;

        let usb: Vec<_> = devices
            .into_iter()
            .filter(|d| d.connection_type == Connection::Usb)
            .collect();

        if usb.is_empty() {
            return Err(Error::NoDevice("no iPhone is attached over USB".to_string()));
        }

        let device = match wanted_udid {
            Some(wanted) => usb
                .into_iter()
                .find(|d| d.udid == wanted)
                .ok_or_else(|| Error::NoDevice(format!("{wanted} is not attached")))?,
            None if usb.len() > 1 => {
                let list: Vec<&str> = usb.iter().map(|d| d.udid.as_str()).collect();
                return Err(Error::Config(format!(
                    "{} iOS devices are attached ({}); pick one with --udid",
                    usb.len(),
                    list.join(", ")
                )));
            }
            None => {
                let mut usb = usb;
                usb.remove(0)
            }
        };

        // A missing pair record is the single most common first-run failure,
        // so it gets its own message rather than a generic AFC error.
        if device
            .to_provider(addr.clone(), LABEL)
            .get_pairing_file()
            .await
            .is_err()
        {
            return Err(Error::Device(format!(
                "no pairing record for {udid}; run: idevicepair -u {udid} pair",
                udid = device.udid
            )));
        }

        Ok(device.to_provider(addr.clone(), LABEL))
    })?;

    let udid = provider.udid.clone();
    let client = runtime
        .block_on(AfcClient::connect(&provider))
        .map_err(|e| Error::Device(format!("AFC refused the connection: {e}")))?;

    Ok(AfcSource { runtime, client, provider, udid })
}

/// Reads everything the device dashboard needs. Each field is best effort: a
/// value the iOS version does not expose comes back as `None` rather than
/// failing the whole call.
pub fn read_info(source: &AfcSource) -> Result<DeviceInfo> {
    let mut info = DeviceInfo { udid: source.udid.clone(), ..Default::default() };

    source.runtime.block_on(async {
        if let Ok(mut lockdown) = LockdownClient::connect(&source.provider).await
            && let Ok(pairing) = source.provider.get_pairing_file().await
            && lockdown.start_session(&pairing).await.is_ok()
        {
            info.name = string_value(&mut lockdown, "DeviceName", None).await;
            info.model = string_value(&mut lockdown, "ProductType", None).await;
            info.ios_version = string_value(&mut lockdown, "ProductVersion", None).await;
            info.serial = string_value(&mut lockdown, "SerialNumber", None).await;

            let disk = Some("com.apple.disk_usage");
            info.storage_total = int_value(&mut lockdown, "TotalDataCapacity", disk).await;
            info.storage_free = int_value(&mut lockdown, "TotalDataAvailable", disk).await;

            let _ = lockdown.stop_session().await;
        }

        if let Ok(mut diag) = DiagnosticsRelayClient::connect(&source.provider).await {
            // AppleSmartBattery is the IORegistry entry libimobiledevice reads.
            // GasGauge is the fallback where that entry is not exposed.
            let battery = match diag.ioregistry(None, Some("AppleSmartBattery"), None).await {
                Ok(Some(dict)) => Some(dict),
                _ => diag.gasguage().await.ok().flatten(),
            };

            if let Some(battery) = battery {
                let num = |key: &str| -> Option<u64> {
                    let value = battery.get(key)?;
                    value.as_unsigned_integer().or_else(|| {
                        value.as_signed_integer().and_then(|v| u64::try_from(v).ok())
                    })
                };
                info.battery_percent = num("CurrentCapacity");
                info.cycle_count = num("CycleCount");
                info.design_capacity = num("DesignCapacity");
                info.full_charge_capacity =
                    num("AppleRawMaxCapacity").or_else(|| num("NominalChargeCapacity"));
                info.charging = battery
                    .get("IsCharging")
                    .and_then(|v| v.as_boolean())
                    .or_else(|| battery.get("ExternalConnected").and_then(|v| v.as_boolean()));
            }

            let _ = diag.goodbye().await;
        }
    });

    Ok(info)
}

async fn string_value(
    client: &mut LockdownClient,
    key: &str,
    domain: Option<&str>,
) -> Option<String> {
    client
        .get_value(Some(key), domain)
        .await
        .ok()?
        .as_string()
        .map(str::to_owned)
}

async fn int_value(
    client: &mut LockdownClient,
    key: &str,
    domain: Option<&str>,
) -> Option<u64> {
    let value = client.get_value(Some(key), domain).await.ok()?;
    value
        .as_unsigned_integer()
        .or_else(|| value.as_signed_integer().and_then(|v| u64::try_from(v).ok()))
}

/// An iPhone's DCIM folder, presented to the engine as a plain file source.
pub struct AfcSource {
    runtime: tokio::runtime::Runtime,
    client: AfcClient,
    provider: UsbmuxdProvider,
    udid: String,
}

impl std::fmt::Debug for AfcSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AfcSource").field("udid", &self.udid).finish()
    }
}

impl AfcSource {
    pub fn udid(&self) -> &str {
        &self.udid
    }

    /// The thumbnail iOS holds for this asset, whatever it called the file.
    ///
    /// Used when the preferred name is missing, which happens for assets the
    /// phone rendered at a different size.
    pub fn any_preview_in(&mut self, asset_path: &str) -> Option<String> {
        let trimmed = asset_path.strip_prefix('/').unwrap_or(asset_path);
        let dir = format!("{THUMB_ROOT}/{trimmed}");
        let Self { runtime, client, .. } = self;
        let names = runtime.block_on(client.list_dir(&dir)).ok()?;
        let name = names
            .into_iter()
            .find(|n| n.to_ascii_uppercase().ends_with(".JPG"))?;
        Some(format!("{dir}/{name}"))
    }

    pub fn info(&self) -> Result<DeviceInfo> {
        read_info(self)
    }
}

impl FileSource for AfcSource {
    fn device_id(&self) -> &str {
        &self.udid
    }

    fn list(&mut self) -> Result<Vec<SourceEntry>> {
        let Self { runtime, client, .. } = self;

        runtime.block_on(async {
            let mut out = Vec::new();

            let folders = client
                .list_dir(DCIM)
                .await
                .map_err(|e| Error::Device(format!("could not list {DCIM}: {e}")))?;

            for folder in folders {
                if folder == "." || folder == ".." || EXCLUDED_DIRS.contains(&folder.as_str()) {
                    continue;
                }
                let dir = format!("{DCIM}/{folder}");

                // A directory that cannot be listed is skipped, not fatal:
                // one unreadable folder must not cost the whole import.
                let Ok(names) = client.list_dir(&dir).await else {
                    continue;
                };

                for name in names {
                    if name == "." || name == ".." {
                        continue;
                    }
                    let path = format!("{dir}/{name}");
                    let Ok(info) = client.get_file_info(&path).await else {
                        continue;
                    };
                    if info.st_ifmt != "S_IFREG" {
                        continue;
                    }
                    out.push(SourceEntry {
                        path,
                        file_name: name,
                        size: info.size as u64,
                        modified: naive_to_system_time(info.modified),
                    });
                }
            }

            out.sort_by(|a, b| a.path.cmp(&b.path));
            Ok(out)
        })
    }

    /// Where iOS already keeps a thumbnail for this asset.
    ///
    /// `/DCIM/118APPLE/IMG_8999.MOV` becomes
    /// `/PhotoData/Thumbnails/V2/DCIM/118APPLE/IMG_8999.MOV/5005.JPG`.
    fn preview_path(&self, path: &str) -> Option<String> {
        let trimmed = path.strip_prefix('/').unwrap_or(path);
        if trimmed.is_empty() {
            return None;
        }
        Some(format!("{THUMB_ROOT}/{trimmed}/{THUMB_PREFERRED}"))
    }

    fn copy_to(&mut self, path: &str, sink: &mut dyn Write) -> Result<u64> {
        let Self { runtime, client, .. } = self;

        runtime.block_on(async {
            let mut file = client
                .open(path, AfcFopenMode::RdOnly)
                .await
                .map_err(|e| Error::Device(format!("could not open {path}: {e}")))?;

            let mut total: u64 = 0;
            let mut failure = None;

            loop {
                match file.read_n(AFC_CHUNK).await {
                    Ok(chunk) if chunk.is_empty() => break,
                    Ok(chunk) => {
                        if let Err(source) = sink.write_all(&chunk) {
                            failure = Some(Error::ReadSource {
                                path: path.to_string(),
                                source,
                            });
                            break;
                        }
                        total += chunk.len() as u64;
                    }
                    Err(e) => {
                        failure = Some(Error::Device(format!("read failed on {path}: {e}")));
                        break;
                    }
                }
            }

            // The device does not reclaim a file descriptor on drop, only when
            // the whole AFC session ends. Over thousands of files that would
            // exhaust them, so every open is closed explicitly.
            let _ = file.close().await;

            match failure {
                Some(error) => Err(error),
                None => Ok(total),
            }
        })
    }
}

fn naive_to_system_time(value: chrono::NaiveDateTime) -> std::time::SystemTime {
    let seconds = value.and_utc().timestamp();
    if seconds >= 0 {
        std::time::UNIX_EPOCH + std::time::Duration::from_secs(seconds as u64)
    } else {
        std::time::UNIX_EPOCH
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn battery_health_is_a_ratio_of_the_two_capacities() {
        let info = DeviceInfo {
            design_capacity: Some(3_200),
            full_charge_capacity: Some(2_880),
            ..Default::default()
        };
        let health = info.estimated_battery_health().expect("both values present");
        assert!((health - 90.0).abs() < 0.001, "got {health}");
    }

    #[test]
    fn battery_health_is_absent_rather_than_wrong() {
        // Missing either value, or a nonsense design capacity, must not
        // produce a confident-looking number.
        let missing = DeviceInfo { design_capacity: Some(3_200), ..Default::default() };
        assert!(missing.estimated_battery_health().is_none());

        let zero = DeviceInfo {
            design_capacity: Some(0),
            full_charge_capacity: Some(2_880),
            ..Default::default()
        };
        assert!(zero.estimated_battery_health().is_none());
    }

    #[test]
    fn converts_afc_timestamps_without_panicking_on_the_epoch() {
        let epoch = chrono::DateTime::from_timestamp(0, 0)
            .expect("epoch is a valid timestamp")
            .naive_utc();
        assert_eq!(naive_to_system_time(epoch), std::time::UNIX_EPOCH);

        let later = chrono::DateTime::from_timestamp(1_763_200_000, 0)
            .expect("timestamp is valid")
            .naive_utc();
        let converted = naive_to_system_time(later);
        let seconds = converted
            .duration_since(std::time::UNIX_EPOCH)
            .expect("after the epoch")
            .as_secs();
        assert_eq!(seconds, 1_763_200_000);
    }
}
