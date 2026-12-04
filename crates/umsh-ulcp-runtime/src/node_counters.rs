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
//!
//! # Recovery
//!
//! A mount that cannot read the newest record falls back to an older one
//! ([`CounterRecovery`]). Its TX boundaries are behind what the lost
//! records reserved, and frames went on the air below those, so resuming
//! from them would reuse frame counters. The lost boundaries are bounded,
//! though: the loaded record still holds its slot, so at most
//! `JOURNAL_SLOTS - 1` records were committed after it, and each moved a
//! TX boundary at most [`umsh_hal::TX_COUNTER_BLOCK`] past the one before.
//! A recovered mount moves every TX boundary [`RECOVERY_TX_ADVANCE`]
//! further on, past anything a lost record could have reserved.
//!
//! RX boundaries cannot be bounded that way—a peer's counters may jump
//! by any amount between two records—so they stay as old as the record
//! loaded, and a frame accepted after it would be accepted once more.
//! Instead the boot hands [`CounterRecovery::rx_in_doubt`] to the MAC,
//! which then takes nothing from a peer until a counter
//! resynchronization has set its baseline. That lasts for the boot only:
//! a record written since carries the old boundaries as its own, and a
//! restart before a peer resynchronizes trusts them again. When no
//! record can be read at all, nothing bounds the TX counter either: the
//! MAC starts from its random initial counter, as on a first boot, and
//! [`recovery`] reports [`CounterRecovery::Lost`] rather than
//! [`CounterRecovery::Fresh`].

use embassy_sync::blocking_mutex::raw::RawMutex;
use embassy_sync::mutex::Mutex;

use crate::counter_map::{CounterMap, ENCODED_MAX};
use crate::journal::{BootPayload, JournalFlash, ProtoStore, SharedFlash};
use crate::log::debug_log;
use umsh_journal_store::{proto, record::PAGE_SIZE};

/// What the counter journal yielded when it was mounted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CounterRecovery {
    /// Nothing was ever saved, or the journal was cleared.
    Fresh,
    /// The newest record, read as written.
    Loaded,
    /// An older record, after a newer one was lost. Its TX boundaries were
    /// moved [`RECOVERY_TX_ADVANCE`] on; its RX boundaries are as it holds
    /// them, and may be behind frames already taken
    /// ([`CounterRecovery::rx_in_doubt`]).
    Recovered,
    /// Records were saved, but none can be read. Every boundary starts as
    /// if nothing had been saved.
    Lost,
}

impl CounterRecovery {
    /// Whether the RX boundaries this mount restored may be behind frames
    /// accepted before the restart: a newer record, or every record, was
    /// lost. The MAC then distrusts each peer's baseline until a counter
    /// resynchronization sets it (`Mac::doubt_stored_rx_counters`), so a
    /// replay of one of those frames is not taken again.
    pub fn rx_in_doubt(self) -> bool {
        matches!(self, Self::Recovered | Self::Lost)
    }
}

/// Records the counter journal holds at once: two pages of slots.
const JOURNAL_SLOTS: u32 = 2 * PAGE_SIZE / proto::SLOT_SIZE as u32;

/// How far a recovered mount moves each TX boundary: past every boundary
/// the records committed after the loaded one could hold.
pub const RECOVERY_TX_ADVANCE: u32 = (JOURNAL_SLOTS - 1) * umsh_hal::TX_COUNTER_BLOCK;
// A restart's first frame must stay inside every peer's forward window:
// the advance, plus the block the restart reserves, plus the block a
// restart can already skip. Checked wherever the replay window is in the
// build, which every device's is.
#[cfg(feature = "driver")]
const _: () = assert!(
    RECOVERY_TX_ADVANCE + 2 * umsh_hal::TX_COUNTER_BLOCK
        < umsh_crypto::replay::REPLAY_FORWARD_WINDOW
);

