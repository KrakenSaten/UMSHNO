//! RIFT 2's interface on the T-Deck's panel, in place of the communicator's
//! own, over the same communicator node and chats.
//!
//! RIFT 2's presentation layer is C++ from the pinned RIFT sources, linked
//! in by `firmware/tdeck/build.rs`. It draws into a canvas in PSRAM and
//! calls back into this image through the `r2u_*` functions of
//! [`crate::rift_abi`]; this task is the only caller of its `r2h_*` entry
//! points. Nothing secret crosses: a channel is an index and a
//! fingerprint, a peer its public key.
use core::cell::RefCell;
use core::ffi::c_char;
use core::sync::atomic::{AtomicBool, AtomicI32, AtomicPtr, AtomicU32, AtomicUsize, Ordering};

use critical_section::Mutex;
use embassy_futures::select::{Either4, select, select4};
use embassy_time::{Duration, Instant, Timer};
use heapless::Vec;
use umsh_ux_communicator::input::{Arrow, Input, TouchPhase};
use umsh_ux_communicator::model::{
    ChannelChats, ChatId, ChatKind, Delivery, Direction, Message, MessageId, Node as _, NodeEvent,
    Presence, brightness_level,
};

use crate::board::display::{Area, Brightness, Display};
use crate::communicator::{CHATS_CHANGED, INPUT, Node};
use crate::heap::InPsram;
use crate::{
    BOOT_SPLASH_ACTIVE, DEVICE_LINK, DISPLAY_SHUTDOWN, DISPLAY_SHUTDOWN_DONE, STATS, debug_log,
    input_gate, rift_dual, rift_settings,
};

const WIDTH: usize = 320;
const HEIGHT: usize = 240;
const _: () = assert!(crate::board::display::FRAME_BYTES == WIDTH * HEIGHT * 2);

/// The most row spans one frame sends apart.
const SPANS: usize = 8;
/// How often RIFT 2 is ticked, as its ABI asks.
const TICK: Duration = Duration::from_secs(1);
/// The least time between frames.
const FRAME_MIN_MS: u32 = 16;
/// A touch that moves less than this is a tap (RIFT's `RIFT_TAP_SLOP_PX`).
const TAP_SLOP: i32 = 6;
/// Sent direct messages awaiting their delivery, for the trip time.
const PENDING: usize = 32;
/// How many nodes RIFT 2 is shown: every contact, then the most recently
/// heard of the rest.
const NODES: usize = 96;
/// How often the nodes are read again without an event saying so: how
/// long ago each was heard moves on, and a node heard again sends none.
const NODES_EVERY: Duration = Duration::from_secs(5);
/// How many of each conversation's newest messages are shown again at a
/// start, and how many in all: RIFT 2's view holds 96 lines.
const RESTORE_PER_CHAT: usize = 24;
const RESTORE_MAX: usize = 120;
/// Messages still arriving in parts, held until they are whole.
const PARTIAL: usize = 8;
/// `R2H_*` delivery outcomes and states.
const R2H_DELIVERED: i32 = 1;
const R2H_DELIVERED_FLOOD: i32 = 2;
const R2H_UNCONFIRMED: i32 = 3;
const R2H_UNDELIVERED: i32 = 4;
const R2H_PENDING: i32 = 5;
const R2H_TRIP_UNKNOWN: u32 = u32::MAX;
/// `R2H_ANNOUNCE_*`.
const R2H_ANNOUNCE_SENT: i32 = 1;
const R2H_ANNOUNCE_NOT_SENT: i32 = 2;
const R2H_ANNOUNCE_UNCONFIRMED: i32 = 3;
/// `R2U_CONV_*`.
const CONV_CHANNEL: i32 = 1;
const CONV_DM: i32 = 2;

/// RIFT 2's key codes (`r2_umsh_abi.h`).
const K_LEFT: u8 = 0xB4;
const K_UP: u8 = 0xB5;
const K_DOWN: u8 = 0xB6;
const K_RIGHT: u8 = 0xB7;
const K_ENTER: u8 = 0x0D;
const K_BACK: u8 = 0x08;

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Span {
    y0: i16,
    y1: i16,
}

unsafe extern "C" {
    fn r2h_begin(canvas: *mut u16) -> bool;
    fn r2h_frame(force: bool, spans: *mut Span, max: i32, next_ms: *mut u32) -> i32;
    fn r2h_key(key: u8);
    fn r2h_tap(x: i32, y: i32);
    fn r2h_drag(dy: i32);
    fn r2h_tick();
    fn r2h_incoming_channel(
        channel_index: i32,
        sender: *const c_char,
        text: *const c_char,
        len: usize,
        hops: u8,
    );
    fn r2h_incoming_direct(
        key: *const u8,
        sender: *const c_char,
        text: *const c_char,
        len: usize,
        hops: u8,
    );
    fn r2h_delivery(ticket: u32, outcome: i32, trip_ms: u32);
    fn r2h_restore(message: *const Stored);
    fn r2h_announced(outcome: i32);
    fn r2h_notice(text: *const c_char, warn: bool);
}

/// `struct r2h_stored`: one message of the history, as it is shown again.
#[repr(C)]
struct Stored {
    kind: i32,
    channel_index: i32,
    key: [u8; 32],
    outgoing: bool,
    unread: bool,
    hops: u8,
    sender: *const c_char,
    text: *const c_char,
    len: usize,
    utc: u32,
    state: i32,
    ticket: u32,
}
#[cfg(target_pointer_width = "32")]
const _: () = assert!(core::mem::size_of::<Stored>() == 68);

/// How long a switch abandoned after the radio stopped stays on the panel
/// before the reset into this engine.
const ABANDONED_NOTICE: Duration = Duration::from_millis(2500);
/// How many times confirming this image to the bootloader is tried.
const CONFIRM_TRIES: u8 = 3;

// ─── What the `r2u_*` functions read ─────────────────────────────────────

/// The node, once this task has started.
static NODE: AtomicPtr<Node> = AtomicPtr::new(core::ptr::null_mut());

/// The channels' chats in the order RIFT 2 numbers them: by chat
/// identifier, which counts up as chats are made, so a channel keeps its
/// index while it is joined.
static CHANNELS: Mutex<RefCell<ChannelChats>> = Mutex::new(RefCell::new(ChannelChats::new()));

