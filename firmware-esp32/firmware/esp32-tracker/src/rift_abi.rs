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

use crate::communicator::Node;
use crate::rift_ui::{self, node, now_ms};
use crate::{BATTERY_CHARGE, BATTERY_LEVEL, BATTERY_MV, STATS};

/// The version of `r2_umsh_abi.h` this implements, held to the header's own
/// `R2U_ABI_VERSION` when this image is built (`build.rs` reads it): an
/// image whose two halves disagree does not build.
const ABI_VERSION: u32 = 3;
const _: () = assert!(
    ABI_VERSION == parse_u32(env!("R2U_ABI_VERSION")),
    "rift_abi.rs and the pinned r2_umsh_abi.h implement different ABI versions"
);

const fn parse_u32(text: &str) -> u32 {
    let bytes = text.as_bytes();
    let mut value = 0u32;
    let mut i = 0;
    while i < bytes.len() {
        assert!(bytes[i].is_ascii_digit());
        value = value * 10 + (bytes[i] - b'0') as u32;
        i += 1;
    }
    value
}

const SEND_FAILED: i32 = 0;
const SEND_QUEUED: i32 = 1;

/// `R2U_CONV_*`.
const CONV_CHANNEL: i32 = 1;
const CONV_DM: i32 = 2;

/// `R2U_CONTACT_*`.
const CONTACT_OK: i32 = 0;
const CONTACT_INVALID: i32 = 1;
const CONTACT_SELF: i32 = 2;
const CONTACT_FULL: i32 = 3;
const CONTACT_FAILED: i32 = 4;

/// `R2U_ANNOUNCE_*`.
const ANNOUNCE_NEAR: i32 = 0;
const ANNOUNCE_MESH: i32 = 1;
const ANNOUNCE_FAILED: i32 = 0;
const ANNOUNCE_QUEUED: i32 = 1;
const ANNOUNCE_RADIO_OFF: i32 = 2;
const ANNOUNCE_BUSY: i32 = 3;
/// UMSHNO's own introduction floods this far (`AnnounceShape::INTRODUCTION`).
const ANNOUNCE_MESH_HOPS: u8 = 5;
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
unsafe fn text_of<'a>(utf8: *const c_char) -> Option<&'a str> {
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

pub(crate) fn address(key: &[u8; 32]) -> heapless::String<44> {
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
    match (node(), unsafe { text_of(utf8) }) {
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

// ─── Nodes and contacts ──────────────────────────────────────────────────

/// `struct r2u_node`: one node, named by its whole key.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct R2uNode {
    pub key: [u8; 32],
    pub name: [u8; 32],
    pub contact: bool,
    pub verified: bool,
    pub forwards: bool,
    pub hops: u8,
    pub route: u8,
    pub reserved: [u8; 3],
    pub rssi_dbm: i16,
    pub snr_cb: i16,
    pub heard_ago_s: u32,
}
const _: () = assert!(core::mem::size_of::<R2uNode>() == 80);

/// `R2U_UNKNOWN_I16`.
pub(crate) const UNKNOWN_I16: i16 = i16::MIN;

/// # Safety
/// `out` is null or points at an `r2u_node`.
unsafe fn put_node(node: Option<R2uNode>, out: *mut R2uNode) -> bool {
    match (node, unsafe { out.as_mut() }) {
        (Some(node), Some(out)) => {
            *out = node;
            true
        }
        _ => false,
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn r2u_node_count() -> i32 {
    rift_ui::node_count() as i32
}

/// # Safety
/// `out` is null or points at an `r2u_node`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn r2u_node_at(index: i32, out: *mut R2uNode) -> bool {
    let node = usize::try_from(index).ok().and_then(rift_ui::node_at);
    unsafe { put_node(node, out) }
}

/// The 32 bytes `key` points at.
///
/// # Safety
/// `key` is null or points at 32 bytes.
unsafe fn whole_key(key: *const u8) -> Option<[u8; 32]> {
    if key.is_null() {
        return None;
    }
    let mut out = [0u8; 32];
    unsafe { core::ptr::copy_nonoverlapping(key, out.as_mut_ptr(), 32) };
    Some(out)
}

/// # Safety
/// `key` is null or points at 32 bytes; `out` is null or points at an
/// `r2u_node`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn r2u_node_find(key: *const u8, out: *mut R2uNode) -> bool {
    let node = unsafe { whole_key(key) }.and_then(|key| rift_ui::node_find(&key));
    unsafe { put_node(node, out) }
}

/// # Safety
/// `key` is null or points at 32 bytes; `out` is null or has room for
/// `cap` bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn r2u_address(key: *const u8, out: *mut c_char, cap: usize) -> usize {
    match unsafe { whole_key(key) } {
        Some(key) => unsafe { put(&address(&key), out, cap) },
        None => 0,
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn r2u_contact_capacity() -> i32 {
    umsh_ulcp_device::MAX_DEV_PEERS as i32
}

#[unsafe(no_mangle)]
pub extern "C" fn r2u_contact_count() -> i32 {
    rift_ui::contact_count() as i32
}

/// Saves the node at `address`, as UMSHNO's own interface saves a member:
/// what is known of it, kept among the saved peers, and on the device.
fn save_address(node: &Node, address: &str) -> i32 {
    if address == node.address().as_str() {
        return CONTACT_SELF;
    }
    let Some(member) = node.known_member(address) else {
        return CONTACT_INVALID;
    };
    if member.saved {
        return CONTACT_OK;
    }
    if rift_ui::contact_count() >= umsh_ulcp_device::MAX_DEV_PEERS {
        return CONTACT_FULL;
    }
    let saved = node.save_peer(&member).is_some();
    node.sort_peers();
    rift_ui::refresh_nodes(node);
    if saved { CONTACT_OK } else { CONTACT_FAILED }
}

/// # Safety
/// `text` is null or a terminated string; `key_out` is null or has room
/// for 32 bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn r2u_contact_add(text: *const c_char, key_out: *mut u8) -> i32 {
    let (Some(node), Some(text)) = (node(), unsafe { text_of(text) }) else {
        return CONTACT_INVALID;
    };
    // UMSHNO's own reading of an address or a node link: a whole address,
    // or nothing. A link's signed identity is learned as it is read.
    let umsh_ux_communicator::model::PeerEntry::Complete { address, .. } =
        node.inspect_peer(text.trim())
    else {
        return CONTACT_INVALID;
    };
    let Ok(key) = umsh_core::base58::decode(address.as_bytes()) else {
        return CONTACT_INVALID;
    };
    let key: [u8; 32] = key;
    if text.trim().starts_with("umsh:") {
        // Learns what the link says of the node, signed or not.
        _ = node.known_member(text.trim());
    }
    let result = save_address(node, &address);
    if result == CONTACT_OK && !key_out.is_null() {
        unsafe { core::ptr::copy_nonoverlapping(key.as_ptr(), key_out, 32) };
    }
    result
}

/// # Safety
/// `key` is null or points at 32 bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn r2u_contact_save(key: *const u8) -> i32 {
    let (Some(node), Some(key)) = (node(), unsafe { whole_key(key) }) else {
        return CONTACT_INVALID;
    };
    if rift_ui::node_find(&key).is_none() {
        return CONTACT_INVALID;
    }
    save_address(node, &address(&key))
}

/// # Safety
/// `key` is null or points at 32 bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn r2u_contact_forget(key: *const u8) -> bool {
    let (Some(node), Some(key)) = (node(), unsafe { whole_key(key) }) else {
        return false;
    };
    let Some(peer) = node.saved_peer(&address(&key)) else {
        return false;
    };
    node.forget_peer(peer);
    node.sort_peers();
    rift_ui::refresh_nodes(node);
    node.saved_peer(&address(&key)).is_none()
}