/// RAM image + journal handle behind [`NodeCounterStore`].
///
/// Lives in a board's `StaticCell` rather than a plain static because
/// the journal handle carries the board's flash reference, which is
/// deliberately only ever shared through the cell pattern.
pub struct NodeCounters<MF: RawMutex + 'static, F: JournalFlash + 'static> {
    map: CounterMap,
    dirty: bool,
    recovery: CounterRecovery,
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
            recovery: CounterRecovery::Fresh,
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
    // A damaged or unreadable slot may have held a newer record than the
    // one the mount returned.
    let damaged = journal.found_damage();
    let (mut map, recovery) = match payload {
        Some(payload) => newest_readable(&mut journal, payload, damaged).await,
        None if damaged => (CounterMap::new(), CounterRecovery::Lost),
        None => (CounterMap::new(), CounterRecovery::Fresh),
    };
    // RAM only, as every load is: the MAC resumes at the moved boundary
    // and reserves past it before its first frame goes on the air. Until
    // then the next mount moves the same record by the same amount.
    if recovery == CounterRecovery::Recovered {
        map.advance_tx(RECOVERY_TX_ADVANCE);
    }
    debug_log(format_args!(
        "counter journal: {} entries, {:?}",
        map.len(),
        recovery
    ));
    let mut counters = counters.lock().await;
    counters.map = map;
    counters.recovery = recovery;
    counters.journal = Some(journal);
}

/// What the counter journal yielded when it was mounted.
pub async fn recovery<MC: RawMutex + 'static, MF: RawMutex + 'static, F: JournalFlash + 'static>(
    counters: &'static NodeCountersMutex<MC, MF, F>,
) -> CounterRecovery {
    counters.lock().await.recovery
}