/// The installed MeshCore engine's version, as read at start.
static MESHCORE: Mutex<RefCell<Option<[u8; 32]>>> = Mutex::new(RefCell::new(None));

/// RIFT 2 asked to switch to MeshCore; this task carries it out.
pub(crate) static SWITCH_REQUESTED: AtomicBool = AtomicBool::new(false);

/// When the last frame was counted as heard, and the count then.
pub(crate) static LAST_RX_MS: AtomicU32 = AtomicU32::new(0);
static RX_SEEN: AtomicU32 = AtomicU32::new(0);
/// The last received message's signal, in tenths, while one is known.
pub(crate) static LAST_RSSI_X10: AtomicI32 = AtomicI32::new(0);
pub(crate) static LAST_SNR_X10: AtomicI32 = AtomicI32::new(0);

/// Direct messages sent and not yet settled: the message and when it went.
static SENT: Mutex<RefCell<Vec<(MessageId, u32), PENDING>>> = Mutex::new(RefCell::new(Vec::new()));

/// Messages that arrived in part, shown once they are whole.
static PARTS: Mutex<RefCell<Vec<(ChatId, MessageId), PARTIAL>>> =
    Mutex::new(RefCell::new(Vec::new()));

/// The nodes RIFT 2 is shown (`r2u_node_*`): a snapshot in PSRAM, made and
/// read only on this task. How many it holds, how many are contacts, and
/// when it was taken.
static NODE_CACHE: AtomicPtr<crate::rift_abi::R2uNode> = AtomicPtr::new(core::ptr::null_mut());
static NODE_LEN: AtomicUsize = AtomicUsize::new(0);
static CONTACTS: AtomicUsize = AtomicUsize::new(0);
static NODES_AT_MS: AtomicU32 = AtomicU32::new(0);

/// An announcement RIFT 2 asked for waits for its outcome.
static ANNOUNCE_WAITING: AtomicBool = AtomicBool::new(false);

pub(crate) fn node() -> Option<&'static Node> {
    // SAFETY: set once from a `&'static Node`, never cleared.
    unsafe { NODE.load(Ordering::Acquire).as_ref() }
}

pub(crate) fn now_ms() -> u32 {
    Instant::now().as_millis() as u32
}

pub(crate) fn channel(index: usize) -> Option<ChatId> {
    critical_section::with(|cs| CHANNELS.borrow_ref(cs).get(index).copied())
}

pub(crate) fn channel_count() -> usize {
    critical_section::with(|cs| CHANNELS.borrow_ref(cs).len())
}

fn node_cache() -> Option<&'static mut [crate::rift_abi::R2uNode]> {
    let mut ptr = NODE_CACHE.load(Ordering::Acquire);
    if ptr.is_null() {
        ptr = crate::external::rift_alloc(NODES * core::mem::size_of::<crate::rift_abi::R2uNode>())
            .cast();
        if ptr.is_null() {
            return None;
        }
        NODE_CACHE.store(ptr, Ordering::Release);
    }
    // SAFETY: allocated once, zeroed (a valid `R2uNode` of all zeros), never
    // freed, and touched only from this task, which never holds two of these.
    Some(unsafe { core::slice::from_raw_parts_mut(ptr, NODES) })
}

pub(crate) fn node_count() -> usize {
    NODE_LEN.load(Ordering::Acquire)
}

pub(crate) fn contact_count() -> usize {
    CONTACTS.load(Ordering::Acquire)
}

/// The node at `index`, how long ago it was heard brought up to now.
pub(crate) fn node_at(index: usize) -> Option<crate::rift_abi::R2uNode> {
    if index >= node_count() {
        return None;
    }
    let mut node = *node_cache()?.get(index)?;
    if node.heard_ago_s != u32::MAX {
        let since = now_ms().wrapping_sub(NODES_AT_MS.load(Ordering::Relaxed)) / 1000;
        node.heard_ago_s = node.heard_ago_s.saturating_add(since).min(u32::MAX - 1);
    }
    Some(node)
}

/// The node whose whole key is `key`. Nothing shorter is ever looked up.
pub(crate) fn node_find(key: &[u8; 32]) -> Option<crate::rift_abi::R2uNode> {
    let cache = node_cache()?;
    let index = cache[..node_count()]
        .iter()
        .position(|node| node.key == *key)?;
    node_at(index)
}

/// What a node is called: as `r2u_node` carries it.
pub(crate) fn node_name(node: &crate::rift_abi::R2uNode) -> heapless::String<32> {
    let end = node
        .name
        .iter()
        .position(|&b| b == 0)
        .unwrap_or(node.name.len());
    let mut out = heapless::String::new();
    _ = out.push_str(core::str::from_utf8(&node.name[..end]).unwrap_or(""));
    out
}

/// Reads the nodes again: every contact, then the most recently heard of
/// the rest, back in the order they were heard.
pub(crate) fn refresh_nodes(node: &Node) {
    use crate::rift_abi::{R2uNode, UNKNOWN_I16};
    let Some(cache) = node_cache() else {
        return;
    };
    let known = node.known_nodes();
    // Whom a direct conversation is with: kept in view however long ago
    // they were heard, so no conversation loses its partner.
    let mut partners: alloc::vec::Vec<[u8; 32]> = alloc::vec::Vec::new();
    for i in 0..node.chat_count() {
        if let Some(chat) = node.chat_at(i)
            && node
                .chat(chat)
                .is_some_and(|summary| matches!(summary.kind, ChatKind::Peer { .. }))
            && let Some(key) = chat_key(node, chat)
        {
            partners.push(key);
        }
    }
    let rank = |known: &umsh_communicator::KnownNode| {
        if known.peer.is_some() {
            0
        } else if partners.contains(&known.key) {
            1
        } else {
            2
        }
    };
    let mut len = 0;
    for pass in 0..3 {
        for known in known.iter().filter(|known| rank(known) == pass) {
            let saved = known.peer.is_some();
            let Some(slot) = cache.get_mut(len) else {
                break;
            };
            let mut name = [0u8; 32];
            let shown = known
                .alias
                .as_deref()
                .or(known.name.as_deref())
                .unwrap_or("");
            let mut end = shown.len().min(name.len() - 1);
            while !shown.is_char_boundary(end) {
                end -= 1;
            }
            name[..end].copy_from_slice(&shown.as_bytes()[..end]);
            *slot = R2uNode {
                key: known.key,
                name,
                contact: saved,
                verified: known.verified,
                forwards: known.forwards,
                hops: known.hops.unwrap_or(0),
                route: known.route_repeaters.map_or(0xFF, |r| r.min(0xFE)),
                reserved: [0; 3],
                rssi_dbm: known.rssi_dbm.unwrap_or(UNKNOWN_I16),
                snr_cb: known.snr_centibels.unwrap_or(UNKNOWN_I16),
                heard_ago_s: known.heard_ago_s.map_or(u32::MAX, |s| s.min(u32::MAX - 1)),
            };
            len += 1;
        }
    }
    cache[..len].sort_by_key(|node| node.heard_ago_s);
    CONTACTS.store(
        known.iter().filter(|known| known.peer.is_some()).count(),
        Ordering::Release,
    );
    NODE_LEN.store(len, Ordering::Release);
    NODES_AT_MS.store(now_ms(), Ordering::Relaxed);
}