// ─── Announcing ──────────────────────────────────────────────────────────

/// UMSH's advertisement, asked for by a person: the device node's own,
/// signed, as the ULCP `CMD_ANNOUNCE` request it would be from a host.
#[unsafe(no_mangle)]
pub extern "C" fn r2u_announce(scope: i32) -> i32 {
    use umsh_ulcp::announce::AnnouncementKind;
    use umsh_ulcp_runtime::device_node;
    let flood_hops = match scope {
        ANNOUNCE_NEAR => 0,
        ANNOUNCE_MESH => ANNOUNCE_MESH_HOPS,
        _ => return ANNOUNCE_FAILED,
    };
    match device_node::radio_enabled() {
        Some(true) => {}
        Some(false) => return ANNOUNCE_RADIO_OFF,
        None => return ANNOUNCE_FAILED,
    }
    if !device_node::node_active() {
        return ANNOUNCE_FAILED;
    }
    if device_node::local_announce_pending() {
        return ANNOUNCE_BUSY;
    }
    let request = umsh_ulcp_device::AnnounceRequest {
        kind: AnnouncementKind::Advertisement,
        flood_hops,
        full_source: true,
        channel_key: None,
    };
    if device_node::request_local_announce(request) {
        rift_ui::announce_queued();
        ANNOUNCE_QUEUED
    } else {
        ANNOUNCE_BUSY
    }
}

// ─── Direct messages ─────────────────────────────────────────────────────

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
    let (Some(node), Some(public)) = (node(), unsafe { whole_key(key) }) else {
        return SEND_FAILED;
    };
    let Some(text) = (unsafe { sized(utf8, len) }).filter(|text| !text.is_empty()) else {
        return SEND_FAILED;
    };
    let address = address(&public);
    // A node needs no saving to be written to, as in UMSHNO's own
    // interface: the chat is made with it if there is none.
    let chat = node.find_direct_chat(&address).or_else(|| {
        let name = rift_ui::node_find(&public)
            .map(|known| rift_ui::node_name(&known))
            .unwrap_or_default();
        node.direct_chat(&address, &name, &node.avatar())
            .map(|chat| chat.id)
    });
    let Some(chat) = chat else {
        return SEND_FAILED;
    };
    // As UMSHNO's own interface sends: under forward secrecy when the
    // chat says so.
    let forward_secret = node.chat(chat).is_some_and(|chat| chat.forward_secret);
    let Some(sent) = node.send(chat, text, None, forward_secret) else {
        return SEND_FAILED;
    };
    let issued = rift_ui::sent(sent.id);
    if let Some(ticket) = unsafe { ticket.as_mut() } {
        *ticket = issued;
    }
    SEND_QUEUED
}

/// # Safety
/// `key` is null or points at 32 bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn r2u_conversation_read(kind: i32, channel_index: i32, key: *const u8) {
    let Some(node) = node() else {
        return;
    };
    let chat = match kind {
        CONV_CHANNEL => usize::try_from(channel_index)
            .ok()
            .and_then(rift_ui::channel),
        CONV_DM => unsafe { whole_key(key) }.and_then(|key| node.find_direct_chat(&address(&key))),
        _ => None,
    };
    // Only when it holds something unread: marking read writes the store.
    if let Some(chat) = chat
        && node.chat(chat).is_some_and(|summary| summary.unread)
    {
        node.opened(chat);
    }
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
