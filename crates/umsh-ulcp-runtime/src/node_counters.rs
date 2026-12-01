//! The device node's persisted frame counters.
//!
//! A RAM image of the [`counter_map`](crate::counter_map) plus the
//! journal handle behind it. `store` upserts the map; a dirty `flush`
//! writes the whole map as one record in the counter journal.
//!
//! This is what stops a power cycle from reusing MAC frame-counter
//! space: the device identity's TX reservation boundary and each peer's
//! RX replay boundary both survive here. The MAC batches its calls (one
//! flush per persistence pass that has anything due), so each flush
//! costs one journal record write.

use embassy_sync::blocking_mutex::raw::RawMutex;
use embassy_sync::mutex::Mutex;

use crate::counter_map::{CounterMap, ENCODED_MAX};
use crate::journal::{BootPayload, JournalFlash, ProtoStore, SharedFlash};
use crate::log::debug_log;

/// RAM image + journal handle behind [`NodeCounterStore`].
///
/// Lives in a board's `StaticCell` rather than a plain static because
/// the journal handle carries the board's flash reference, which is
/// deliberately only ever shared through the cell pattern.
pub struct NodeCounters<MF: RawMutex + 'static, F: JournalFlash + 'static> {
    map: CounterMap,
    dirty: bool,
    /// Mounted counter journal; `None` between [`NodeCounters::new`] and
    /// [`mount`], where flushes stay RAM-only.
    journal: Option<ProtoStore<MF, F>>,
}

impl<MF: RawMutex + 'static, F: JournalFlash + 'static> NodeCounters<MF, F> {
    /// The still-journal-less counter state. Call once, early in boot;
    /// the board attaches the journal with [`mount`] before the device
    /// node comes up.
    pub const fn new() -> Self {
        Self {
            map: CounterMap::new(),
            dirty: false,
            journal: None,
        }
    }
}

impl<MF: RawMutex + 'static, F: JournalFlash + 'static> Default for NodeCounters<MF, F> {
    fn default() -> Self {
        Self::new()
    }
}

/// The mutex a board wraps its [`NodeCounters`] in.
///
/// The counter mutex (`MC`) and the flash mutex (`MF`) are separate
/// parameters because a board can legitimately want different kinds: the
/// ESP32 image guards its uncontended flash with a `NoopRawMutex` while
/// the counter state, reached from the MAC pump, takes a critical
/// section.
pub type NodeCountersMutex<MC, MF, F> = Mutex<MC, NodeCounters<MF, F>>;

/// Mount the counter journal at `page0` and load the persisted map.
pub async fn mount<MC: RawMutex + 'static, MF: RawMutex + 'static, F: JournalFlash + 'static>(
    counters: &'static NodeCountersMutex<MC, MF, F>,
    flash: &'static SharedFlash<MF, F>,
    page0: u32,
) {
    let (mut journal, payload) = ProtoStore::mount(flash, page0).await;
    let map = match payload {
        Some(payload) => newest_readable(&mut journal, payload).await,
        None => CounterMap::new(),
    };
    debug_log(format_args!("counter journal: {} entries", map.len()));
    let mut counters = counters.lock().await;
    counters.map = map;
    counters.journal = Some(journal);
}

/// The map in the newest record this build can read, starting from the
/// mounted `payload`.
///
/// The next flush supersedes whatever the mount found, so a record left
/// unread here is lost for good. An older record holds boundaries that
/// are behind but real; an empty map holds none, and every peer's
/// replays would pass as first contact. The walk is bounded by the
/// journal's few slots, and a clear ends it.
async fn newest_readable<MF: RawMutex + 'static, F: JournalFlash + 'static>(
    journal: &mut ProtoStore<MF, F>,
    mut payload: BootPayload,
) -> CounterMap {
    loop {
        // An empty payload is a record that could not be read back: a
        // map's encoding always has its format octet.
        if !payload.is_empty()
            && let Some(map) = CounterMap::decode(&payload)
        {
            return map;
        }
        debug_log(format_args!(
            "counter journal: record of {} octets REJECTED, walking back",
            payload.len()
        ));
        let _ = payload.resize(ProtoStore::<MF, F>::MAX_PAYLOAD, 0);
        let Some(len) = journal.older_snapshot(&mut payload).await else {
            debug_log(format_args!("counter journal: no older record"));
            return CounterMap::new();
        };
        payload.truncate(len);
    }
}

