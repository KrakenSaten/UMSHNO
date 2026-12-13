//! The `otadata` partition of RIFT's dual-mesh T-Deck, as ESP-IDF's
//! bootloader reads it, and how this engine writes it without ever
//! touching the record the bootloader follows.
//!
//! `otadata` is two flash sectors, each starting with one 32-byte record:
//! a sequence number, 20 bytes of label, an image state and a CRC-32 of the
//! sequence number. The bootloader follows the valid record with the highest
//! sequence number whose state is neither invalid nor aborted, and boots
//! app slot `(seq - 1) % slots`; with no such record it boots the first app
//! slot. A record is valid when its sequence number is not erased and its
//! CRC matches; one that is neither erased nor valid is what an interrupted
//! erase or write leaves, and the bootloader ignores it.
//!
//! The pinned `esp-bootloader-esp-idf` refuses to work at all once either
//! sector holds such a record, and rewrites records in place. Here:
//! - each sector is [`Record::Erased`], [`Record::Invalid`] or
//!   [`Record::Valid`];
//! - a new record (a new boot choice, or the running image confirmed) is
//!   always one write of a complete record into the sector that does not
//!   hold the bootloader's choice, with a sequence number above every valid
//!   one. The choice in force is never erased or rewritten, so an
//!   interrupted write leaves it as it was, and a damaged sector is simply
//!   the one the next write replaces.

/// Bytes from one record to the next: one flash sector.
pub const SECTOR: u32 = 0x1000;
/// Bytes in a record.
pub const RECORD: usize = 32;

/// `esp_ota_img_states_t`.
pub mod state {
    pub const NEW: u32 = 0;
    pub const PENDING_VERIFY: u32 = 1;
    pub const VALID: u32 = 2;
    pub const INVALID: u32 = 3;
    pub const ABORTED: u32 = 4;
    pub const UNDEFINED: u32 = 0xFFFF_FFFF;
}

const SEQ_ERASED: u32 = 0xFFFF_FFFF;
const STATE_AT: usize = 24;
const CRC_AT: usize = 28;

/// What one sector's record is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Record {
    /// All 32 bytes erased: never written, or erased and not yet written.
    Erased,
    /// Neither erased nor valid: a torn erase or write. Ignored by the
    /// bootloader.
    Invalid,
    /// A sequence number with a matching CRC, and the image state written
    /// with it.
    Valid { seq: u32, state: u32 },
}

impl Record {
    pub fn read(raw: &[u8; RECORD]) -> Self {
        if raw.iter().all(|&b| b == 0xFF) {
            return Self::Erased;
        }
        let seq = word(raw, 0);
        if seq == SEQ_ERASED || word(raw, CRC_AT) != crc(seq) {
            return Self::Invalid;
        }
        Self::Valid {
            seq,
            state: word(raw, STATE_AT),
        }
    }

    /// Whether the bootloader would follow it, were its sequence the highest.
    fn bootable(self) -> bool {
        matches!(self, Self::Valid { state, .. }
            if state != state::INVALID && state != state::ABORTED)
    }

    fn seq(self) -> Option<u32> {
        match self {
            Self::Valid { seq, .. } => Some(seq),
            _ => None,
        }
    }
}

fn word(raw: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([raw[at], raw[at + 1], raw[at + 2], raw[at + 3]])
}

/// The record's CRC: ESP-IDF's `crc32_le(UINT32_MAX, &seq, 4)`.
pub fn crc(seq: u32) -> u32 {
    let mut crc = 0u32;
    for byte in seq.to_le_bytes() {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            crc = (crc >> 1) ^ (0xEDB8_8320 & (crc & 1).wrapping_neg());
        }
    }
    !crc
}

/// A complete record: `seq`, an erased label, `state`, the CRC.
pub fn encode(seq: u32, state: u32) -> [u8; RECORD] {
    let mut raw = [0xFF; RECORD];
    raw[0..4].copy_from_slice(&seq.to_le_bytes());
    raw[STATE_AT..STATE_AT + 4].copy_from_slice(&state.to_le_bytes());
    raw[CRC_AT..CRC_AT + 4].copy_from_slice(&crc(seq).to_le_bytes());
    raw
}