/// RIFT 2 queued an announcement: its outcome is to be reported.
pub(crate) fn announce_queued() {
    // Any outcome still signalled belongs to an older one.
    umsh_ulcp_runtime::device_node::LOCAL_ANNOUNCE_OUTCOME.reset();
    ANNOUNCE_WAITING.store(true, Ordering::Release);
}

pub(crate) fn meshcore() -> Option<[u8; 32]> {
    critical_section::with(|cs| *MESHCORE.borrow_ref(cs))
}

/// A direct message went: its ticket, by which RIFT 2 hears it arrived.
pub(crate) fn sent(message: MessageId) -> u32 {
    critical_section::with(|cs| {
        let mut sent = SENT.borrow_ref_mut(cs);
        if sent.is_full() {
            sent.remove(0);
        }
        _ = sent.push((message, now_ms()));
    });
    ticket(message)
}

/// Never zero, which RIFT 2 reads as no ticket.
fn ticket(message: MessageId) -> u32 {
    message.wrapping_add(1).max(1)
}

/// Stable and non-zero for a channel's chat, and drawn from its chat
/// identifier alone: nothing of the channel's key goes into it.
pub(crate) fn fingerprint(chat: ChatId) -> u32 {
    let mut x = chat ^ 0x9E37_79B9;
    x ^= x >> 16;
    x = x.wrapping_mul(0x7FEB_352D);
    x ^= x >> 15;
    x = x.wrapping_mul(0x846C_A68B);
    x ^= x >> 16;
    x.max(1)
}

fn refresh_channels(node: &Node) {
    let mut chats = ChannelChats::new();
    node.channel_chats(&mut chats);
    chats.sort_unstable();
    critical_section::with(|cs| *CHANNELS.borrow_ref_mut(cs) = chats);
}

// ─── The task ────────────────────────────────────────────────────────────

#[embassy_executor::task]
pub(crate) async fn task(
    display: Display,
    splash: umsh_ux_display_tracker::boot::BootSplash,
    node: &'static Node,
) {
    InPsram(interface(display, splash, node)).await
}

