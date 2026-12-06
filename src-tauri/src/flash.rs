//! Firmware update over the RP2040 USB boot drive (UF2).
//!
//! Flow: validate the .uf2 file → identify the target → explicit confirmation
//! (in the command) → reboot the macropad into BOOTSEL → copy the image to the
//! RPI-RP2 drive → wait for the macropad to come back and verify that it
//! reports exactly the version embedded in the file.

use crate::config;
use crate::device::{self, DeviceService};
use serde::Serialize;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use tauri::{AppHandle, Emitter};

const UF2_MAGIC_START0: u32 = 0x0A32_4655;
const UF2_MAGIC_START1: u32 = 0x9E5D_5157;
const UF2_MAGIC_END: u32 = 0x0AB1_6F30;
const UF2_FLAG_FAMILY_ID: u32 = 0x0000_2000;
const UF2_BLOCK_SIZE: usize = 512;
const RP2040_FAMILY_ID: u32 = 0xE48B_FF56;
const FLASH_BASE: u32 = 0x1000_0000;
/// Application area: 2 MB flash minus the two 8 KB configuration slots, which
/// an update must never overwrite (they hold the synced key settings).
const FLASH_APP_LIMIT: u32 = FLASH_BASE + 2 * 1024 * 1024 - 16 * 1024;
const MAX_FILE_BYTES: u64 = 4 * 1024 * 1024;
const ID_MARKER: &[u8] = b"KOHLRAUSCH-FW-ID:";
const BOOT_DRIVE_TIMEOUT: Duration = Duration::from_secs(15);
const VERIFY_TIMEOUT: Duration = Duration::from_secs(20);

#[derive(Debug, Clone)]
pub struct FirmwareImage {
    pub board_id: String,
    pub version: String,
    pub blocks: usize,
    pub flash_bytes: usize,
    pub uf2: Vec<u8>,
}

fn u32_at(data: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes([data[offset], data[offset + 1], data[offset + 2], data[offset + 3]])
}

/// Validates a UF2 file and extracts the Kohlrausch identification marker.
pub fn inspect_uf2(uf2: Vec<u8>) -> Result<FirmwareImage, String> {
    if uf2.is_empty() || uf2.len() % UF2_BLOCK_SIZE != 0 {
        return Err("This is not a UF2 firmware file (wrong size).".to_owned());
    }
    let block_count = uf2.len() / UF2_BLOCK_SIZE;
    let mut image = vec![0xFF_u8; (FLASH_APP_LIMIT - FLASH_BASE) as usize];
    let mut seen = vec![false; block_count];
    let mut covers_boot = false;
    let mut flash_bytes = 0;

    for (index, block) in uf2.chunks_exact(UF2_BLOCK_SIZE).enumerate() {
        if u32_at(block, 0) != UF2_MAGIC_START0
            || u32_at(block, 4) != UF2_MAGIC_START1
            || u32_at(block, 508) != UF2_MAGIC_END
        {
            return Err(format!("UF2 block {index} is damaged (bad magic number)."));
        }
        let flags = u32_at(block, 8);
        let address = u32_at(block, 12);
        let size = u32_at(block, 16) as usize;
        let block_no = u32_at(block, 20) as usize;
        let total = u32_at(block, 24) as usize;
        let family = u32_at(block, 28);
        if flags != UF2_FLAG_FAMILY_ID || family != RP2040_FAMILY_ID {
            return Err("This UF2 file is not an RP2040 firmware image.".to_owned());
        }
        if total != block_count || block_no >= total || seen[block_no] {
            return Err("The UF2 file is incomplete or its blocks are out of order.".to_owned());
        }
        seen[block_no] = true;
        if size == 0 || size > 476 {
            return Err(format!("UF2 block {index} has an invalid payload size."));
        }
        let end = address as u64 + size as u64;
        if address < FLASH_BASE || end > FLASH_APP_LIMIT as u64 {
            return Err(
                "The firmware writes outside the application area and would erase the stored key settings."
                    .to_owned(),
            );
        }
        if address == FLASH_BASE {
            covers_boot = true;
        }
        let start = (address - FLASH_BASE) as usize;
        image[start..start + size].copy_from_slice(&block[32..32 + size]);
        flash_bytes += size;
    }
    if !covers_boot {
        return Err("The firmware has no boot stage at the start of flash; it would not start.".to_owned());
    }

    let marker_at = image
        .windows(ID_MARKER.len())
        .position(|window| window == ID_MARKER)
        .ok_or_else(|| "This firmware is not Kohlrausch firmware (no identification marker).".to_owned())?;
    let rest = &image[marker_at + ID_MARKER.len()..];
    let end = rest
        .iter()
        .take(128)
        .position(|byte| *byte == b';')
        .ok_or_else(|| "The firmware identification marker is malformed.".to_owned())?;
    let marker = std::str::from_utf8(&rest[..end])
        .map_err(|_| "The firmware identification marker is malformed.".to_owned())?;
    let (board_id, version) = marker
        .split_once(':')
        .ok_or_else(|| "The firmware identification marker is malformed.".to_owned())?;
    if board_id != config::BOARD_ID {
        return Err(format!("This firmware is for board '{board_id}', not the Kohlrausch macropad."));
    }
    if version.is_empty()
        || version.len() > 64
        || !version.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '+' | '-'))
    {
        return Err("The firmware version in the file is invalid.".to_owned());
    }
    Ok(FirmwareImage {
        board_id: board_id.to_owned(),
        version: version.to_owned(),
        blocks: block_count,
        flash_bytes,
        uf2,
    })
}