/// The app slot a sequence number chooses.
pub fn slot_of(seq: u32, slots: u32) -> u32 {
    (seq - 1) % slots
}

/// The sector whose record the bootloader follows, if any: the bootable
/// valid record with the highest sequence number, the first sector on a tie.
pub fn choice(records: &[Record; 2]) -> Option<usize> {
    match (records[0].bootable(), records[1].bootable()) {
        (true, true) => Some(if records[0].seq() >= records[1].seq() {
            0
        } else {
            1
        }),
        (true, false) => Some(0),
        (false, true) => Some(1),
        (false, false) => None,
    }
}

/// The app slot the bootloader boots: the choice's, or the first.
pub fn booted_slot(records: &[Record; 2], slots: u32) -> u32 {
    match choice(records) {
        Some(sector) => records[sector].seq().map_or(0, |seq| slot_of(seq, slots)),
        None => 0,
    }
}

/// One record to write: `record` into `sector`, over what is there now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Write {
    pub sector: usize,
    pub record: [u8; RECORD],
    /// What the write replaces, to say when it repairs a damaged sector.
    pub replaces: Record,
    pub seq: u32,
    pub state: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// No sequence number is left above the highest valid one.
    Exhausted,
    /// `slot` is not below `slots`, or there are no slots.
    NoSuchSlot,
}

/// The write that makes the bootloader boot `slot` with `state`: a record
/// numbered above every valid one, choosing `slot`, in the sector not holding
/// the current choice. With no choice, an erased or damaged sector is used
/// before a valid one, and the lower of two valid ones.
pub fn choose(records: &[Record; 2], slot: u32, slots: u32, state: u32) -> Result<Write, Error> {
    if slots == 0 || slot >= slots {
        return Err(Error::NoSuchSlot);
    }
    let highest = records.iter().filter_map(|r| r.seq()).max();
    // The smallest sequence above `highest` that chooses `slot`.
    let seq = match highest {
        None => slot + 1,
        Some(highest) => {
            let base = highest - (highest - 1) % slots; // chooses slot 0, <= highest
            let mut seq = base.checked_add(slot).ok_or(Error::Exhausted)?;
            if seq <= highest {
                seq = seq.checked_add(slots).ok_or(Error::Exhausted)?;
            }
            seq
        }
    };
    if seq == SEQ_ERASED {
        return Err(Error::Exhausted);
    }
    let sector = match choice(records) {
        Some(chosen) => 1 - chosen,
        None => match (records[0], records[1]) {
            (Record::Valid { .. }, Record::Erased | Record::Invalid) => 1,
            (Record::Valid { seq: a, .. }, Record::Valid { seq: b, .. }) if b < a => 1,
            _ => 0,
        },
    };
    Ok(Write {
        sector,
        record: encode(seq, state),
        replaces: records[sector],
        seq,
        state,
    })
}

/// What confirming the running image comes to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Confirm {
    /// The bootloader's choice is not the running slot: not this image's
    /// to confirm (it was started some other way), and nothing is written.
    NotChosen,
    /// Already confirmed, or never subject to a rollback.
    Done,
    /// The choice is new or pending verification: this write confirms it,
    /// as a new record choosing the same slot, marked valid.
    Write(Write),
}