async fn interface(
    mut display: Display,
    mut splash: umsh_ux_display_tracker::boot::BootSplash,
    node: &'static Node,
) {
    let epoch = input_gate::interactive().await;
    if let Some(deadline) = splash.next_deadline() {
        Timer::at(Instant::from_millis(deadline)).await;
    }
    splash.dismiss();
    BOOT_SPLASH_ACTIVE.store(false, Ordering::Release);

    crate::communicator::prime(node).await;
    NODE.store(core::ptr::from_ref(node).cast_mut(), Ordering::Release);
    refresh_channels(node);
    node.sort_peers();
    let mut version = [0u8; 32];
    if rift_dual::meshcore_info(&mut version) {
        critical_section::with(|cs| *MESHCORE.borrow_ref_mut(cs) = Some(version));
    }
    RX_SEEN.store(
        STATS.raw(umsh_ulcp::stats::Counter::RxPackets),
        Ordering::Relaxed,
    );

    // RIFT 2 reads its settings as it starts, so they are loaded first.
    rift_settings::load().await;
    // Without a canvas there is no interface, and an image that never
    // confirms itself goes back to MeshCore at the next reset.
    let canvas = crate::external::rift_alloc(WIDTH * HEIGHT * 2).cast::<u16>();
    if canvas.is_null() || !unsafe { r2h_begin(canvas) } {
        debug_log(format_args!("rift: interface did not start"));
        core::future::pending::<()>().await;
    }
    // SAFETY: the canvas is never freed, and RIFT 2 writes it only within
    // `r2h_*` calls, all made from this task.
    let pixels = unsafe { core::slice::from_raw_parts(canvas, WIDTH * HEIGHT) };
    // What the node already holds: its nodes, and its history, shown again
    // once. The events queued until now are of messages the history holds,
    // so they are let go first rather than shown twice.
    while let Some(event) = node.next_event() {
        match event {
            NodeEvent::ChatChanged(_) | NodeEvent::ChatRemoved(_) | NodeEvent::Resync => {
                refresh_channels(node);
            }
            _ => {}
        }
    }
    refresh_nodes(node);
    restore(node);
    let mut next_nodes = Instant::now() + NODES_EVERY;
    // The least stack left so far, through bring-up; the stack is painted
    // again, so that what the interface uses is measured apart.
    #[cfg(feature = "debug-log")]
    debug_log(format_args!(
        "rift: started, stack free={}",
        crate::memory_probe::take()
    ));

    let _ = display
        .set_brightness(Brightness::level(brightness_level(node.brightness())))
        .await;
    let mut touch = Touch::default();
    let mut force = true;
    // Input was handed to RIFT 2 and is not drawn yet. RIFT 2 marks what
    // input changes, so the frame drawn for it sends only changed rows.
    let mut input_taken = false;
    let mut shown = false;
    let mut confirmed = false;
    let mut confirm_tries = 0u8;
    let mut next_frame = Instant::now();
    let mut next_tick = Instant::now() + TICK;

    loop {
        // Input is drawn at once, as MeshCore's loop draws a key in the turn
        // that takes it: waiting for the next scheduled frame, which RIFT 2
        // puts up to a second away on a still screen, left a key that long
        // before it showed.
        if Instant::now() >= next_frame || force || input_taken {
            let wait = draw(&mut display, pixels, force).await;
            force = false;
            input_taken = false;
            next_frame = Instant::now() + Duration::from_millis(u64::from(wait));
            if !shown {
                let _ = display.set_display_on(true).await;
                input_gate::shown(epoch);
                shown = true;
            }
        }
        if !confirmed
            && confirm_tries < CONFIRM_TRIES
            && shown
            && umsh_ulcp_runtime::device_node::radio_enabled().is_some()
        {
            confirm_tries += 1;
            match rift_dual::confirm_healthy().await {
                Some(rift_dual::Confirmed::Yes) => confirmed = true,
                Some(rift_dual::Confirmed::Repaired) => {
                    confirmed = true;
                    notice(c"A damaged boot record was replaced", false);
                    force = true;
                }
                None => {}
            }
            if !confirmed && confirm_tries == CONFIRM_TRIES {
                notice(c"Not confirmed: next restart returns to MeshCore", true);
                force = true;
            }
        }

        let woken = select4(
            INPUT.receive(),
            Timer::at(next_frame.min(next_tick)),
            select(CHATS_CHANGED.wait(), DEVICE_LINK.ready()),
            DISPLAY_SHUTDOWN.wait(),
        )
        .await;
        match woken {
            Either4::First(first) => {
                let mut next = Some(first);
                while let Some(input) = next {
                    apply(input, &mut touch);
                    next = INPUT.try_receive().ok();
                }
                input_taken = true;
                #[cfg(feature = "rift-qual")]
                perf::input();
            }
            Either4::Second(()) => {}
            Either4::Third(_) => {}
            Either4::Fourth(_) => {
                let _ = display.sleep().await;
                DISPLAY_SHUTDOWN_DONE.signal(());
                core::future::pending::<()>().await;
            }
        }
        if Instant::now() >= next_tick {
            next_tick = Instant::now() + TICK;
            heard();
            unsafe { r2h_tick() };
        }
        node.pump();
        let mut nodes_changed = false;
        while let Some(event) = node.next_event() {
            nodes_changed |= take(node, event);
        }
        if nodes_changed || Instant::now() >= next_nodes {
            next_nodes = Instant::now() + NODES_EVERY;
            refresh_nodes(node);
        }
        if ANNOUNCE_WAITING.load(Ordering::Acquire)
            && let Some(outcome) = umsh_ulcp_runtime::device_node::LOCAL_ANNOUNCE_OUTCOME.try_take()
        {
            use umsh_ulcp_runtime::device_node::LocalAnnounceOutcome;
            ANNOUNCE_WAITING.store(false, Ordering::Release);
            let outcome = match outcome {
                LocalAnnounceOutcome::Sent => R2H_ANNOUNCE_SENT,
                LocalAnnounceOutcome::NotSent => R2H_ANNOUNCE_NOT_SENT,
                LocalAnnounceOutcome::Unconfirmed => R2H_ANNOUNCE_UNCONFIRMED,
            };
            unsafe { r2h_announced(outcome) };
        }
        #[cfg(feature = "rift-qual")]
        match qual_take(pixels).await {
            QualTaken::Nothing => {}
            QualTaken::Keys => input_taken = true,
            QualTaken::Dump => force = true,
        }
        // A failed save stays due, and is tried again next time round. Not
        // while input waits to be drawn: the flash write would hold up the
        // frame that shows it, and the save follows in the next turn.
        if !input_taken {
            rift_settings::save_if_dirty().await;
        }
        // Before the next frame, which shows what became of the switch.
        if SWITCH_REQUESTED.swap(false, Ordering::AcqRel) {
            // Display settings are not worth refusing a switch over, but
            // they are worth one more try before it.
            if !rift_settings::save_if_dirty().await {
                debug_log(format_args!("rift: settings not saved before the switch"));
            }
            match rift_dual::switch_to_meshcore().await {
                rift_dual::SwitchFailure::Refused(why) => {
                    debug_log(format_args!("rift: staying on UMSHNO: {why}"));
                    notice_str(why, true);
                    force = true;
                }
                rift_dual::SwitchFailure::Abandoned(why) => {
                    // The radio is stopped for good: say why, then start
                    // this engine afresh, which starts its radio again.
                    debug_log(format_args!("rift: switch abandoned: {why}"));
                    notice_str(why, true);
                    draw(&mut display, pixels, true).await;
                    Timer::after(ABANDONED_NOTICE).await;
                    esp_hal::system::software_reset();
                }
            }
        }
    }
}

// ─── Hardware qualification (`rift-qual`), never in a release image ─────

/// Keys typed from the host, and 0 for a panel dump.
#[cfg(feature = "rift-qual")]
static QUAL_IN: embassy_sync::channel::Channel<
    embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex,
    u8,
    64,
> = embassy_sync::channel::Channel::new();
/// Where [`qual_feed`] is in ESC 'R' ('K' key | 'S' | 'M').
#[cfg(feature = "rift-qual")]
static QUAL_STATE: AtomicU32 = AtomicU32::new(0);
/// The host asked for the memory report (ESC 'R' 'M').
#[cfg(feature = "rift-qual")]
static QUAL_MEMORY: AtomicBool = AtomicBool::new(false);

/// Reads the wired transport's bytes for the host's keys and dump
/// requests. ULCP frames are 0x7E-delimited, and these sequences are not
/// inside one, so its decoder discards them as noise.
#[cfg(feature = "rift-qual")]
pub(crate) fn qual_feed(bytes: &[u8]) {
    for &byte in bytes {
        let state = QUAL_STATE.load(Ordering::Relaxed);
        let next = match (state, byte) {
            (_, 0x1B) => 1,
            (1, b'R') => 2,
            (2, b'K') => 3,
            (2, b'S') => {
                let _ = QUAL_IN.try_send(0);
                0
            }
            (2, b'M') => {
                QUAL_MEMORY.store(true, Ordering::Relaxed);
                0
            }
            (2, b'P') => {
                perf::REPORT.store(true, Ordering::Relaxed);
                0
            }
            (3, key) => {
                perf::key_arrived();
                // As the board's own keys go: through the input gate, as
                // the communicator's inputs. Keys the board has no input
                // for go to RIFT 2 directly.
                match qual_input(key) {
                    Some(input) => input_gate::finish_gesture(input, input_gate::start_gesture()),
                    None => {
                        let _ = QUAL_IN.try_send(key);
                    }
                }
                0
            }
            _ => 0,
        };
        QUAL_STATE.store(next, Ordering::Relaxed);
    }
}