pub fn read_firmware_file(path: &Path) -> Result<FirmwareImage, String> {
    let metadata = std::fs::metadata(path).map_err(|error| format!("Cannot read {}: {error}", path.display()))?;
    if metadata.len() > MAX_FILE_BYTES {
        return Err("The file is too large to be RP2040 firmware.".to_owned());
    }
    let bytes = std::fs::read(path).map_err(|error| format!("Cannot read {}: {error}", path.display()))?;
    inspect_uf2(bytes)
}

/// Mounted RP2040 boot drives (volume RPI-RP2).
pub fn find_boot_drives() -> Vec<PathBuf> {
    platform::candidate_roots()
        .into_iter()
        .filter(|root| {
            std::fs::read_to_string(root.join("INFO_UF2.TXT"))
                .map(|info| info.lines().any(|line| line.trim() == "Board-ID: RPI-RP2"))
                .unwrap_or(false)
        })
        .collect()
}

#[cfg(windows)]
mod platform {
    use std::path::PathBuf;
    use windows_sys::Win32::Storage::FileSystem::{GetDriveTypeW, GetLogicalDrives};
    use windows_sys::Win32::System::Diagnostics::Debug::{
        SetErrorMode, SEM_FAILCRITICALERRORS, SEM_NOOPENFILEERRORBOX,
    };

    pub fn candidate_roots() -> Vec<PathBuf> {
        // Suppress "insert a disk" dialogs for empty removable drives.
        unsafe { SetErrorMode(SEM_FAILCRITICALERRORS | SEM_NOOPENFILEERRORBOX) };
        let mask = unsafe { GetLogicalDrives() };
        (0..26)
            .filter(|bit| mask & (1 << bit) != 0)
            .map(|bit| format!("{}:\\", (b'A' + bit as u8) as char))
            .filter(|root| {
                let wide: Vec<u16> = root.encode_utf16().chain(std::iter::once(0)).collect();
                unsafe { GetDriveTypeW(wide.as_ptr()) == 2 } // DRIVE_REMOVABLE
            })
            .map(PathBuf::from)
            .collect()
    }
}

#[cfg(not(windows))]
mod platform {
    use std::path::PathBuf;

