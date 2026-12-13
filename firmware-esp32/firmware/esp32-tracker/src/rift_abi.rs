//! The engine's half of RIFT's `r2_umsh_abi.h`: what RIFT 2 asks of
//! UMSHNO. Every function returns at once, reading what the interface task
//! ([`crate::rift_ui`]) keeps current or asking the communicator's node,
//! whose calls queue and return. RIFT 2 calls these only from within the
//! interface task's `r2h_*` calls.
//!
//! Nothing secret crosses: no private key, channel key, frame counter or
//! entropy is ever written to a parameter.
use core::cell::RefCell;
use core::ffi::{CStr, c_char};
use core::sync::atomic::Ordering;

use critical_section::Mutex;
use heapless::Vec;
use umsh_ux_communicator::model::{Node as _, Profile};

use crate::rift_ui::{self, node, now_ms};
use crate::{BATTERY_CHARGE, BATTERY_LEVEL, BATTERY_MV, STATS};

/// The version of `r2_umsh_abi.h` this implements.
const ABI_VERSION: u32 = 2;

const SEND_FAILED: i32 = 0;
const SEND_QUEUED: i32 = 1;
const GPS_ABSENT: i32 = 0;
const GPS_OFF: i32 = 1;
const GPS_ON: i32 = 2;

/// RIFT's own display settings, the most it writes (`R2_CFG_MAX`). Kept in
/// RAM alone for now: they last until the board restarts.
const SETTINGS_MAX: usize = crate::rift_settings::MAX;
/// RIFT 2's settings record as it stands; `rift_settings` keeps it on flash.
static SETTINGS: Mutex<RefCell<Vec<u8, SETTINGS_MAX>>> = Mutex::new(RefCell::new(Vec::new()));

/// Replaces the settings record with what was saved, before RIFT 2 starts.
pub(crate) fn replace_settings(record: &[u8]) {
    critical_section::with(|cs| {
        let mut settings = SETTINGS.borrow_ref_mut(cs);
        settings.clear();
        let _ = settings.extend_from_slice(&record[..record.len().min(SETTINGS_MAX)]);
    });
}

/// Copies the settings record into `out`; its length.
pub(crate) fn copy_settings(out: &mut [u8]) -> usize {
    critical_section::with(|cs| {
        let settings = SETTINGS.borrow_ref(cs);
        let n = settings.len().min(out.len());
        out[..n].copy_from_slice(&settings[..n]);
        n
    })
}

#[repr(C)]
pub struct R2uRadio {
    freq_mhz: f32,
    bw_khz: f32,
    sf: u8,
    cr: u8,
    tx_dbm: i8,
    region: [u8; 16],
    enabled: bool,
}

/// Copies `text` into `out`, cut at a character to fit `cap` with its
/// terminator. Returns the bytes written before the terminator.
///
/// # Safety
/// `out` is null or has room for `cap` bytes.
unsafe fn put(text: &str, out: *mut c_char, cap: usize) -> usize {
    if out.is_null() || cap == 0 {
        return 0;
    }
    let mut end = text.len().min(cap - 1);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    unsafe {
        core::ptr::copy_nonoverlapping(text.as_ptr(), out.cast::<u8>(), end);
        *out.add(end) = 0;
    }
    end
}

/// The text `utf8` points at, terminated, or `None` if it is not UTF-8.
///
/// # Safety
/// `utf8` is null or a terminated string.
unsafe fn text<'a>(utf8: *const c_char) -> Option<&'a str> {
    if utf8.is_null() {
        return None;
    }
    unsafe { CStr::from_ptr(utf8) }.to_str().ok()
}

/// The `len` bytes at `utf8`, if they are UTF-8.
///
/// # Safety
/// `utf8` is null or points at `len` bytes.
unsafe fn sized<'a>(utf8: *const c_char, len: usize) -> Option<&'a str> {
    if utf8.is_null() {
        return None;
    }
    core::str::from_utf8(unsafe { core::slice::from_raw_parts(utf8.cast::<u8>(), len) }).ok()
}

fn address(key: &[u8; 32]) -> heapless::String<44> {
    let mut out = heapless::String::new();
    for &digit in &umsh_core::base58::encode(key) {
        _ = out.push(char::from(digit));
    }
    out
}

#[unsafe(no_mangle)]
pub extern "C" fn r2u_abi_version() -> u32 {
    ABI_VERSION
}

// ─── Time and memory ─────────────────────────────────────────────────────

#[unsafe(no_mangle)]
pub extern "C" fn r2u_now_ms() -> u32 {
    now_ms()
}

#[unsafe(no_mangle)]
pub extern "C" fn r2u_now_utc() -> u32 {
    umsh_hal::wall_clock::now().unwrap_or(0)
}