/// The map in the newest record this build can read, starting from the
/// mounted `payload`, and whether a newer record was lost on the way:
/// one passed over here, or a damaged slot the mount found.
///
/// The next flush supersedes whatever the mount found, so a record left
/// unread here is lost for good. An older record holds boundaries that
/// are behind but real; an empty map holds none, and every peer's
/// replays would pass as first contact. The walk is bounded by the
/// journal's few slots, and a clear ends it.
async fn newest_readable<MF: RawMutex + 'static, F: JournalFlash + 'static>(
    journal: &mut ProtoStore<MF, F>,
    mut payload: BootPayload,
    damaged: bool,
) -> (CounterMap, CounterRecovery) {
    let mut lost_newer = damaged;
    loop {
        // An empty payload is a record that could not be read back: a
        // map's encoding always has its format octet.
        if !payload.is_empty()
            && let Some(map) = CounterMap::decode(&payload)
        {
            let recovery = if lost_newer {
                CounterRecovery::Recovered
            } else {
                CounterRecovery::Loaded
            };
            return (map, recovery);
        }
        lost_newer = true;
        debug_log(format_args!(
            "counter journal: record of {} octets REJECTED, walking back",
            payload.len()
        ));
        let _ = payload.resize(ProtoStore::<MF, F>::MAX_PAYLOAD, 0);
        let Some(len) = journal.older_snapshot(&mut payload).await else {
            debug_log(format_args!("counter journal: no older record"));
            return (CounterMap::new(), CounterRecovery::Lost);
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

    /// Commit `payload` as the journal's newest record.
    fn persist(flash: &'static Shared, payload: &[u8]) {
        let (mut journal, _) = run(ProtoStore::mount(flash, 0));
        run(journal.persist(payload)).unwrap();
    }

    fn mounted_with(flash: &'static Shared) -> (Store, CounterRecovery) {
        let counters = Box::leak(Box::new(Mutex::new(NodeCounters::new())));
        run(mount(counters, flash, 0));
        (NodeCounterStore::new(counters), run(recovery(counters)))
    }

    fn peer_rx() -> Vec<u8> {
        [b"mac.rx:".as_slice(), &[0x55; 32]].concat()
    }

    /// Commit one record per TX boundary in `boundaries`, oldest first, each
    /// with the peer's RX boundary at 1000.
    fn with_boundaries(boundaries: &[u32]) -> &'static Shared {
        let flash = erased();
        for &boundary in boundaries {
            let store = mounted(flash);
            run(store.store(&IDENTITY, boundary)).unwrap();
            run(store.store(&peer_rx(), 1000)).unwrap();
            run(store.flush()).unwrap();
        }
        flash
    }

    /// Damage the record in slot `index` after its commit: one body octet
    /// flipped, the commit word left as written.
    fn damage(flash: &'static Shared, index: u32) {
        let at = (proto_slot(index) + 40) as usize;
        flash.try_lock().unwrap().bytes[at] ^= 0x5A;
    }

    #[test]
    fn only_a_lost_record_puts_rx_in_doubt() {
        assert!(!CounterRecovery::Fresh.rx_in_doubt());
        assert!(!CounterRecovery::Loaded.rx_in_doubt());
        assert!(CounterRecovery::Recovered.rx_in_doubt());
        assert!(CounterRecovery::Lost.rx_in_doubt());
    }

    #[test]
    fn a_first_boot_is_fresh() {
        let (store, recovery) = mounted_with(erased());
        assert_eq!(recovery, CounterRecovery::Fresh);
        assert_eq!(run(store.load(&IDENTITY)), Ok(0));
    }

    #[test]
    fn a_readable_newest_record_loads_as_written() {
        let (store, recovery) = mounted_with(with_boundaries(&[256, 384]));
        assert_eq!(recovery, CounterRecovery::Loaded);
        assert_eq!(run(store.load(&IDENTITY)), Ok(384));
        assert_eq!(run(store.load(&peer_rx())), Ok(1000));
    }

    /// A write cut short never set its commit word: the record before it is
    /// still the newest, and nothing was lost.
    #[test]
    fn an_interrupted_write_leaves_the_record_before_it() {
        let flash = with_boundaries(&[256]);
        let mut map = CounterMap::new();
        map.set(&IDENTITY, 384).unwrap();
        let mut payload = [0u8; ENCODED_MAX];
        let len = map.encode(&mut payload).unwrap();
        let record = proto::encode_record(2, proto::RecordRef::Snapshot(&payload[..len]));
        run(flash
            .try_lock()
            .unwrap()
            .write_record(proto_slot(1), &record[..proto::COMMIT_OFFSET]))
        .unwrap();
        let (store, recovery) = mounted_with(flash);
        assert_eq!(recovery, CounterRecovery::Loaded);
        assert_eq!(run(store.load(&IDENTITY)), Ok(256));
    }

    /// The newest record was damaged after its commit: the one before it
    /// loads, its TX boundary moved past whatever the lost one reserved,
    /// its RX boundary as it was.
    #[test]
    fn a_damaged_newest_record_resumes_past_what_it_reserved() {
        let flash = with_boundaries(&[256, 384]);
        damage(flash, 1);
        let (store, recovery) = mounted_with(flash);
        assert_eq!(recovery, CounterRecovery::Recovered);
        let resumed = run(store.load(&IDENTITY)).unwrap();
        assert_eq!(resumed, 256 + RECOVERY_TX_ADVANCE);
        assert!(resumed >= 384);
        assert_eq!(run(store.load(&peer_rx())), Ok(1000));
    }

    /// Records past the loaded one fill every other slot, each a block
    /// ahead of the one before, as far as the MAC reserves: the advance
    /// still reaches the newest of them.
    #[test]
    fn the_advance_covers_every_record_the_journal_can_hold() {
        let block = umsh_hal::TX_COUNTER_BLOCK;
        let boundaries: Vec<u32> = (0..JOURNAL_SLOTS).map(|n| 256 + n * block).collect();
        let flash = with_boundaries(&boundaries);
        for index in 1..JOURNAL_SLOTS {
            damage(flash, index);
        }
        let (store, recovery) = mounted_with(flash);
        assert_eq!(recovery, CounterRecovery::Recovered);
        assert!(run(store.load(&IDENTITY)).unwrap() >= *boundaries.last().unwrap());
    }

    #[test]
    fn a_record_this_build_cannot_read_falls_back_past_it() {
        let flash = with_boundaries(&[256]);
        persist(flash, b"\xFFa record of no format this build reads");
        let (store, recovery) = mounted_with(flash);
        assert_eq!(recovery, CounterRecovery::Recovered);
        assert_eq!(run(store.load(&IDENTITY)), Ok(256 + RECOVERY_TX_ADVANCE));
    }

    #[test]
    fn a_record_that_cannot_be_read_back_falls_back_past_it() {
        let flash = with_boundaries(&[256]);
        persist(flash, &[0]);
        // The mount's scan finds the newest record; reading it back fails.
        flash.try_lock().unwrap().failing_read = Some((proto_slot(1), 1));
        let (store, recovery) = mounted_with(flash);
        assert_eq!(recovery, CounterRecovery::Recovered);
        assert_eq!(run(store.load(&IDENTITY)), Ok(256 + RECOVERY_TX_ADVANCE));
    }

    /// A slot the scan cannot read at all may have been the newest.
    #[test]
    fn a_slot_the_scan_cannot_read_counts_as_lost() {
        let flash = with_boundaries(&[256, 384]);
        flash.try_lock().unwrap().failing_read = Some((proto_slot(1), 0));
        let (store, recovery) = mounted_with(flash);
        assert_eq!(recovery, CounterRecovery::Recovered);
        assert_eq!(run(store.load(&IDENTITY)), Ok(256 + RECOVERY_TX_ADVANCE));
    }

    /// Saved state with no record left to read is not a first boot.
    #[test]
    fn no_readable_record_is_lost_not_fresh() {
        let flash = with_boundaries(&[256]);
        damage(flash, 0);
        let (store, recovery) = mounted_with(flash);
        assert_eq!(recovery, CounterRecovery::Lost);
        assert_eq!(run(store.load(&IDENTITY)), Ok(0));
    }

    #[test]
    fn a_fallback_stops_at_a_clear() {
        let flash = with_boundaries(&[256]);
        let (mut journal, _) = run(ProtoStore::mount(flash, 0));
        run(journal.clear()).unwrap();
        persist(flash, b"\xFFa record of no format this build reads");
        let (store, recovery) = mounted_with(flash);
        assert_eq!(recovery, CounterRecovery::Lost);
        assert_eq!(run(store.load(&IDENTITY)), Ok(0));
    }

    /// A recovered mount writes nothing until something is stored, and
    /// mounting again moves the same record by the same amount.
    #[test]
    fn a_recovered_mount_is_read_only_and_repeatable() {
        let flash = with_boundaries(&[256, 384]);
        damage(flash, 1);
        let before = flash.try_lock().unwrap().bytes.clone();
        let (first, _) = mounted_with(flash);
        run(first.flush()).unwrap();
        assert_eq!(flash.try_lock().unwrap().bytes, before);
        let (second, recovery) = mounted_with(flash);
        assert_eq!(recovery, CounterRecovery::Recovered);
        assert_eq!(run(first.load(&IDENTITY)), run(second.load(&IDENTITY)));
    }

    /// Across restarts, recovered or not, the boundary a node resumes from
    /// never goes back, and the one it commits next is what the following
    /// restart resumes from.
    #[test]
    fn the_tx_boundary_never_goes_back_across_restarts() {
        let flash = with_boundaries(&[256, 384]);
        damage(flash, 1);
        let mut last = 384;
        for _ in 0..6 {
            let (store, _) = mounted_with(flash);
            let resumed = run(store.load(&IDENTITY)).unwrap();
            assert!(resumed >= last, "resumed at {resumed}, below {last}");
            let next = resumed + umsh_hal::TX_COUNTER_BLOCK;
            run(store.store(&IDENTITY, next)).unwrap();
            run(store.flush()).unwrap();
            last = next;
        }
        let (store, recovery) = mounted_with(flash);
        assert!(run(store.load(&IDENTITY)).unwrap() >= last);
        assert_ne!(recovery, CounterRecovery::Lost);
    }

    fn proto_slot(index: u32) -> u32 {
        index * umsh_journal_store::proto::SLOT_SIZE as u32
    }
}
