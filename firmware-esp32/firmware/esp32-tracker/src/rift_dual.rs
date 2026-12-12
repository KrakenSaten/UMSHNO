//! RIFT's dual-mesh T-Deck: this image runs from `app1` (`ota_1`) of
//! `partitions-rift-dual.csv`, RIFT's MeshCore engine from `app0`
//! (`ota_0`), and the bootloader's `otadata` record chooses which boots.
//! That record is the only state the two engines share; nothing here reads
//! or writes either engine's data partitions.
//!
//! - [`meshcore_info`] says whether a MeshCore engine is installed.
//! - [`switch_to_meshcore`] hands the board to it: the frame counters
//!   flushed, the radio asleep, `ota_0` selected as a new image, a reset -
//!   and stops at the first of those that fails.
//! - [`confirm_healthy`] tells the bootloader this image works, so that
//!   it stops considering a rollback to MeshCore.
//!
//! Only RIFT 2's interface (`rift-ui`) switches or confirms. An image
//! without it never confirms itself, so the bootloader returns to MeshCore
//! at the next reset.
#![cfg_attr(not(feature = "rift-ui"), allow(dead_code))]
use core::sync::atomic::{AtomicPtr, Ordering};

use embassy_time::{Duration, with_timeout};
use esp_bootloader_esp_idf::ota::{Ota, OtaImageState};
use esp_bootloader_esp_idf::partitions::{
    self, AppPartitionSubType, DataPartitionSubType, PARTITION_TABLE_MAX_LEN, PartitionEntry,
    PartitionType,
};
use esp_storage::FlashStorage;
use umsh_bsp_esp32::flash_store::Flash;

use crate::debug_log;

/// The flash driver the storage code shares, lent here once at boot.
static FLASH: AtomicPtr<Flash> = AtomicPtr::new(core::ptr::null_mut());

/// Where `esp_app_desc_t` sits in an application image: after the 24-byte
/// image header and the first segment's 8-byte header.
const APP_DESC_OFFSET: u32 = 0x20;
/// `ESP_APP_DESC_MAGIC_WORD`.
const APP_DESC_MAGIC: u32 = 0xABCD_5432;
/// An image header's first byte.
const IMAGE_MAGIC: u8 = 0xE9;
/// `esp_image_header_t.hash_appended`: the last byte of the 24-byte header.
const HASH_APPENDED_AT: usize = 23;
/// Where `version[32]` and `project_name[32]` sit in `esp_app_desc_t`.
const DESC_VERSION: usize = 16;
const DESC_PROJECT: usize = 48;
const DESC_FIELD: usize = 32;

/// How long the radio is given to finish a frame and go to sleep.
const RADIO_SLEEP_LIMIT: Duration = Duration::from_secs(3);

/// The radio profile this engine starts on until its owner chooses one
/// (SYSTEM, Radio). UMSH's own default is a North American one (917.5 MHz)
/// that may not be used in Europe, where RIFT's dual T-Deck is built for:
/// the default here is the EU/UK narrow band plan (869.618 MHz, 10% duty),
/// the one RIFT's MeshCore engine ships on. `RIFT_UMSH_PROFILE` at build
/// time names another vetted profile.
pub(crate) fn default_profile() -> &'static umsh_ulcp::profiles::PhyProfile {
    const EUROPE: &str = "meshcore-eu-narrow";
    umsh_ulcp::profiles::by_id(option_env!("RIFT_UMSH_PROFILE").unwrap_or(EUROPE))
        .or_else(|| umsh_ulcp::profiles::by_id(EUROPE))
        .unwrap_or(umsh_ulcp::profiles::DEFAULT)
}

/// `SYSTEM_CORE_1_CONTROL_0_REG` (ESP32-S3 TRM, System Registers):
/// bit 0 run-stall, bit 1 clock gate enable, bit 2 held in reset.
const CORE_1_CONTROL_0: *mut u32 = 0x600C_0000 as *mut u32;
const CORE_1_CLKGATE_EN: u32 = 1 << 1;
const CORE_1_RESETTING: u32 = 1 << 2;

