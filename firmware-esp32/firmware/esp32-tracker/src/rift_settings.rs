//! RIFT 2's own settings on the UMSHNO engine: theme, display, banners,
//! time zone. One opaque record that RIFT 2 writes whole
//! (`r2u_settings_write`), kept in the `r2cfg` partition of
//! `partitions-rift-dual.csv`, apart from UMSHNO's journals (`umsh`) and
//! chats (`chat`). It is not protocol state and holds nothing secret.
//!
//! The partition's first two sectors each hold at most one record:
//!
//! ```text
//!   magic "R2CF" | sequence | length | CRC-32 of sequence, length, data | data, padded to a word
//! ```
//!
//! The valid record with the highest sequence is the settings. A save
//! erases and writes the *other* sector, so a power cut during it leaves
//! the previous record in force. A partition with neither sector valid
//! (new, or erased) is no settings, and RIFT 2 starts from its defaults.
//!
//! Saving is done by the interface task between frames, never inside an
//! `r2u_*` call: [`mark_dirty`] asks for it, [`save_if_dirty`] does it,
//! and the interface task saves before it hands the board to MeshCore.
use core::ops::Range;
use core::sync::atomic::{AtomicBool, AtomicPtr, AtomicU32, Ordering};

use embedded_storage_async::nor_flash::{NorFlash, ReadNorFlash};
use umsh_bsp_esp32::flash_store::{Bounced, Flash, find_partition};

use crate::debug_log;

/// The partition's label in `partitions-rift-dual.csv`.
const LABEL: &str = "r2cfg";
const SECTOR: u32 = 4096;
/// "R2CF", little-endian.
const MAGIC: u32 = 0x4643_3252;
const HEADER: usize = 16;
/// The longest record RIFT 2 writes (`R2_CFG_MAX` is smaller).
pub(crate) const MAX: usize = 1100;
/// Header and data, padded to a word: what one save writes.
const RECORD: usize = (HEADER + MAX + 3) & !3;
const _: () = assert!(RECORD as u32 <= SECTOR);

/// Set by [`mark_dirty`], cleared by a save that reached flash.
static DIRTY: AtomicBool = AtomicBool::new(false);
/// The sequence of the record in force; 0 when there is none.
static SEQUENCE: AtomicU32 = AtomicU32::new(0);

fn crc32(mut crc: u32, bytes: &[u8]) -> u32 {
    crc = !crc;
    for &byte in bytes {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            crc = (crc >> 1) ^ (0xEDB8_8320 & (crc & 1).wrapping_neg());
        }
    }
    !crc
}

fn word(bytes: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]])
}

/// The first two sectors of `r2cfg`, or `None` when the table has no such
/// partition (a layout from before it, which keeps settings in RAM only).
fn sectors(flash: &'static Flash) -> Option<[u32; 2]> {
    let Range { start, end } = flash.with(|driver| find_partition(driver, LABEL)).ok()?;
    (end - start >= 2 * SECTOR).then_some([start, start + SECTOR])
}

/// Reads the record at `at` into `buffer`; its sequence and length when
/// it is whole.
async fn read_record(
    flash: &mut Bounced,
    at: u32,
    buffer: &mut [u8; RECORD],
) -> Option<(u32, usize)> {
    flash.read(at, &mut buffer[..HEADER]).await.ok()?;
    let (magic, sequence, len, crc) = (
        word(buffer, 0),
        word(buffer, 4),
        word(buffer, 8) as usize,
        word(buffer, 12),
    );
    if magic != MAGIC || len > MAX || sequence == 0 || sequence == u32::MAX {
        return None;
    }
    let padded = (len + 3) & !3;
    flash
        .read(at + HEADER as u32, &mut buffer[HEADER..HEADER + padded])
        .await
        .ok()?;
    let sum = crc32(crc32(0, &buffer[4..12]), &buffer[HEADER..HEADER + len]);
    (sum == crc).then_some((sequence, len))
}

/// Where records are laid out on their way to and from flash: PSRAM,
/// allocated once, never freed. [`Bounced`] carries them through internal
/// RAM a piece at a time.
static SCRATCH: AtomicPtr<[u8; RECORD]> = AtomicPtr::new(core::ptr::null_mut());