/// Drop a previous identity's persisted TX boundary (its context is the
/// raw 32-byte public key; per-peer RX boundaries are keyed by the
/// *peer* key and stay meaningful across identity replacement). The next
/// dirty flush persists the pruned map.
pub async fn prune_stale_tx<
    MC: RawMutex + 'static,
    MF: RawMutex + 'static,
    F: JournalFlash + 'static,
>(
    counters: &'static NodeCountersMutex<MC, MF, F>,
    public_key: &[u8; 32],
) {
    let mut counters = counters.lock().await;
    if counters.map.prune_tx_except(public_key) {
        counters.dirty = true;
    }
}

/// Drop all persisted device-node counters (factory clear). The RAM map
/// clears unconditionally; a failed tombstone write self-heals because
/// the map is left dirty and the next flush rewrites the (now empty)
/// state.
pub async fn clear<MC: RawMutex + 'static, MF: RawMutex + 'static, F: JournalFlash + 'static>(
    counters: &'static NodeCountersMutex<MC, MF, F>,
) {
    let mut counters = counters.lock().await;
    counters.map.clear();
    counters.dirty = match counters.journal.as_mut() {
        Some(journal) => journal.clear().await.is_err(),
        None => false,
    };
}

/// The device node's [`umsh_hal::CounterStore`].
pub struct NodeCounterStore<
    MC: RawMutex + 'static,
    MF: RawMutex + 'static,
    F: JournalFlash + 'static,
> {
    counters: &'static NodeCountersMutex<MC, MF, F>,
}

impl<MC: RawMutex + 'static, MF: RawMutex + 'static, F: JournalFlash + 'static>
    NodeCounterStore<MC, MF, F>
{
    pub fn new(counters: &'static NodeCountersMutex<MC, MF, F>) -> Self {
        Self { counters }
    }
}