#[unsafe(no_mangle)]
pub extern "C" fn r2u_set_utc(secs: u32) -> bool {
    node().is_some_and(|node| {
        node.set_time(secs);
        true
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn r2u_big_alloc(bytes: usize) -> *mut u8 {
    crate::external::rift_alloc(bytes)
}

#[unsafe(no_mangle)]
pub extern "C" fn r2u_free_heap_kb() -> u32 {
    (esp_alloc::HEAP.free() / 1024) as u32
}

// ─── This node ───────────────────────────────────────────────────────────

/// # Safety
/// `out` is null or has room for `cap` bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn r2u_node_name(out: *mut c_char, cap: usize) -> usize {
    let name = node().map(|node| node.device_name()).unwrap_or_default();
    unsafe { put(&name, out, cap) }
}

/// # Safety
/// `utf8` is null or a terminated string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn r2u_set_node_name(utf8: *const c_char) -> bool {
    match (node(), unsafe { text(utf8) }) {
        (Some(node), Some(name)) => {
            node.set_name(name);
            true
        }
        _ => false,
    }
}

/// # Safety
/// `out` is null or has room for 32 bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn r2u_self_key(out: *mut u8) -> bool {
    let Some(key) = node().and_then(|node| {
        umsh_core::base58::decode(node.address().as_bytes())
            .ok()
            .map(|key: [u8; 32]| key)
    }) else {
        return false;
    };
    if out.is_null() {
        return false;
    }
    unsafe { core::ptr::copy_nonoverlapping(key.as_ptr(), out, 32) };
    true
}

/// # Safety
/// `out` is null or has room for `cap` bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn r2u_engine_version(out: *mut c_char, cap: usize) -> usize {
    let mut version = heapless::String::<48>::new();
    _ = core::fmt::write(
        &mut version,
        format_args!("UMSHNO {}", env!("GIT_DESCRIBE")),
    );
    unsafe { put(&version, out, cap) }
}

/// # Safety
/// `out` is null or points at an `r2u_radio`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn r2u_radio(out: *mut R2uRadio) -> bool {
    let (Some(node), Some(out)) = (node(), unsafe { out.as_mut() }) else {
        return false;
    };
    let radio = node.radio();
    out.freq_mhz = radio.frequency_khz as f32 / 1000.0;
    out.bw_khz = radio.bandwidth_hz as f32 / 1000.0;
    out.sf = radio.spreading_factor;
    out.cr = radio.coding_rate;
    out.tx_dbm = radio.transmit_power;
    // The profile in force, the nearest this node has to a region.
    let profile = match radio.profile {
        Profile::Vetted(index) => node.profile(index).unwrap_or(""),
        Profile::Custom => "",
    };
    out.region = [0; 16];
    unsafe { put(profile, out.region.as_mut_ptr().cast(), out.region.len()) };
    out.enabled = radio.enabled;
    true
}

#[unsafe(no_mangle)]
pub extern "C" fn r2u_profile_count() -> i32 {
    node().map_or(0, |node| i32::try_from(node.profile_count()).unwrap_or(0))
}

/// # Safety
/// `out` is null or points at `cap` bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn r2u_profile_name(index: i32, out: *mut c_char, cap: usize) -> bool {
    let (Some(node), Ok(index)) = (node(), usize::try_from(index)) else {
        return false;
    };
    let Some(name) = node.profile(index) else {
        return false;
    };
    unsafe { put(name, out, cap) };
    true
}

#[unsafe(no_mangle)]
pub extern "C" fn r2u_profile_current() -> i32 {
    match node().map(|node| node.radio().profile) {
        Some(Profile::Vetted(index)) => i32::try_from(index).unwrap_or(-1),
        _ => -1,
    }
}

/// The node writes the profile to the device, which applies and keeps it,
/// or refuses it; `r2u_radio` then says which.
#[unsafe(no_mangle)]
pub extern "C" fn r2u_set_profile(index: i32) -> bool {
    let (Some(node), Ok(index)) = (node(), usize::try_from(index)) else {
        return false;
    };
    if index >= node.profile_count() {
        return false;
    }
    node.set_profile(index);
    true
}

#[unsafe(no_mangle)]
pub extern "C" fn r2u_set_radio_enabled(on: bool) -> bool {
    let Some(node) = node() else {
        return false;
    };
    node.set_radio_enabled(on);
    true
}

// ─── What the radio has heard ────────────────────────────────────────────

#[unsafe(no_mangle)]
pub extern "C" fn r2u_rx_count() -> u32 {
    STATS.raw(umsh_ulcp::stats::Counter::RxPackets)
}

#[unsafe(no_mangle)]
pub extern "C" fn r2u_last_rx_ms() -> u32 {
    rift_ui::LAST_RX_MS.load(Ordering::Relaxed)
}

#[unsafe(no_mangle)]
pub extern "C" fn r2u_last_rssi() -> f32 {
    rift_ui::LAST_RSSI_X10.load(Ordering::Relaxed) as f32 / 10.0
}