/// The board's input for a RIFT 2 key code, where it has one.
#[cfg(feature = "rift-qual")]
fn qual_input(key: u8) -> Option<Input> {
    Some(match key {
        K_UP => Input::Move(Arrow::Up),
        K_DOWN => Input::Move(Arrow::Down),
        K_LEFT => Input::Move(Arrow::Left),
        K_RIGHT => Input::Move(Arrow::Right),
        K_ENTER => Input::Enter,
        K_BACK => Input::Backspace,
        b' ' => Input::Space,
        0x21..=0x7E => Input::Character(char::from(key)),
        _ => return None,
    })
}

/// Acts on what the host sent: keys pressed as typed, or the panel as
/// text lines `RS<row>.<part> <hex>`, big-endian RGB565, 40 pixels a line.
#[cfg(feature = "rift-qual")]
enum QualTaken {
    Nothing,
    Keys,
    Dump,
}

#[cfg(feature = "rift-qual")]
async fn qual_take(pixels: &[u16]) -> QualTaken {
    let mut any = QualTaken::Nothing;
    if perf::REPORT.swap(false, Ordering::Relaxed) {
        perf::report();
    }
    if QUAL_MEMORY.swap(false, Ordering::Relaxed) {
        // The least stack left since the last report (or the interface's
        // start), then since boot; and the internal heap.
        let recent = crate::memory_probe::take();
        let stack = crate::memory_probe::stack();
        let free = esp_alloc::HEAP.free();
        debug_log(format_args!(
            "RIFTMEM stack_free_recent={} stack_free_boot={} stack_used={} heap_free={} heap_largest={}",
            recent,
            stack.margin,
            stack.used,
            free,
            crate::memory_probe::largest_allocation(free)
        ));
        // The node's public key, by which its identity is followed across
        // engine switches; public, and only its start.
        let mut key = [0u8; 32];
        if unsafe { crate::rift_abi::r2u_self_key(key.as_mut_ptr()) } {
            debug_log(format_args!(
                "RIFTID {:02x}{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
                key[0], key[1], key[2], key[3], key[4], key[5], key[6], key[7]
            ));
        }
    }
    while let Ok(byte) = QUAL_IN.try_receive() {
        if byte != 0 {
            unsafe { r2h_key(byte) };
            perf::input();
            if matches!(any, QualTaken::Nothing) {
                any = QualTaken::Keys;
            }
            continue;
        }
        any = QualTaken::Dump;
        crate::debug_text("RIFTSHOT 320 240").await;
        const HEX: &[u8; 16] = b"0123456789abcdef";
        for (y, row) in pixels.chunks(WIDTH).enumerate() {
            for (part, run) in row.chunks(40).enumerate() {
                let mut line = [0u8; 12 + 160];
                let head = b"RS";
                line[..2].copy_from_slice(head);
                line[2] = b'0' + (y / 100) as u8;
                line[3] = b'0' + (y / 10 % 10) as u8;
                line[4] = b'0' + (y % 10) as u8;
                line[5] = b'.';
                line[6] = b'0' + part as u8;
                line[7] = b' ';
                let mut n = 8;
                for &px in run {
                    for byte in px.to_be_bytes() {
                        line[n] = HEX[usize::from(byte >> 4)];
                        line[n + 1] = HEX[usize::from(byte & 15)];
                        n += 2;
                    }
                }
                crate::debug_text(core::str::from_utf8(&line[..n]).unwrap_or("")).await;
            }
        }
        crate::debug_text("RIFTSHOT END").await;
    }
    any
}

/// Shows `text` on RIFT 2's status strip; `warn` when something failed.
fn notice(text: &core::ffi::CStr, warn: bool) {
    unsafe { r2h_notice(text.as_ptr(), warn) };
}

/// [`notice`] for a Rust string, cut to what the strip holds.
fn notice_str(text: &str, warn: bool) {
    let mut line = [0u8; 72];
    let n = text.len().min(line.len() - 1);
    line[..n].copy_from_slice(&text.as_bytes()[..n]);
    // SAFETY: terminated within `line`; RIFT copies it before returning.
    unsafe { r2h_notice(line.as_ptr().cast(), warn) };
}

/// Draws a frame if RIFT 2 has one, and sends the rows it changed. Returns
/// how long until it wants drawing again.
async fn draw(display: &mut Display, pixels: &[u16], force: bool) -> u32 {
    let mut spans = [Span::default(); SPANS];
    let mut wait = 0u32;
    #[cfg(feature = "rift-qual")]
    let started = Instant::now();
    let count = unsafe { r2h_frame(force, spans.as_mut_ptr(), SPANS as i32, &mut wait) };
    let count = usize::try_from(count).unwrap_or(0).min(SPANS);
    #[cfg(feature = "rift-qual")]
    let rendered = Instant::now();
    #[cfg(feature = "rift-qual")]
    let mut copied = rendered;
    if count > 0 {
        let frame = display.color().bytes_mut();
        let mut areas = [Area::default(); SPANS];
        for (area, span) in areas.iter_mut().zip(&spans[..count]) {
            let y0 = usize::try_from(span.y0).unwrap_or(0).min(HEIGHT);
            let y1 = usize::try_from(span.y1).unwrap_or(0).clamp(y0, HEIGHT);
            let rows = y0 * WIDTH..y1 * WIDTH;
            to_panel_order(
                &pixels[rows.clone()],
                &mut frame[rows.start * 2..rows.end * 2],
            );
            *area = Area::new(0, y0 as u16, WIDTH as u16, (y1 - y0) as u16);
        }
        #[cfg(feature = "rift-qual")]
        {
            copied = Instant::now();
        }
        // A frame the panel refused is sent again whole with the next.
        if display.present(&areas[..count]).await.is_err() {
            let _ = display
                .present(&[Area::new(0, 0, WIDTH as u16, HEIGHT as u16)])
                .await;
        }
    }
    #[cfg(feature = "rift-qual")]
    perf::frame(started, rendered, copied, &spans[..count]);
    wait.max(FRAME_MIN_MS)
}