/// Puts the second core back where a cold boot leaves it: held in reset
/// with its clock off. Returns whether it was not.
///
/// This engine never starts the second core, but it is not always started
/// from a cold boot. The MeshCore engine runs FreeRTOS on both cores, and
/// its restart is a CPU reset (`RTC_SW_CPU_RST`) that leaves the second
/// core's clock on and out of reset. esp-storage then reads it as running
/// and refuses every flash write (`OtherCoreRunning`), which this engine
/// takes as storage failing: its first journal write panics. Called before
/// anything is written.
pub(crate) fn hold_app_cpu() -> bool {
    // SAFETY: a documented SYSTEM register; nothing in this image runs on,
    // starts or reads the state of the second core except esp-storage's
    // check, which this makes true.
    unsafe {
        let control = CORE_1_CONTROL_0.read_volatile();
        let ungated = control & CORE_1_CLKGATE_EN != 0 && control & CORE_1_RESETTING == 0;
        CORE_1_CONTROL_0.write_volatile(control | CORE_1_RESETTING);
        CORE_1_CONTROL_0.write_volatile((control | CORE_1_RESETTING) & !CORE_1_CLKGATE_EN);
        ungated
    }
}

/// Lends `flash` to this module. Called once, before the interface starts.
pub(crate) fn init(flash: &'static Flash) {
    FLASH.store(core::ptr::from_ref(flash).cast_mut(), Ordering::Release);
}

pub(crate) fn flash() -> Option<&'static Flash> {
    // SAFETY: set once from a `&'static Flash`, never cleared.
    unsafe { FLASH.load(Ordering::Acquire).as_ref() }
}

/// The partition table's entry for `kind`, read afresh.
fn find(driver: &mut FlashStorage<'static>, kind: PartitionType) -> Option<PartitionEntry> {
    let mut table = [0u8; PARTITION_TABLE_MAX_LEN];
    partitions::read_partition_table(driver, &mut table)
        .ok()?
        .find_partition(kind)
        .ok()
        .flatten()
}

/// How many OTA application slots the table has.
fn ota_slots(driver: &mut FlashStorage<'static>) -> usize {
    let mut table = [0u8; PARTITION_TABLE_MAX_LEN];
    let Ok(table) = partitions::read_partition_table(driver, &mut table) else {
        return 0;
    };
    table
        .iter()
        .filter(|entry| {
            matches!(
                entry.partition_type(),
                PartitionType::App(app) if app != AppPartitionSubType::Factory
                    && app != AppPartitionSubType::Test
            )
        })
        .count()
}

/// Runs `operation` on the `otadata` record, or returns `None` when the
/// table has none or its record cannot be read.
fn with_ota<R>(operation: impl FnOnce(&mut Ota<'_, 'static>) -> R) -> Option<R> {
    flash()?.with(|driver| {
        let slots = ota_slots(driver);
        let entry = find(driver, PartitionType::Data(DataPartitionSubType::Ota))?;
        let mut ota = Ota::new(entry.as_flash_region(driver), slots).ok()?;
        Some(operation(&mut ota))
    })
}

/// The MeshCore engine's slot: true when `ota_0` begins with an ESP
/// application image that carries an application descriptor, with the
/// descriptor's version, terminated, in `version`.
pub(crate) fn meshcore_info(version: &mut [u8; DESC_FIELD]) -> bool {
    let Some(flash) = flash() else {
        return false;
    };
    flash.with(|driver| {
        let Some(entry) = find(driver, PartitionType::App(AppPartitionSubType::Ota0)) else {
            return false;
        };
        let mut region = entry.as_flash_region(driver);
        let mut head = [0u8; 4];
        let mut desc = [0u8; DESC_PROJECT + DESC_FIELD];
        if region.read(0, &mut head).is_err()
            || region.read(APP_DESC_OFFSET, &mut desc).is_err()
            || head[0] != IMAGE_MAGIC
            || u32::from_le_bytes([desc[0], desc[1], desc[2], desc[3]]) != APP_DESC_MAGIC
        {
            return false;
        }
        version.copy_from_slice(&desc[DESC_VERSION..DESC_VERSION + DESC_FIELD]);
        // The descriptor's strings are terminated unless they fill it.
        version[DESC_FIELD - 1] = 0;
        true
    })
}

/// Whether the whole of the MeshCore engine's image checks out against the
/// SHA-256 appended to it, as the bootloader will check it.
///
/// An image without an appended hash is refused: for one,
/// `PartitionEntry::sha256` hashes the image without checking it against
/// anything. The Arduino core's images always carry one.
fn meshcore_image_valid() -> bool {
    let Some(flash) = flash() else {
        return false;
    };
    flash.with(|driver| {
        let Some(entry) = find(driver, PartitionType::App(AppPartitionSubType::Ota0)) else {
            return false;
        };
        let mut head = [0u8; HASH_APPENDED_AT + 1];
        if entry.as_flash_region(driver).read(0, &mut head).is_err()
            || head[0] != IMAGE_MAGIC
            || head[HASH_APPENDED_AT] != 1
        {
            return false;
        }
        entry.sha256(driver).is_ok()
    })
}