impl<MC: RawMutex + 'static, MF: RawMutex + 'static, F: JournalFlash + 'static>
    umsh_hal::CounterStore for NodeCounterStore<MC, MF, F>
{
    type Error = ();

    async fn load(&self, context: &[u8]) -> Result<u32, Self::Error> {
        // Missing entries read as 0, the MAC's "no boundary persisted
        // yet" sentinel. A read counts as a use: the MAC reads a peer's
        // boundary as it registers the peer, which keeps the peers it holds
        // from being the ones a full map drops.
        Ok(self.counters.lock().await.map.recall(context).unwrap_or(0))
    }

    async fn store(&self, context: &[u8], value: u32) -> Result<(), Self::Error> {
        let mut counters = self.counters.lock().await;
        let changed = counters.map.set(context, value).map_err(|_| ())?;
        counters.dirty |= changed;
        Ok(())
    }

    async fn retain(&self, context: &[u8]) -> Result<(), Self::Error> {
        // A use like any other: the map makes room by dropping the least
        // recently used RX boundary, so a retained one is the last to go.
        // The order is not a change worth a flush of its own; it rides
        // along with the next write.
        let _ = self.counters.lock().await.map.recall(context);
        Ok(())
    }

    async fn flush(&self) -> Result<(), Self::Error> {
        let mut counters = self.counters.lock().await;
        if !counters.dirty {
            return Ok(());
        }
        let mut payload = [0u8; ENCODED_MAX];
        let len = counters.map.encode(&mut payload).ok_or(())?;
        // No journal mounted (a board built without persistence, or before
        // the boot-time mount): RAM only. Report success so the MAC marks the
        // boundary instead of re-flushing every cycle.
        if let Some(journal) = counters.journal.as_mut() {
            journal.persist(&payload[..len]).await?;
        }
        counters.dirty = false;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use embassy_sync::blocking_mutex::raw::NoopRawMutex;
    use std::{boxed::Box, vec, vec::Vec};
    use umsh_hal::CounterStore;
    use umsh_journal_store::record::{PAGE_SIZE, PageEraser, RecordReader, RecordWriter};

    struct Flash {
        bytes: Vec<u8>,
        /// A read of this address fails once, after this many succeed.
        failing_read: Option<(u32, usize)>,
    }
    impl RecordReader for Flash {
        type Error = ();
        fn read_record(&mut self, address: u32, out: &mut [u8]) -> Result<(), ()> {
            if let Some((at, reads)) = self.failing_read.as_mut()
                && *at == address
            {
                if *reads == 0 {
                    self.failing_read = None;
                    return Err(());
                }
                *reads -= 1;
            }
            out.copy_from_slice(&self.bytes[address as usize..address as usize + out.len()]);
            Ok(())
        }
    }
    impl RecordWriter for Flash {
        type Error = ();
        async fn write_record(&mut self, address: u32, bytes: &[u8]) -> Result<(), ()> {
            for (i, byte) in bytes.iter().enumerate() {
                self.bytes[address as usize + i] &= byte;
            }
            Ok(())
        }
    }
    impl PageEraser for Flash {
        type Error = ();
        async fn erase_page(&mut self, start: u32, end: u32) -> Result<(), ()> {
            self.bytes[start as usize..end as usize].fill(255);
            Ok(())
        }
    }
    fn run<T>(future: impl core::future::Future<Output = T>) -> T {
        let mut future = core::pin::pin!(future);
        let mut cx = core::task::Context::from_waker(core::task::Waker::noop());
        match future.as_mut().poll(&mut cx) {
            core::task::Poll::Ready(value) => value,
            _ => panic!("mock flash must not suspend"),
        }
    }

    type Shared = SharedFlash<NoopRawMutex, Flash>;
    type Store = NodeCounterStore<NoopRawMutex, NoopRawMutex, Flash>;

    const IDENTITY: [u8; 32] = [0xAA; 32];

    fn erased() -> &'static Shared {
        Box::leak(Box::new(Mutex::new(Flash {
            bytes: vec![255; 2 * PAGE_SIZE as usize],
            failing_read: None,
        })))
    }

    fn mounted(flash: &'static Shared) -> Store {
        let counters = Box::leak(Box::new(Mutex::new(NodeCounters::new())));
        run(mount(counters, flash, 0));
        NodeCounterStore::new(counters)
    }

    /// A journal whose newest record holds the identity's TX boundary at 256.
    fn with_a_boundary() -> &'static Shared {
        let flash = erased();
        let store = mounted(flash);
        run(store.store(&IDENTITY, 256)).unwrap();
        run(store.flush()).unwrap();
        flash
    }

    /// Commit `payload` as the journal's newest record.
    fn persist(flash: &'static Shared, payload: &[u8]) {
        let (mut journal, _) = run(ProtoStore::mount(flash, 0));
        run(journal.persist(payload)).unwrap();
    }

    #[test]
    fn a_record_this_build_cannot_read_falls_back_to_the_one_before_it() {
        let flash = with_a_boundary();
        persist(flash, b"\xFFa record of no format this build reads");
        assert_eq!(run(mounted(flash).load(&IDENTITY)), Ok(256));
    }

    #[test]
    fn a_record_that_cannot_be_read_back_falls_back_to_the_one_before_it() {
        let flash = with_a_boundary();
        persist(flash, &[0]);
        // The mount's scan finds the newest record; reading it back fails.
        flash.try_lock().unwrap().failing_read = Some((proto_slot(1), 1));
        assert_eq!(run(mounted(flash).load(&IDENTITY)), Ok(256));
    }

    #[test]
    fn a_fallback_stops_at_a_clear() {
        let flash = with_a_boundary();
        let (mut journal, _) = run(ProtoStore::mount(flash, 0));
        run(journal.clear()).unwrap();
        persist(flash, b"\xFFa record of no format this build reads");
        assert_eq!(run(mounted(flash).load(&IDENTITY)), Ok(0));
    }

    fn proto_slot(index: u32) -> u32 {
        index * umsh_journal_store::proto::SLOT_SIZE as u32
    }
}