    pub fn candidate_roots() -> Vec<PathBuf> {
        let user = std::env::var("USER").unwrap_or_default();
        let mut roots = Vec::new();
        for base in [format!("/media/{user}"), format!("/run/media/{user}"), "/media".to_owned()] {
            if let Ok(entries) = std::fs::read_dir(base) {
                roots.extend(entries.flatten().map(|entry| entry.path()));
            }
        }
        roots
    }
}

/// What the update will be written to, for the confirmation dialog.
pub enum FlashTarget {
    Device(device::DeviceIdentity),
    BootDrive(PathBuf),
}

pub fn current_target(service: &DeviceService) -> Result<FlashTarget, String> {
    let drives = find_boot_drives();
    match drives.len() {
        0 => {}
        1 => return Ok(FlashTarget::BootDrive(drives[0].clone())),
        _ => {
            return Err(
                "More than one RP2040 boot drive (RPI-RP2) is connected. Disconnect the others first."
                    .to_owned(),
            )
        }
    }
    if let Some(identity) = service.identity() {
        return Ok(FlashTarget::Device(identity));
    }
    service.with_link(None, |link| Ok(FlashTarget::Device(link.identity.clone())))
        .map_err(|_| {
            "No Kohlrausch macropad found. Connect it, or hold its BOOTSEL button while plugging it in, then press FLASH again."
                .to_owned()
        })
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FlashProgress {
    pub stage: String,
    pub percent: u8,
    pub message: String,
}

fn progress(app: &AppHandle, stage: &str, percent: u8, message: impl Into<String>) {
    let _ = app.emit(
        "kohlrausch://flash-progress",
        FlashProgress { stage: stage.to_owned(), percent, message: message.into() },
    );
}

fn wait_for_boot_drive(deadline: Instant) -> Result<PathBuf, String> {
    loop {
        let drives = find_boot_drives();
        match drives.len() {
            1 => return Ok(drives[0].clone()),
            0 if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(300)),
            0 => {
                return Err(
                    "The macropad did not appear as a boot drive. Unplug it, hold BOOTSEL while plugging it back in, then press FLASH again."
                        .to_owned(),
                )
            }
            _ => return Err("More than one RP2040 boot drive appeared; flashing stopped.".to_owned()),
        }
    }
}