/// What the bench reads of the interface's responsiveness (`rift-qual`):
/// from a key reaching this image to the end of the transfer of the first
/// frame drawn after it, and what each frame cost.
#[cfg(feature = "rift-qual")]
mod perf {
    use super::{Instant, Mutex, RefCell, Span, debug_log};
    use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};

    /// The host asked for the report (ESC 'R' 'P').
    pub(super) static REPORT: AtomicBool = AtomicBool::new(false);
    /// When the oldest key not yet on the panel arrived, in microseconds
    /// (wrapping); 0 for none.
    static KEY_AT: AtomicU32 = AtomicU32::new(0);

    #[derive(Default, Clone, Copy)]
    struct Stat {
        n: u32,
        sum: u64,
        max: u32,
    }
    impl Stat {
        fn add(&mut self, us: u64) {
            let us = us.min(u64::from(u32::MAX)) as u32;
            self.n += 1;
            self.sum += u64::from(us);
            self.max = self.max.max(us);
        }
        fn mean(&self) -> u32 {
            if self.n == 0 {
                0
            } else {
                (self.sum / u64::from(self.n)) as u32
            }
        }
    }
    #[derive(Default)]
    struct Perf {
        latency: Stat,
        render: Stat,
        copy: Stat,
        present: Stat,
        rows: u32,
        calls: u32,
        /// When the oldest input taken and not yet drawn was taken.
        pending: Option<u32>,
    }
    static PERF: Mutex<RefCell<Option<Perf>>> = Mutex::new(RefCell::new(None));

    fn with<R>(f: impl FnOnce(&mut Perf) -> R) -> R {
        critical_section::with(|cs| f(PERF.borrow_ref_mut(cs).get_or_insert_with(Perf::default)))
    }

    fn now() -> u32 {
        (Instant::now().as_micros() as u32).max(1)
    }

    /// A key from the host reached this image.
    pub(super) fn key_arrived() {
        let _ = KEY_AT.compare_exchange(0, now(), Ordering::AcqRel, Ordering::Relaxed);
    }

    /// Inputs were handed to RIFT 2.
    pub(super) fn input() {
        let at = match KEY_AT.swap(0, Ordering::AcqRel) {
            0 => now(),
            at => at,
        };
        with(|p| {
            p.pending.get_or_insert(at);
        });
    }

    /// A call of `r2h_frame` and what followed it.
    pub(super) fn frame(started: Instant, rendered: Instant, copied: Instant, spans: &[Span]) {
        let done = Instant::now();
        let render = (rendered - started).as_micros();
        with(|p| {
            p.calls += 1;
            // A call with nothing to draw returns in a few microseconds.
            let drew = !spans.is_empty() || render > 300;
            if !drew {
                return;
            }
            p.render.add(render);
            if !spans.is_empty() {
                p.copy.add((copied - rendered).as_micros());
                p.present.add((done - copied).as_micros());
                p.rows += spans
                    .iter()
                    .map(|s| u32::try_from(s.y1 - s.y0).unwrap_or(0))
                    .sum::<u32>();
            }
            if let Some(at) = p.pending.take() {
                p.latency
                    .add(u64::from((done.as_micros() as u32).wrapping_sub(at)));
            }
        });
    }

    /// Prints what was measured since the last report, and starts again.
    pub(super) fn report() {
        let p = with(|p| {
            let pending = p.pending;
            let out = core::mem::take(p);
            p.pending = pending;
            out
        });
        debug_log(format_args!(
            "RIFTPERF k={} lm={} lx={} d={} rm={} rx={} s={} r={} cm={} cx={} xm={} xx={} c={} f={}",
            p.latency.n,
            p.latency.mean(),
            p.latency.max,
            p.render.n,
            p.render.mean(),
            p.render.max,
            p.present.n,
            p.rows,
            p.copy.mean(),
            p.copy.max,
            p.present.mean(),
            p.present.max,
            p.calls,
            esp_hal::clock::cpu_clock().as_mhz(),
        ));
    }
}

/// The canvas is in native (little-endian) order, the panel's frame
/// big-endian. Both are in PSRAM, where every access counts, so two pixels
/// go across in one 32-bit word when both sides are word-aligned, as the
/// canvas and the frame are; otherwise one at a time.
fn to_panel_order(pixels: &[u16], frame: &mut [u8]) {
    debug_assert_eq!(frame.len(), pixels.len() * 2);
    // SAFETY: any bit pattern is a valid u32 and u8; `align_to` keeps the
    // views within the slices.
    let (head, words, tail) = unsafe { pixels.align_to::<u32>() };
    let (frame_head, frame_words, frame_tail) = unsafe { frame.align_to_mut::<u32>() };
    if head.is_empty()
        && tail.is_empty()
        && frame_head.is_empty()
        && frame_tail.is_empty()
        && words.len() == frame_words.len()
    {
        for (out, &pair) in frame_words.iter_mut().zip(words) {
            // [lo0 hi0 lo1 hi1] in memory becomes [hi0 lo0 hi1 lo1].
            *out = ((pair & 0x00FF_00FF) << 8) | ((pair >> 8) & 0x00FF_00FF);
        }
        return;
    }
    for (bytes, pixel) in frame.chunks_exact_mut(2).zip(pixels) {
        bytes.copy_from_slice(&pixel.to_be_bytes());
    }
}

/// Where a finger went down, and how far it has moved.
#[derive(Default)]
struct Touch {
    last_y: i32,
    travel: i32,
}