/// Confirming `running`: see [`Confirm`].
pub fn confirm(records: &[Record; 2], running: u32, slots: u32) -> Result<Confirm, Error> {
    let Some(sector) = choice(records) else {
        return Ok(Confirm::NotChosen);
    };
    let Record::Valid { seq, state } = records[sector] else {
        return Ok(Confirm::NotChosen);
    };
    if slots == 0 || slot_of(seq, slots) != running {
        return Ok(Confirm::NotChosen);
    }
    if state != state::NEW && state != state::PENDING_VERIFY {
        return Ok(Confirm::Done);
    }
    choose(records, running, slots, state::VALID).map(Confirm::Write)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn valid(seq: u32, state: u32) -> Record {
        Record::Valid { seq, state }
    }
    fn torn() -> [u8; RECORD] {
        // An erase that finished and a write that did not: the sequence
        // number is there, the CRC is not.
        let mut raw = [0xFF; RECORD];
        raw[0..4].copy_from_slice(&5u32.to_le_bytes());
        raw
    }

    #[test]
    fn crc_matches_records_the_device_wrote() {
        // Read back from the T-Deck's otadata (ESP-IDF 4.4.7's own writes).
        for (seq, want) in [
            (1, 0x4743_989a),
            (2, 0x55f6_3774),
            (7, 0x6228_c746),
            (8, 0x3a4b_d710),
            (9, 0x82f7_b075),
        ] {
            assert_eq!(crc(seq), want, "seq {seq}");
        }
    }

    #[test]
    fn records_are_erased_invalid_or_valid() {
        assert_eq!(Record::read(&[0xFF; RECORD]), Record::Erased);
        assert_eq!(
            Record::read(&encode(3, state::VALID)),
            valid(3, state::VALID)
        );
        assert_eq!(Record::read(&torn()), Record::Invalid);
        // A state written without its sequence number.
        let mut raw = [0xFF; RECORD];
        raw[STATE_AT..STATE_AT + 4].copy_from_slice(&state::VALID.to_le_bytes());
        assert_eq!(Record::read(&raw), Record::Invalid);
        // One bit off the CRC.
        let mut raw = encode(4, state::NEW);
        raw[CRC_AT] ^= 1;
        assert_eq!(Record::read(&raw), Record::Invalid);
        // A record whose label is not erased is still valid: the
        // bootloader reads only the sequence and its CRC.
        let mut raw = encode(6, state::VALID);
        raw[4] = 0;
        assert_eq!(Record::read(&raw), valid(6, state::VALID));
    }

    #[test]
    fn the_choice_is_the_bootloaders() {
        let e = Record::Erased;
        let x = Record::Invalid;
        assert_eq!(choice(&[e, e]), None);
        assert_eq!(booted_slot(&[e, e], 2), 0);
        assert_eq!(choice(&[valid(1, state::VALID), e]), Some(0));
        assert_eq!(
            choice(&[valid(1, state::VALID), valid(2, state::NEW)]),
            Some(1)
        );
        assert_eq!(
            booted_slot(&[valid(3, state::VALID), valid(2, state::VALID)], 2),
            0
        );
        // A torn sector leaves the other's choice in force.
        assert_eq!(choice(&[x, valid(2, state::VALID)]), Some(1));
        assert_eq!(choice(&[valid(3, state::VALID), x]), Some(0));
        // An aborted start is passed over, as the bootloader's rollback does.
        assert_eq!(
            choice(&[valid(7, state::VALID), valid(8, state::ABORTED)]),
            Some(0)
        );
        assert_eq!(choice(&[x, valid(8, state::INVALID)]), None);
    }

    #[test]
    fn a_switch_never_writes_over_the_choice_in_force() {
        // UMSHNO confirmed in sector 1, MeshCore's old record in sector 0.
        let records = [valid(1, state::VALID), valid(2, state::VALID)];
        let w = choose(&records, 0, 2, state::NEW).unwrap();
        assert_eq!((w.sector, w.seq, w.state), (0, 3, state::NEW));
        assert_eq!(Record::read(&w.record), valid(3, state::NEW));
        // Written, the bootloader follows it to slot 0.
        let after = [Record::read(&w.record), records[1]];
        assert_eq!(booted_slot(&after, 2), 0);
    }

    #[test]
    fn a_damaged_sector_is_the_one_replaced() {
        for damaged in [Record::Invalid, Record::Erased] {
            // The choice in sector 1, a torn or empty sector 0.
            let records = [damaged, valid(4, state::VALID)];
            let w = choose(&records, 0, 2, state::NEW).unwrap();
            assert_eq!((w.sector, w.seq, w.replaces), (0, 5, damaged));
            // And the other way round.
            let records = [valid(4, state::VALID), damaged];
            let w = choose(&records, 0, 2, state::NEW).unwrap();
            assert_eq!((w.sector, w.seq), (1, 5));
        }
    }

    #[test]
    fn an_interrupted_write_leaves_the_choice_as_it_was() {
        let records = [valid(1, state::VALID), valid(2, state::VALID)];
        let w = choose(&records, 0, 2, state::NEW).unwrap();
        let mut after = records;
        // Torn mid-write, or erased and never written.
        for left in [Record::Invalid, Record::Erased] {
            after[w.sector] = left;
            assert_eq!(choice(&after), Some(1));
            assert_eq!(booted_slot(&after, 2), 1);
            // The next attempt writes the same sector again, nothing else.
            let again = choose(&after, 0, 2, state::NEW).unwrap();
            assert_eq!((again.sector, again.seq), (w.sector, 3));
        }
    }

    #[test]
    fn with_no_choice_a_damaged_or_older_sector_goes_first() {
        let e = Record::Erased;
        let x = Record::Invalid;
        assert_eq!(choose(&[e, e], 0, 2, state::NEW).unwrap().sector, 0);
        assert_eq!(choose(&[e, e], 1, 2, state::NEW).unwrap().seq, 2);
        assert_eq!(choose(&[x, x], 0, 2, state::NEW).unwrap().seq, 1);
        // Only aborted records: neither is followed, the older goes.
        let records = [valid(8, state::ABORTED), valid(6, state::ABORTED)];
        let w = choose(&records, 0, 2, state::NEW).unwrap();
        assert_eq!((w.sector, w.seq), (1, 9));
        let records = [valid(8, state::ABORTED), x];
        assert_eq!(choose(&records, 0, 2, state::NEW).unwrap().sector, 1);
    }

    #[test]
    fn sequences_rise_above_every_valid_record() {
        // An aborted record with the highest number still counts.
        let records = [valid(7, state::VALID), valid(8, state::ABORTED)];
        let w = choose(&records, 1, 2, state::NEW).unwrap();
        assert_eq!((w.sector, w.seq), (1, 10));
        let w = choose(&records, 0, 2, state::NEW).unwrap();
        assert_eq!(w.seq, 9);
        assert_eq!(
            choose(
                &[valid(u32::MAX - 1, state::VALID), Record::Erased],
                1,
                2,
                state::NEW
            ),
            Err(Error::Exhausted)
        );
        assert_eq!(
            choose(&[Record::Erased; 2], 2, 2, state::NEW),
            Err(Error::NoSuchSlot)
        );
    }

    #[test]
    fn confirming_writes_a_new_valid_record_beside_the_pending_one() {
        // MeshCore chose UMSHNO (slot 1) as new; the bootloader marked it
        // pending verification on starting it.
        for pending in [state::NEW, state::PENDING_VERIFY] {
            let records = [valid(1, state::VALID), valid(2, pending)];
            let Confirm::Write(w) = confirm(&records, 1, 2).unwrap() else {
                panic!("not confirmed");
            };
            assert_eq!((w.sector, w.seq, w.state), (0, 4, state::VALID));
            let after = [Record::read(&w.record), records[1]];
            assert_eq!(choice(&after), Some(0));
            assert_eq!(booted_slot(&after, 2), 1);
            // Interrupted, the pending choice stays, for the bootloader's
            // rollback to deal with as before.
            assert_eq!(choice(&[Record::Invalid, records[1]]), Some(1));
        }
    }

    #[test]
    fn confirming_twice_or_another_slot_writes_nothing() {
        let records = [valid(1, state::VALID), valid(4, state::VALID)];
        assert_eq!(confirm(&records, 1, 2), Ok(Confirm::Done));
        assert_eq!(confirm(&records, 0, 2), Ok(Confirm::NotChosen));
        assert_eq!(confirm(&[Record::Erased; 2], 1, 2), Ok(Confirm::NotChosen));
        // Started with no choice for it (the bootloader fell back to it).
        assert_eq!(
            confirm(&[Record::Invalid, valid(3, state::VALID)], 1, 2),
            Ok(Confirm::NotChosen)
        );
        // An undefined state is not subject to a rollback.
        assert_eq!(
            confirm(&[Record::Erased, valid(2, state::UNDEFINED)], 1, 2),
            Ok(Confirm::Done)
        );
    }
}