/// Why [`switch_to_meshcore`] did not reset into MeshCore.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SwitchFailure {
    /// Refused before anything changed: this engine keeps running, radio
    /// and all. The text says why, for the person who asked.
    Refused(&'static str),
    /// Abandoned once the radio had been told to stop, which cannot be
    /// undone: the caller says so and resets into this engine. `otadata`
    /// was not changed, or not completely.
    Abandoned(&'static str),
}

/// Hands the board to the MeshCore engine in `ota_0`, and resets into it.
///
/// In order, each step stopping the switch when it fails:
/// 1. a MeshCore image is installed and checks out whole, as the
///    bootloader will check it; otherwise [`SwitchFailure::Refused`];
/// 2. the frame counters reach flash (the DFU path's flush, which reports
///    a failure, not the reboot path's, which proceeds regardless);
///    otherwise [`SwitchFailure::Refused`], with the radio still running;
/// 3. the radio reports itself asleep, so nothing is on the air when
///    MeshCore takes the SX1262; otherwise [`SwitchFailure::Abandoned`],
///    and `otadata` is left choosing this engine;
/// 4. `ota_0` is chosen in `otadata` and marked new, so that the
///    bootloader's rollback applies to it; otherwise
///    [`SwitchFailure::Abandoned`].
///
/// Then the board resets, and this never returns.
pub(crate) async fn switch_to_meshcore() -> SwitchFailure {
    let mut version = [0u8; DESC_FIELD];
    if !meshcore_info(&mut version) || !meshcore_image_valid() {
        debug_log(format_args!("rift: no usable MeshCore image; staying"));
        return SwitchFailure::Refused("MeshCore image failed its check");
    }
    debug_log(format_args!("rift: switching to MeshCore"));
    // What the mesh has accepted is kept, as for any restart - and here a
    // flush that fails or never answers stops the switch: the counters
    // would otherwise be re-used after the next start of this engine.
    if crate::device_node::prepare_for_dfu().await.is_err() {
        debug_log(format_args!("rift: frame counters not flushed; staying"));
        return SwitchFailure::Refused("Switch stopped: counters not saved");
    }
    crate::DEVICE_CTL.shutdown();
    if with_timeout(RADIO_SLEEP_LIMIT, crate::DEVICE_CTL.wait_shutdown())
        .await
        .is_err()
    {
        debug_log(format_args!(
            "rift: radio did not report asleep; MeshCore not chosen"
        ));
        return SwitchFailure::Abandoned("Radio did not stop: restarting UMSHNO");
    }
    let chosen = with_ota(|ota| {
        ota.set_current_app_partition(AppPartitionSubType::Ota0)?;
        ota.set_current_ota_state(OtaImageState::New)
    });
    match chosen {
        Some(Ok(())) => {
            debug_log(format_args!("rift: MeshCore chosen; restarting"));
            esp_hal::system::software_reset()
        }
        other => {
            debug_log(format_args!("rift: otadata refused MeshCore ({other:?})"));
            SwitchFailure::Abandoned("Boot choice not saved: restarting")
        }
    }
}

/// Tells the bootloader this image works: when `otadata` selects the slot
/// running now and holds it as new or pending verification, it becomes
/// valid. Does nothing otherwise, and nothing the second time.
///
/// False when the record could not be read or written, so that the caller
/// can try again: an image left pending is rolled back at the next reset.
pub(crate) fn confirm_healthy() -> bool {
    let Some(running) = running_slot() else {
        debug_log(format_args!(
            "rift: could not confirm (booted slot unknown)"
        ));
        return false;
    };
    let outcome = with_ota(|ota| -> Result<bool, partitions::Error> {
        if ota.current_app_partition()? != running {
            return Ok(false);
        }
        match ota.current_ota_state()? {
            OtaImageState::New | OtaImageState::PendingVerify => {
                ota.set_current_ota_state(OtaImageState::Valid)?;
                Ok(true)
            }
            _ => Ok(false),
        }
    });
    match outcome {
        Some(Ok(true)) => {
            debug_log(format_args!("rift: image confirmed"));
            true
        }
        Some(Ok(false)) => true,
        other => {
            debug_log(format_args!("rift: could not confirm ({other:?})"));
            false
        }
    }
}

/// The application slot this image was booted from.
fn running_slot() -> Option<AppPartitionSubType> {
    flash()?.with(|driver| {
        let mut table = [0u8; PARTITION_TABLE_MAX_LEN];
        let table = partitions::read_partition_table(driver, &mut table).ok()?;
        match table.booted_partition().ok()??.partition_type() {
            PartitionType::App(app) => Some(app),
            _ => None,
        }
    })
}
