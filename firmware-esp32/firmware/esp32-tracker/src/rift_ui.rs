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
use core::sync::atomic::{AtomicBool, AtomicI32, AtomicPtr, AtomicU32, Ordering};

use critical_section::Mutex;
use embassy_futures::select::{Either4, select, select4};
use embassy_time::{Duration, Instant, Timer};
use heapless::Vec;
use umsh_ux_communicator::input::{Arrow, Input, TouchPhase};
use umsh_ux_communicator::model::{
    ChannelChats, ChatId, ChatKind, Direction, MessageId, Node as _, NodeEvent, brightness_level,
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
const PENDING: usize = 16;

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
        hops: u8,
    );
    fn r2h_incoming_direct(key: *const u8, sender: *const c_char, text: *const c_char);
    fn r2h_delivered(ticket: u32, trip_ms: u32);
    fn r2h_notice(text: *const c_char, warn: bool);
}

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
        while let Some(event) = node.next_event() {
            take(node, event);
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

/// Takes one of the node's events to RIFT 2.
fn take(node: &Node, event: NodeEvent) {
    match event {
        NodeEvent::Arrived { chat, message } => arrived(node, chat, message),
        NodeEvent::Settled { chat, message } => settled(node, chat, message),
        NodeEvent::ChatChanged(_) | NodeEvent::ChatRemoved(_) => refresh_channels(node),
        NodeEvent::PeerChanged(_) | NodeEvent::PeerRemoved(_) => node.sort_peers(),
        NodeEvent::Resync => {
            refresh_channels(node);
            node.sort_peers();
        }
        _ => {}
    }
}

fn arrived(node: &Node, chat: ChatId, message: MessageId) {
    let Some(received) = node.message(chat, message) else {
        return;
    };
    if received.direction != Direction::Inbound || received.status.is_some() || received.deleted {
        return;
    }
    let Some(summary) = node.chat(chat) else {
        return;
    };
    let details = node.details(chat, message);
    let hops = details.as_ref().and_then(|details| details.hops);
    if let Some(details) = &details {
        if let Some(rssi) = details.rssi {
            LAST_RSSI_X10.store(i32::from(rssi) * 10, Ordering::Relaxed);
        }
        if let Some(snr) = details.snr {
            LAST_SNR_X10.store(i32::from(snr), Ordering::Relaxed);
        }
    }
    LAST_RX_MS.store(now_ms().max(1), Ordering::Relaxed);
    let text: CText<512> = CText::new(&received.text);
    match summary.kind {
        ChatKind::Channel { .. } => {
            let Some(index) = critical_section::with(|cs| {
                CHANNELS.borrow_ref(cs).iter().position(|&c| c == chat)
            }) else {
                return;
            };
            let sender: CText<32> =
                CText::new(received.sender.as_ref().map_or("", |sender| &sender.name));
            // RIFT counts the repeaters between, UMSH the hops: one is
            // heard directly.
            let path = hops.map_or(0xFF, |hops| hops.saturating_sub(1).min(0x3F));
            unsafe {
                r2h_incoming_channel(index as i32, sender.as_ptr(), text.as_ptr(), path);
            }
        }
        ChatKind::Peer { .. } => {
            let Some(key) = node
                .chat_peer(chat)
                .and_then(|peer| node.peer_detail(peer))
                .and_then(|detail| umsh_core::base58::decode(detail.address.as_bytes()).ok())
            else {
                return;
            };
            let key: [u8; 32] = key;
            let sender: CText<40> = CText::new(&summary.name);
            unsafe { r2h_incoming_direct(key.as_ptr(), sender.as_ptr(), text.as_ptr()) };
        }
    }
}

fn settled(node: &Node, chat: ChatId, message: MessageId) {
    let Some(sent_at) = critical_section::with(|cs| {
        let mut sent = SENT.borrow_ref_mut(cs);
        let index = sent.iter().position(|&(id, _)| id == message)?;
        Some(sent.remove(index).1)
    }) else {
        return;
    };
    if node
        .message(chat, message)
        .is_some_and(|sent| sent.delivery.delivered())
    {
        unsafe { r2h_delivered(ticket(message), now_ms().wrapping_sub(sent_at)) };
    }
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