#[unsafe(no_mangle)]
pub extern "C" fn r2u_last_snr() -> f32 {
    rift_ui::LAST_SNR_X10.load(Ordering::Relaxed) as f32 / 10.0
}

// ─── Channels ────────────────────────────────────────────────────────────

#[unsafe(no_mangle)]
pub extern "C" fn r2u_channel_count() -> i32 {
    rift_ui::channel_count() as i32
}

/// # Safety
/// `name` is null or has room for `cap` bytes; `fingerprint` is null or
/// points at a `uint32_t`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn r2u_channel_at(
    index: i32,
    name: *mut c_char,
    cap: usize,
    fingerprint: *mut u32,
) -> bool {
    let Some((node, chat)) = node().zip(usize::try_from(index).ok().and_then(rift_ui::channel))
    else {
        return false;
    };
    let Some(summary) = node.chat(chat) else {
        return false;
    };
    unsafe {
        put(&summary.name, name, cap);
        if let Some(fingerprint) = fingerprint.as_mut() {
            *fingerprint = rift_ui::fingerprint(chat);
        }
    }
    true
}

/// # Safety
/// `utf8` is null or points at `len` bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn r2u_send_channel(index: i32, utf8: *const c_char, len: usize) -> bool {
    let Some((node, chat)) = node().zip(usize::try_from(index).ok().and_then(rift_ui::channel))
    else {
        return false;
    };
    match unsafe { sized(utf8, len) } {
        Some(text) if !text.is_empty() => node.send(chat, text, None, false).is_some(),
        _ => false,
    }
}

// ─── Peers ───────────────────────────────────────────────────────────────

#[unsafe(no_mangle)]
pub extern "C" fn r2u_peer_count() -> i32 {
    node().map_or(0, |node| node.peer_count() as i32)
}

#[unsafe(no_mangle)]
pub extern "C" fn r2u_peer_capacity() -> i32 {
    umsh_ulcp_device::MAX_DEV_PEERS as i32
}

/// # Safety
/// `key` is null or has room for 32 bytes, `name` is null or has room for
/// `cap` bytes, and `last_heard_utc` is null or points at a `uint32_t`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn r2u_peer_at(
    index: i32,
    key: *mut u8,
    name: *mut c_char,
    cap: usize,
    last_heard_utc: *mut u32,
) -> bool {
    let Some(node) = node() else {
        return false;
    };
    let Some(peer) = usize::try_from(index)
        .ok()
        .and_then(|index| node.peer_at(index))
    else {
        return false;
    };
    let (Some(summary), Some(detail)) = (node.peer(peer), node.peer_detail(peer)) else {
        return false;
    };
    let Ok(public) = umsh_core::base58::decode(detail.address.as_bytes()) else {
        return false;
    };
    let public: [u8; 32] = public;
    unsafe {
        if !key.is_null() {
            core::ptr::copy_nonoverlapping(public.as_ptr(), key, 32);
        }
        put(&summary.name, name, cap);
        // The node keeps how long ago, as text; when is not read back.
        if let Some(heard) = last_heard_utc.as_mut() {
            *heard = 0;
        }
    }
    true
}

/// # Safety
/// `key` points at 32 bytes, `utf8` at `len` bytes, and `ticket` is null
/// or points at a `uint32_t`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn r2u_send_direct(
    key: *const u8,
    utf8: *const c_char,
    len: usize,
    ticket: *mut u32,
) -> i32 {
    let (Some(node), false) = (node(), key.is_null()) else {
        return SEND_FAILED;
    };
    let Some(text) = (unsafe { sized(utf8, len) }).filter(|text| !text.is_empty()) else {
        return SEND_FAILED;
    };
    let mut public = [0u8; 32];
    unsafe { core::ptr::copy_nonoverlapping(key, public.as_mut_ptr(), 32) };
    let address = address(&public);
    let chat = node.find_direct_chat(&address).or_else(|| {
        let peer = node.saved_peer(&address).and_then(|peer| node.peer(peer))?;
        node.direct_chat(&address, &peer.name, &peer.avatar)
            .map(|chat| chat.id)
    });
    let Some(sent) = chat.and_then(|chat| node.send(chat, text, None, false)) else {
        return SEND_FAILED;
    };
    let issued = rift_ui::sent(sent.id);
    if let Some(ticket) = unsafe { ticket.as_mut() } {
        *ticket = issued;
    }
    SEND_QUEUED
}

// ─── The board ───────────────────────────────────────────────────────────