/// Hands RIFT 2 one input, as its keys, taps and drags.
fn apply(input: Input, touch: &mut Touch) {
    let key = |key: u8| unsafe { r2h_key(key) };
    match input {
        Input::Move(arrow) => key(match arrow {
            Arrow::Up => K_UP,
            Arrow::Down => K_DOWN,
            Arrow::Left => K_LEFT,
            Arrow::Right => K_RIGHT,
        }),
        Input::Turn(detents) => {
            let code = if detents < 0 { K_UP } else { K_DOWN };
            for _ in 0..detents.unsigned_abs() {
                key(code);
            }
        }
        Input::Press | Input::Enter => key(K_ENTER),
        Input::Backspace => key(K_BACK),
        Input::Space => key(b' '),
        Input::Key { plain: c, .. } | Input::Character(c) => {
            if let Ok(byte) = u8::try_from(u32::from(c))
                && byte >= b' '
            {
                key(byte);
            }
        }
        Input::Touch { phase, x, y, .. } => {
            let (x, y) = (i32::from(x), i32::from(y));
            match phase {
                TouchPhase::Started => {
                    *touch = Touch {
                        last_y: y,
                        travel: 0,
                    }
                }
                TouchPhase::Moved => {
                    let dy = y - touch.last_y;
                    if dy != 0 {
                        touch.travel += dy.abs();
                        touch.last_y = y;
                        unsafe { r2h_drag(dy) };
                    }
                }
                TouchPhase::Ended if touch.travel <= TAP_SLOP => unsafe { r2h_tap(x, y) },
                TouchPhase::Ended | TouchPhase::Cancelled => {}
            }
        }
        _ => {}
    }
}

/// Notes when the radio last heard a frame.
fn heard() {
    let count = STATS.raw(umsh_ulcp::stats::Counter::RxPackets);
    if RX_SEEN.swap(count, Ordering::Relaxed) != count {
        LAST_RX_MS.store(now_ms().max(1), Ordering::Relaxed);
    }
}

/// Takes one of the node's events to RIFT 2. Returns whether the nodes
/// RIFT 2 is shown are to be read again.
fn take(node: &Node, event: NodeEvent) -> bool {
    match event {
        NodeEvent::Arrived { chat, message } => {
            arrived(node, chat, message);
            false
        }
        NodeEvent::MessageChanged { chat, message } => {
            // One arriving in parts is shown once it is whole.
            let held = critical_section::with(|cs| {
                PARTS
                    .borrow_ref(cs)
                    .iter()
                    .any(|&held| held == (chat, message))
            });
            if held {
                arrived(node, chat, message);
            }
            false
        }
        NodeEvent::Settled { chat, message } => {
            settled(node, chat, message);
            false
        }
        NodeEvent::ChatChanged(_) | NodeEvent::ChatRemoved(_) => {
            refresh_channels(node);
            false
        }
        NodeEvent::PeerChanged(_) | NodeEvent::PeerRemoved(_) => {
            node.sort_peers();
            true
        }
        NodeEvent::IdentitiesLearned | NodeEvent::PlacesChanged | NodeEvent::RouteChanged(_) => {
            true
        }
        NodeEvent::Resync => {
            refresh_channels(node);
            node.sort_peers();
            true
        }
        _ => false,
    }
}

/// The repeaters between, as RIFT counts them, of a message received:
/// UMSH counts the links, and one is heard directly. 0xFF when unknown.
fn repeaters_between(node: &Node, chat: ChatId, message: MessageId) -> u8 {
    node.details(chat, message)
        .and_then(|details| details.hops)
        .map_or(0xFF, |hops| hops.saturating_sub(1).min(0x3F))
}

/// The whole public key of the node a direct chat is with, saved or not.
fn chat_key(node: &Node, chat: ChatId) -> Option<[u8; 32]> {
    let member = node.chat_member(chat)?;
    umsh_core::base58::decode(member.address?.as_bytes()).ok()
}

/// RIFT 2's index of the channel `chat`.
fn channel_index(chat: ChatId) -> Option<usize> {
    critical_section::with(|cs| CHANNELS.borrow_ref(cs).iter().position(|&c| c == chat))
}

/// Whether a message is one RIFT 2 shows: present, whole, with something
/// to say.
fn shown(message: &Message) -> bool {
    message.status.is_none()
        && !message.deleted
        && message.presence == Presence::Present
        && message.parts.is_none()
        && !message.text.is_empty()
}

fn arrived(node: &Node, chat: ChatId, message: MessageId) {
    let Some(received) = node.message(chat, message) else {
        return;
    };
    if received.direction != Direction::Inbound || received.status.is_some() || received.deleted {
        return;
    }
    // Held while it arrives in parts; let go once it is whole, or gone.
    let whole = received.parts.is_none();
    critical_section::with(|cs| {
        let mut parts = PARTS.borrow_ref_mut(cs);
        parts.retain(|&held| held != (chat, message));
        if !whole {
            if parts.is_full() {
                parts.remove(0);
            }
            _ = parts.push((chat, message));
        }
    });
    if !shown(&received) {
        return;
    }
    let Some(summary) = node.chat(chat) else {
        return;
    };
    if let Some(details) = node.details(chat, message) {
        if let Some(rssi) = details.rssi {
            LAST_RSSI_X10.store(i32::from(rssi) * 10, Ordering::Relaxed);
        }
        if let Some(snr) = details.snr {
            LAST_SNR_X10.store(i32::from(snr), Ordering::Relaxed);
        }
    }
    LAST_RX_MS.store(now_ms().max(1), Ordering::Relaxed);
    let hops = repeaters_between(node, chat, message);
    // The whole text, by its length: RIFT 2 shows all of it.
    let text: &str = &received.text;
    match summary.kind {
        ChatKind::Channel { .. } => {
            let Some(index) = channel_index(chat) else {
                return;
            };
            let sender: CText<32> =
                CText::new(received.sender.as_ref().map_or("", |sender| &sender.name));
            unsafe {
                r2h_incoming_channel(
                    index as i32,
                    sender.as_ptr(),
                    text.as_ptr().cast(),
                    text.len(),
                    hops,
                );
            }
        }
        ChatKind::Peer { .. } => {
            // Saved or only heard: a direct message is shown either way, by
            // the whole key of the node it came from.
            let Some(key) = chat_key(node, chat) else {
                return;
            };
            let sender: CText<40> = CText::new(&summary.name);
            unsafe {
                r2h_incoming_direct(
                    key.as_ptr(),
                    sender.as_ptr(),
                    text.as_ptr().cast(),
                    text.len(),
                    hops,
                );
            }
        }
    }
}

