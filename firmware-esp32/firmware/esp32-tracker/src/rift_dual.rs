//! RIFT's dual-mesh T-Deck: this image runs from `app1` (`ota_1`) of
//! `partitions-rift-dual.csv`, RIFT's MeshCore engine from `app0`
//! (`ota_0`), and the bootloader's `otadata` record chooses which boots.
//! That record is the only state the two engines share; nothing here reads
//! or writes either engine's data partitions.
//!
//! - [`meshcore_info`] says whether a MeshCore engine is installed.
//! - [`switch_to_meshcore`] hands the board to it: the frame counters
//!   flushed, the radio asleep, `ota_0` selected as a new image, a reset.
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
/// Where `version[32]` and `project_name[32]` sit in `esp_app_desc_t`.
const DESC_VERSION: usize = 16;
const DESC_PROJECT: usize = 48;
const DESC_FIELD: usize = 32;

/// How long the radio is given to finish a frame and go to sleep.
const RADIO_SLEEP_LIMIT: Duration = Duration::from_secs(3);

/// Lends `flash` to this module. Called once, before the interface starts.
pub(crate) fn init(flash: &'static Flash) {
    FLASH.store(core::ptr::from_ref(flash).cast_mut(), Ordering::Release);
}

fn flash() -> Option<&'static Flash> {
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

/// Whether the whole of the MeshCore engine's image checks out: its
/// segments, its checksum and its appended hash, as the bootloader will
/// check them.
fn meshcore_image_valid() -> bool {
    let Some(flash) = flash() else {
        return false;
    };
    flash.with(|driver| {
        find(driver, PartitionType::App(AppPartitionSubType::Ota0))
            .is_some_and(|entry| entry.sha256(driver).is_ok())
    })
}

/// Hands the board to the MeshCore engine in `ota_0`, and resets into it.
///
/// Refuses, returning false, unless a MeshCore image is installed and
/// checks out whole. Otherwise the frame counters are flushed, the radio
/// is put to sleep (nothing is sent after it), `ota_0` is chosen in
/// `otadata` and marked new, so that the bootloader's rollback applies to
/// it, and the board resets. Should `otadata` refuse the change once the
/// radio is asleep, the board resets into this engine instead, since an
/// engine without its radio is no use.
pub(crate) async fn switch_to_meshcore() -> bool {
    let mut version = [0u8; DESC_FIELD];
    if !meshcore_info(&mut version) || !meshcore_image_valid() {
        debug_log(format_args!("rift: no usable MeshCore image; staying"));
        return false;
    }
    debug_log(format_args!("rift: switching to MeshCore"));
    // What the mesh has accepted is kept, as for any restart.
    crate::device_node::quiesce_for_reboot().await;
    crate::DEVICE_CTL.shutdown();
    if with_timeout(RADIO_SLEEP_LIMIT, crate::DEVICE_CTL.wait_shutdown())
        .await
        .is_err()
    {
        debug_log(format_args!("rift: radio did not report asleep"));
    }
    let chosen = with_ota(|ota| {
        ota.set_current_app_partition(AppPartitionSubType::Ota0)?;
        ota.set_current_ota_state(OtaImageState::New)
    });
    match chosen {
        Some(Ok(())) => debug_log(format_args!("rift: MeshCore chosen; restarting")),
        other => debug_log(format_args!(
            "rift: otadata refused MeshCore ({other:?}); restarting here"
        )),
    }
    esp_hal::system::software_reset()
}

/// Tells the bootloader this image works: when `otadata` selects the slot
/// running now and holds it as new or pending verification, it becomes
/// valid. Does nothing otherwise, and nothing the second time.
pub(crate) fn confirm_healthy() {
    let Some(running) = running_slot() else {
        return;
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
        Some(Ok(true)) => debug_log(format_args!("rift: image confirmed")),
        Some(Ok(false)) => {}
        other => debug_log(format_args!("rift: could not confirm ({other:?})")),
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