fn scratch() -> Option<&'static mut [u8; RECORD]> {
    let mut ptr = SCRATCH.load(Ordering::Acquire);
    if ptr.is_null() {
        ptr = crate::external::rift_alloc(RECORD).cast();
        SCRATCH.store(ptr, Ordering::Release);
    }
    // SAFETY: zeroed, sized and never freed by `rift_alloc`; used only by
    // the interface task, one call at a time, never across two of them.
    unsafe { ptr.as_mut() }
}

/// Loads the settings in force into RIFT 2's record
/// ([`crate::rift_abi::replace_settings`]). Leaves it empty, so that
/// RIFT 2 starts from its defaults, when there are none.
pub(crate) async fn load() {
    let (Some(flash), Some(buffer)) = (crate::rift_dual::flash(), scratch()) else {
        return;
    };
    let Some(sectors) = sectors(flash) else {
        debug_log(format_args!(
            "rift: no r2cfg partition; settings kept in RAM only"
        ));
        return;
    };
    let mut bounced = Bounced::new(flash);
    let mut best: Option<(u32, u32)> = None;
    for at in sectors {
        if let Some((sequence, _)) = read_record(&mut bounced, at, buffer).await
            && best.is_none_or(|(seen, _)| sequence > seen)
        {
            best = Some((sequence, at));
        }
    }
    let Some((sequence, at)) = best else {
        debug_log(format_args!("rift: no saved settings; defaults"));
        return;
    };
    let Some((_, len)) = read_record(&mut bounced, at, buffer).await else {
        return;
    };
    crate::rift_abi::replace_settings(&buffer[HEADER..HEADER + len]);
    SEQUENCE.store(sequence, Ordering::Relaxed);
    debug_log(format_args!(
        "rift: settings loaded ({len} B, record {sequence})"
    ));
}

/// The settings have changed: [`save_if_dirty`] writes them.
pub(crate) fn mark_dirty() {
    DIRTY.store(true, Ordering::Release);
}

/// Writes RIFT 2's record when it has changed since the last save. False
/// when a save was due and did not reach flash; it is then tried again at
/// the next call.
pub(crate) async fn save_if_dirty() -> bool {
    if !DIRTY.swap(false, Ordering::AcqRel) {
        return true;
    }
    let saved = save().await;
    if !saved {
        DIRTY.store(true, Ordering::Release);
    }
    saved
}

async fn save() -> bool {
    let (Some(flash), Some(buffer)) = (crate::rift_dual::flash(), scratch()) else {
        return false;
    };
    let Some(sectors) = sectors(flash) else {
        return false;
    };
    let sequence = SEQUENCE.load(Ordering::Relaxed).wrapping_add(1).max(1);
    // The sector not holding the record in force: odd sequences go in the
    // first, even in the second, so consecutive saves alternate.
    let at = sectors[(sequence as usize + 1) % 2];
    buffer.fill(0xFF);
    let len = crate::rift_abi::copy_settings(&mut buffer[HEADER..HEADER + MAX]);
    buffer[0..4].copy_from_slice(&MAGIC.to_le_bytes());
    buffer[4..8].copy_from_slice(&sequence.to_le_bytes());
    buffer[8..12].copy_from_slice(&(len as u32).to_le_bytes());
    let crc = crc32(crc32(0, &buffer[4..12]), &buffer[HEADER..HEADER + len]);
    buffer[12..16].copy_from_slice(&crc.to_le_bytes());
    let written = (HEADER + len + 3) & !3;
    let mut bounced = Bounced::new(flash);
    let ok = bounced.erase(at, at + SECTOR).await.is_ok()
        && bounced.write(at, &buffer[..written]).await.is_ok()
        && read_record(&mut bounced, at, buffer).await == Some((sequence, len));
    if ok {
        SEQUENCE.store(sequence, Ordering::Relaxed);
        debug_log(format_args!(
            "rift: settings saved ({len} B, record {sequence})"
        ));
    } else {
        debug_log(format_args!("rift: settings NOT saved (record {sequence})"));
    }
    ok
}