/// What RIFT 2 is told of a direct message's delivery. Only an
/// acknowledgment is delivered; none of the states before one is.
fn delivery_state(delivery: Delivery) -> i32 {
    match delivery {
        Delivery::Delivered => R2H_DELIVERED,
        Delivery::Flooded => R2H_DELIVERED_FLOOD,
        Delivery::Unconfirmed => R2H_UNCONFIRMED,
        Delivery::Undelivered => R2H_UNDELIVERED,
        Delivery::Sending | Delivery::Sent | Delivery::Confirming => R2H_PENDING,
    }
}

fn settled(node: &Node, chat: ChatId, message: MessageId) {
    let Some(sent) = node.message(chat, message) else {
        return;
    };
    if sent.direction != Direction::Outbound
        || !node
            .chat(chat)
            .is_some_and(|summary| matches!(summary.kind, ChatKind::Peer { .. }))
    {
        return;
    }
    let outcome = delivery_state(sent.delivery);
    if outcome == R2H_PENDING {
        return;
    }
    // When it went is known only for one sent since this start and still
    // in `SENT`; the outcome is reported either way, by its ticket, so a
    // message pushed out of the table or sent before a restart still gets
    // it - a late acknowledgment included.
    let sent_at = critical_section::with(|cs| {
        let mut table = SENT.borrow_ref_mut(cs);
        let at = table
            .iter()
            .find(|&&(id, _)| id == message)
            .map(|&(_, at)| at);
        if outcome == R2H_DELIVERED || outcome == R2H_DELIVERED_FLOOD {
            table.retain(|&(id, _)| id != message);
        }
        at
    });
    let trip = match sent_at {
        Some(at) => now_ms().wrapping_sub(at).min(R2H_TRIP_UNKNOWN - 1),
        _ => R2H_TRIP_UNKNOWN,
    };
    unsafe { r2h_delivery(ticket(message), outcome, trip) };
}

/// Shows the history the node holds again, as RIFT 2 starts: each
/// conversation's newest messages, all of them oldest first.
fn restore(node: &Node) {
    struct Item {
        chat: ChatId,
        message: MessageId,
        time: u32,
        unread: bool,
    }
    let mut items: alloc::vec::Vec<Item> = alloc::vec::Vec::new();
    for i in 0..node.chat_count() {
        let Some(chat) = node.chat_at(i) else {
            continue;
        };
        let Some(summary) = node.chat(chat) else {
            continue;
        };
        if matches!(summary.kind, ChatKind::Channel { .. }) && channel_index(chat).is_none() {
            continue;
        }
        let rows = node.rows(chat);
        let first = items.len();
        // A message without a time keeps its place in its conversation: it
        // takes the time of the one before it.
        let mut time = 0u32;
        for row in rows.saturating_sub(RESTORE_PER_CHAT)..rows {
            let Some(message) = node.row_id(chat, row) else {
                continue;
            };
            if let Some(at) = node.message(chat, message).and_then(|m| m.time) {
                time = at;
            }
            items.push(Item {
                chat,
                message,
                time,
                unread: false,
            });
        }
        // Every message of an unread chat carries the mark, so it is not lost
        // when its newest is not one RIFT 2 shows; RIFT 2 marks it once.
        if summary.unread {
            for item in &mut items[first..] {
                item.unread = true;
            }
        }
    }
    items.sort_by_key(|item| item.time);
    let skip = items.len().saturating_sub(RESTORE_MAX);
    let mut shown_count = 0usize;
    for item in &items[skip..] {
        if restore_one(node, item.chat, item.message, item.unread) {
            shown_count += 1;
        }
    }
    debug_log(format_args!(
        "rift: history restored, {shown_count} messages"
    ));
}

/// One message of the history, to RIFT 2. Whether it was shown.
fn restore_one(node: &Node, chat: ChatId, message: MessageId, unread: bool) -> bool {
    let Some(kept) = node.message(chat, message) else {
        return false;
    };
    if !shown(&kept) {
        return false;
    }
    let Some(summary) = node.chat(chat) else {
        return false;
    };
    let outgoing = kept.direction == Direction::Outbound;
    let mut stored = Stored {
        kind: CONV_CHANNEL,
        channel_index: 0,
        key: [0; 32],
        outgoing,
        unread,
        hops: if outgoing {
            0xFF
        } else {
            repeaters_between(node, chat, message)
        },
        sender: core::ptr::null(),
        text: kept.text.as_ptr().cast(),
        len: kept.text.len(),
        utc: kept.time.unwrap_or(0),
        state: 0,
        ticket: 0,
    };
    let sender: CText<40> = match summary.kind {
        ChatKind::Channel { .. } => {
            let Some(index) = channel_index(chat) else {
                return false;
            };
            stored.channel_index = index as i32;
            match (&kept.sender, outgoing) {
                (Some(sender), false) => CText::new(&sender.name),
                _ => CText::new(&summary.name),
            }
        }
        ChatKind::Peer { .. } => {
            let Some(key) = chat_key(node, chat) else {
                return false;
            };
            stored.kind = CONV_DM;
            stored.key = key;
            if outgoing {
                stored.ticket = ticket(message);
                stored.state = match kept.delivery {
                    // Sent and waiting for its acknowledgment when the
                    // board stopped: what would have matched that
                    // acknowledgment was in RAM, so none can come now. It
                    // was not acknowledged - the honest word is no ack.
                    Delivery::Sent | Delivery::Confirming => R2H_UNCONFIRMED,
                    delivery => delivery_state(delivery),
                };
            }
            CText::new(&summary.name)
        }
    };
    stored.sender = sender.as_ptr();
    unsafe { r2h_restore(&stored) };
    true
}

/// UTF-8 text, cut at a character to fit, and terminated.
pub(crate) struct CText<const N: usize>([u8; N]);

impl<const N: usize> CText<N> {
    pub(crate) fn new(text: &str) -> Self {
        let mut out = [0u8; N];
        let mut end = text.len().min(N - 1);
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        out[..end].copy_from_slice(&text.as_bytes()[..end]);
        Self(out)
    }

    pub(crate) fn as_ptr(&self) -> *const c_char {
        self.0.as_ptr().cast()
    }
}