/// Performs the update. The caller has already obtained explicit confirmation.
pub fn run_flash(app: &AppHandle, service: &DeviceService, firmware: &FirmwareImage) -> Result<String, String> {
    let (_resume, link) = service.pause();

    progress(app, "prepare", 2, "Preparing the macropad for the update…");
    let mut drives = find_boot_drives();
    let drive = match drives.len() {
        1 => drives.remove(0),
        n if n > 1 => {
            return Err("More than one RP2040 boot drive (RPI-RP2) is connected. Disconnect the others first.".to_owned())
        }
        _ => {
            let mut link = match link {
                Some(link) => link,
                None => device::find_device().ok_or_else(|| {
                    "No Kohlrausch macropad found. Connect it, or hold BOOTSEL while plugging it in.".to_owned()
                })?,
            };
            link.send_line("KOHLRAUSCH/1 BOOTSEL")?;
            let reply = link.read_response(Duration::from_secs(2))?;
            if reply != "KOHLRAUSCH/1 BOOTSEL OK" {
                return Err(
                    "The firmware on the macropad can't restart into update mode by itself (older version). Unplug it, hold BOOTSEL while plugging it back in, then press FLASH again — this is needed only once."
                        .to_owned(),
                );
            }
            drop(link);
            progress(app, "bootsel", 8, "Waiting for the macropad's boot drive…");
            wait_for_boot_drive(Instant::now() + BOOT_DRIVE_TIMEOUT)?
        }
    };

    progress(app, "write", 10, format!("Writing firmware to {}…", drive.display()));
    let target = drive.join("KOHLRAUSCH.UF2");
    let mut file = std::fs::File::create(&target)
        .map_err(|error| format!("Cannot write to the boot drive {}: {error}", drive.display()))?;
    let chunk = UF2_BLOCK_SIZE * 32;
    let total = firmware.uf2.len();
    let chunk_count = total.div_ceil(chunk);
    for (index, part) in firmware.uf2.chunks(chunk).enumerate() {
        if let Err(error) = file.write_all(part) {
            // The board reboots the moment the final block lands, which can
            // make the last write report an error even though the update is
            // complete. Let verification decide in that case.
            if index + 1 == chunk_count {
                break;
            }
            return Err(format!(
                "Writing the firmware failed: {error}. The macropad is still in update mode; press FLASH again."
            ));
        }
        let written = ((index * chunk) + part.len()).min(total);
        progress(app, "write", 10 + (written * 75 / total) as u8, format!("Writing firmware… {}%", written * 100 / total));
    }
    // The RP2040 reboots as soon as the last block arrives, so the drive may
    // vanish during the final flush; that is expected.
    let _ = file.flush();
    let _ = file.sync_all();
    drop(file);

    progress(app, "verify", 88, "Waiting for the macropad to restart…");
    let deadline = Instant::now() + VERIFY_TIMEOUT;
    loop {
        if let Some(link) = device::find_device() {
            let running = link.identity.firmware_version.clone();
            let port = link.identity.port.clone();
            if running != firmware.version {
                return Err(format!(
                    "Verification failed: the macropad restarted with firmware {running}, expected {}.",
                    firmware.version
                ));
            }
            service.adopt(link);
            progress(app, "done", 100, "Firmware verified");
            return Ok(format!("Firmware {} flashed and verified on {port}", firmware.version));
        }
        if Instant::now() >= deadline {
            return Err(
                "The firmware was copied, but the macropad did not answer within 20 seconds. Unplug it and plug it back in; if it still isn't detected, flash again."
                    .to_owned(),
            );
        }
        std::thread::sleep(Duration::from_millis(500));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn block(address: u32, block_no: u32, total: u32, payload: &[u8]) -> Vec<u8> {
        let mut block = vec![0_u8; UF2_BLOCK_SIZE];
        for (offset, value) in [
            (0, UF2_MAGIC_START0),
            (4, UF2_MAGIC_START1),
            (8, UF2_FLAG_FAMILY_ID),
            (12, address),
            (16, 256),
            (20, block_no),
            (24, total),
            (28, RP2040_FAMILY_ID),
            (508, UF2_MAGIC_END),
        ] {
            block[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
        }
        block[32..32 + payload.len()].copy_from_slice(payload);
        block
    }

    fn image(marker: &[u8], second_address: u32) -> Vec<u8> {
        let mut uf2 = block(FLASH_BASE, 0, 2, &[0; 4]);
        uf2.extend(block(second_address, 1, 2, marker));
        uf2
    }

    #[test]
    fn accepts_kohlrausch_firmware_and_reads_its_version() {
        let firmware = inspect_uf2(image(
            b"KOHLRAUSCH-FW-ID:kohlrausch-rp2040-macropad:0.2.0+20261206;",
            FLASH_BASE + 256,
        ))
        .unwrap();
        assert_eq!(firmware.version, "0.2.0+20261206");
        assert_eq!(firmware.blocks, 2);
    }

    #[test]
    fn rejects_other_boards_damaged_files_and_writes_into_config_slots() {
        assert!(inspect_uf2(image(b"KOHLRAUSCH-FW-ID:other-board:1.0;", FLASH_BASE + 256)).is_err());
        assert!(inspect_uf2(image(b"no marker", FLASH_BASE + 256)).is_err());
        let config_slot = image(b"KOHLRAUSCH-FW-ID:kohlrausch-rp2040-macropad:1;", FLASH_APP_LIMIT);
        assert!(inspect_uf2(config_slot).unwrap_err().contains("stored key settings"));
        let mut damaged = image(b"KOHLRAUSCH-FW-ID:kohlrausch-rp2040-macropad:1;", FLASH_BASE + 256);
        damaged[0] = 0;
        assert!(inspect_uf2(damaged).is_err());
        assert!(inspect_uf2(vec![0; 100]).is_err());
    }
}