#[unsafe(no_mangle)]
pub extern "C" fn r2u_batt_percent() -> i32 {
    match BATTERY_LEVEL.load(Ordering::Acquire) {
        0xFF => -1,
        level => i32::from(level),
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn r2u_batt_external() -> bool {
    matches!(
        crate::board::battery::Rail::classify(BATTERY_MV.load(Ordering::Acquire)),
        crate::board::battery::Rail::External
    ) || matches!(BATTERY_CHARGE.load(Ordering::Acquire), 2 | 3)
}

#[unsafe(no_mangle)]
pub extern "C" fn r2u_batt_mv() -> u16 {
    BATTERY_MV.load(Ordering::Acquire)
}

#[unsafe(no_mangle)]
pub extern "C" fn r2u_gps_state() -> i32 {
    match node().and_then(|node| node.gnss_enabled()) {
        None => GPS_ABSENT,
        Some(false) => GPS_OFF,
        Some(true) => GPS_ON,
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn r2u_gps_set(on: bool) {
    if let Some(node) = node() {
        node.set_gnss_enabled(on);
    }
}

/// # Safety
/// Each pointer is null or points at its type.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn r2u_gps_fix(lat_e6: *mut i32, lon_e6: *mut i32, sats: *mut i32) -> bool {
    if !umsh_ulcp_runtime::gnss::has_fix() {
        return false;
    }
    let snapshot = umsh_ulcp_runtime::gnss::snapshot();
    let location = snapshot.location();
    if location.is_empty() {
        return false;
    }
    let (latitude, longitude) = umsh_node::location::NodeLocation::from_bytes(location).center();
    unsafe {
        if let Some(lat) = lat_e6.as_mut() {
            *lat = (latitude * 1e6) as i32;
        }
        if let Some(lon) = lon_e6.as_mut() {
            *lon = (longitude * 1e6) as i32;
        }
        if let Some(sats) = sats.as_mut() {
            *sats = i32::from(snapshot.sats_used);
        }
    }
    true
}

#[unsafe(no_mangle)]
pub extern "C" fn r2u_sound_available() -> bool {
    node().is_some_and(|node| node.sound_enabled().is_some())
}

#[unsafe(no_mangle)]
pub extern "C" fn r2u_sound(which: i32) {
    use umsh_ux_communicator::model::Cue;
    let Some(node) = node() else {
        return;
    };
    if node.sound_enabled() != Some(true) {
        return;
    }
    let cue = match which {
        0 => Cue::Direct,
        1 => Cue::Channel,
        _ => Cue::InChat,
    };
    crate::communicator::chime(cue, node.sound_volume());
}

/// # Safety
/// `buf` is null or has room for `max` bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn r2u_settings_read(buf: *mut u8, max: i32) -> i32 {
    let Ok(max) = usize::try_from(max) else {
        return 0;
    };
    if buf.is_null() {
        return 0;
    }
    critical_section::with(|cs| {
        let settings = SETTINGS.borrow_ref(cs);
        let n = settings.len().min(max);
        unsafe { core::ptr::copy_nonoverlapping(settings.as_ptr(), buf, n) };
        n as i32
    })
}

/// # Safety
/// `buf` is null or points at `len` bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn r2u_settings_write(buf: *const u8, len: i32) -> bool {
    let Ok(len) = usize::try_from(len) else {
        return false;
    };
    if buf.is_null() || len > SETTINGS_MAX {
        return false;
    }
    let record = unsafe { core::slice::from_raw_parts(buf, len) };
    let kept = critical_section::with(|cs| {
        let mut settings = SETTINGS.borrow_ref_mut(cs);
        settings.clear();
        settings.extend_from_slice(record).is_ok()
    });
    // To flash from the interface task, between frames: not from here.
    if kept {
        crate::rift_settings::mark_dirty();
    }
    kept
}

#[unsafe(no_mangle)]
pub extern "C" fn r2u_reboot() {
    if let Some(node) = node().filter(|node| node.can_restart()) {
        node.restart();
    }
}

// ─── The other engine ────────────────────────────────────────────────────

/// # Safety
/// `version` is null or has room for `cap` bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn r2u_meshcore_info(version: *mut c_char, cap: usize) -> bool {
    let Some(found) = rift_ui::meshcore() else {
        return false;
    };
    let end = found.iter().position(|&b| b == 0).unwrap_or(found.len());
    let shown = core::str::from_utf8(&found[..end]).unwrap_or("");
    unsafe { put(shown, version, cap) };
    true
}

/// Asks the interface task to hand the board to MeshCore, which it does
/// as soon as this call's frame returns: the frame counters flushed, the
/// radio asleep, `otadata` changed, a reset. Refuses at once, returning
/// false, when no MeshCore engine is installed. A step that fails later
/// is reported through `r2h_notice`, never passed over.
#[unsafe(no_mangle)]
pub extern "C" fn r2u_switch_to_meshcore() -> bool {
    if rift_ui::meshcore().is_none() {
        return false;
    }
    rift_ui::SWITCH_REQUESTED.store(true, Ordering::Release);
    true
}
