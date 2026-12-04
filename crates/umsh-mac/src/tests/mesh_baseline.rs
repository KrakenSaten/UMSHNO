//! A reliability baseline for the mesh: endpoints exchanging acknowledged
//! messages, directly and through repeaters, on the modeled network, with
//! what each exchange cost and what the nodes held while it ran.
//!
//! Every scenario runs on virtual time with fixed seeds, so a run is the
//! same every time. The table in `docs/umshno/mesh-baseline.md` is printed
//! by
//! `cargo test --release -p umsh-mac --lib survey_mesh_baseline -- --ignored --nocapture`.

use super::*;
use crate::test_support::{
    DummyClock, ModeledCarrierSense, ModeledLinkProfile, ModeledNetwork, ModeledRadio,
};

/// How long every frame holds the channel, whatever its length.
const T_FRAME_MS: u32 = 200;
/// Virtual time between two rounds of polling every node.
const STEP_MS: u64 = 10;
/// When the first message is offered.
const START_MS: u64 = 1_000;
/// How long the run may go on after the last message is offered.
const DRAIN_MS: u64 = 180_000;
/// Every node's MAC, sized as a repeater or companion radio's
/// (`umsh_ulcp_runtime::DeviceNodeMac` without the communicator feature):
/// one identity, 24 peers, 8 channels, 4 awaited acknowledgments, 4
/// transmit slots, 255-byte frames, a 32-entry duplicate cache, no held
/// routes, and 8 stranger receive windows.
type NodeMac = Mac<
    crate::test_support::ModeledTestPlatform,
    1,
    24,
    8,
    ACK_CAPACITY,
    TX_CAPACITY,
    255,
    DUP_CAPACITY,
    0,
    8,
>;
const ACK_CAPACITY: usize = 4;
const TX_CAPACITY: usize = 4;
const DUP_CAPACITY: usize = 32;

/// A link of the given strength, losing `drop_per_thousand` of its frames.
fn link(base_rssi: i16, snr_db: i8, drop_per_thousand: u16) -> ModeledLinkProfile {
    ModeledLinkProfile {
        connected: true,
        base_rssi,
        base_snr: Snr::from_decibels(snr_db),
        rssi_jitter_dbm: 2,
        snr_jitter_centibels: 10,
        propagation_delay_ms: 1,
        drop_per_thousand,
    }
}

fn good() -> ModeledLinkProfile {
    link(-85, 6, 0)
}

/// A link whose strength wanders, as across hills or through traffic.
fn variable(drop_per_thousand: u16) -> ModeledLinkProfile {
    ModeledLinkProfile {
        rssi_jitter_dbm: 8,
        snr_jitter_centibels: 40,
        ..link(-105, -3, drop_per_thousand)
    }
}

#[derive(Clone)]
struct Scenario {
    name: &'static str,
    /// Which nodes repeat; the rest are endpoints.
    repeaters: Vec<bool>,
    links: Vec<(usize, usize, ModeledLinkProfile)>,
    /// Endpoints exchanging messages, each sending in turn.
    pairs: Vec<(usize, usize)>,
    /// Messages each endpoint of each pair sends.
    messages: usize,
    /// Between one message being offered and the next, across all pairs.
    interval_ms: u64,
    seed: u64,
    /// How long a transmission is on the air before a channel check sees it.
    blind_ms: u64,
    /// A repeater off the air from `.1` to `.2` (virtual ms), losing what it
    /// held, as in a power cut.
    outage: Option<(usize, u64, u64)>,
}

impl Scenario {
    fn new(name: &'static str, repeaters: &[bool]) -> Self {
        Self {
            name,
            repeaters: repeaters.to_vec(),
            links: Vec::new(),
            pairs: vec![(0, repeaters.len() - 1)],
            messages: 20,
            interval_ms: 15_000,
            seed: 0x4f53_4c4f,
            blind_ms: 0,
            outage: None,
        }
    }

    fn linked(mut self, links: &[(usize, usize)], profile: ModeledLinkProfile) -> Self {
        self.links
            .extend(links.iter().map(|&(left, right)| (left, right, profile)));
        self
    }

    fn sends(&self) -> usize {
        self.pairs.len() * 2 * self.messages
    }

    fn offered_at(&self, send: usize) -> u64 {
        START_MS + send as u64 * self.interval_ms
    }

    /// Who sends message `send`, and to whom: each pair in turn, each
    /// endpoint of a pair in turn.
    fn route_of(&self, send: usize) -> (usize, usize) {
        let (left, right) = self.pairs[(send / 2) % self.pairs.len()];
        if send.is_multiple_of(2) {
            (left, right)
        } else {
            (right, left)
        }
    }
}

/// One offered message and what became of it.
#[derive(Clone, Debug, Default)]
struct Message {
    from: usize,
    to: usize,
    offered_ms: u64,
    /// The MAC would not queue it.
    refused: bool,
    receipt: Option<SendReceipt>,
    /// Times the destination's application was handed it.
    deliveries: u32,
    delivered_ms: Option<u64>,
    acks: u32,
    timeouts: u32,
    abandoned: u32,
    /// Times its sender put it on the air, retries included.
    transmissions: u32,
}

impl Message {
    fn outcomes(&self) -> u32 {
        u32::from(self.acks > 0) + self.timeouts + self.abandoned
    }
}

/// What a scenario's run measured.
#[derive(Clone, Debug, Default)]
struct Measured {
    messages: Vec<Message>,
    /// Frames every node put on the air, acknowledgments and forwards
    /// included.
    frames: u32,
    forward_retries: u32,
    forwards_unconfirmed: u32,
    frames_abandoned: u32,
    dropped: u32,
    collided: u32,
    /// Most entries any one node held at once.
    peak_tx_queue: usize,
    peak_pending_acks: usize,
    peak_dup_cache: usize,
    peak_observations: usize,
    peak_peers: usize,
    /// When some node's duplicate cache first held [`DUP_CAPACITY`]
    /// entries: from then on, each new entry evicts one before its time.
    dup_cache_full_ms: Option<u64>,
    /// Endpoints' cached routes when the run ended.
    routes: usize,
    /// The mesh fell quiet, every queue empty and no acknowledgment awaited,
    /// before the run's time ran out.
    settled: bool,
    ended_ms: u64,
}

impl Measured {
    fn sent(&self) -> usize {
        self.messages.iter().filter(|m| !m.refused).count()
    }

    fn delivered(&self) -> usize {
        self.messages.iter().filter(|m| m.deliveries > 0).count()
    }

    fn acked(&self) -> usize {
        self.messages.iter().filter(|m| m.acks > 0).count()
    }

    fn duplicates(&self) -> u32 {
        self.messages
            .iter()
            .map(|m| m.deliveries.saturating_sub(1))
            .sum()
    }

    /// Acknowledged to the sender, never handed to the recipient.
    fn acked_undelivered(&self) -> usize {
        self.messages
            .iter()
            .filter(|m| m.acks > 0 && m.deliveries == 0)
            .count()
    }

    /// Handed to the recipient, never acknowledged to the sender: what its
    /// user is told failed. By how many times the sender sent it.
    fn delivered_unacked(&self) -> BTreeMap<u32, usize> {
        let mut by_transmissions = BTreeMap::new();
        for message in self
            .messages
            .iter()
            .filter(|m| m.deliveries > 0 && m.acks == 0)
        {
            *by_transmissions.entry(message.transmissions).or_insert(0) += 1;
        }
        by_transmissions
    }

    /// Sent messages without exactly one outcome: acknowledged, timed out,
    /// or abandoned.
    fn unresolved(&self) -> usize {
        self.messages
            .iter()
            .filter(|m| !m.refused && m.outcomes() != 1)
            .count()
    }

    fn latencies(&self) -> Vec<u64> {
        let mut latencies: Vec<u64> = self
            .messages
            .iter()
            .filter_map(|m| m.delivered_ms.map(|at| at - m.offered_ms))
            .collect();
        latencies.sort_unstable();
        latencies
    }

    fn percentile(&self, percent: usize) -> u64 {
        let latencies = self.latencies();
        if latencies.is_empty() {
            return 0;
        }
        latencies[(latencies.len() - 1) * percent / 100]
    }

    /// Delivered of those offered in `[from, to)`, in percent.
    fn delivered_percent_between(&self, from: u64, to: u64) -> Option<u32> {
        let window: Vec<&Message> = self
            .messages
            .iter()
            .filter(|m| (from..to).contains(&m.offered_ms))
            .collect();
        if window.is_empty() {
            return None;
        }
        let delivered = window.iter().filter(|m| m.deliveries > 0).count();
        Some((delivered * 100 / window.len()) as u32)
    }

    fn sender_transmissions(&self) -> u32 {
        self.messages.iter().map(|m| m.transmissions).sum()
    }
}

struct Mesh {
    macs: Vec<RefCell<NodeMac>>,
    identity_ids: Vec<LocalIdentityId>,
    keys: Vec<PublicKey>,
}

impl Mesh {
    /// Give two endpoints the pairwise keys they share.
    fn pair(&self, left: usize, right: usize) {
        let keys = PairwiseKeys {
            k_enc: [0x21; 32],
            k_mic: [0x42; 32],
        };
        for (node, other) in [(left, right), (right, left)] {
            let mut mac = self.macs[node].borrow_mut();
            let peer_id = mac.add_peer(self.keys[other]).unwrap();
            mac.install_pairwise_keys(self.identity_ids[node], peer_id, keys.clone())
                .unwrap();
        }
    }
}

fn boot(
    radio: ModeledRadio,
    clock: &DummyClock,
    repeater: bool,
    node: usize,
    seed: u64,
) -> (NodeMac, LocalIdentityId) {
    let mut mac: NodeMac = Mac::new(
        radio,
        CryptoEngine::new(crate::test_support::DummyAes, crate::test_support::DummySha),
        clock.clone(),
        crate::test_support::DummyRng::default(),
        crate::test_support::DummyCounterStore,
        RepeaterConfig::default(),
        OperatingPolicy::default(),
    );
    mac.repeater_config_mut().mode = repeater.into();
    // Each node draws from a generator of its own.
    mac.rng_mut().1 = seed
        .wrapping_mul(0x9e37_79b9_7f4a_7c15)
        .wrapping_add(node as u64 + 1);
    let id = mac
        .add_identity(crate::test_support::DummyIdentity::new(
            [0x30u8.wrapping_add(node as u8); 32],
        ))
        .unwrap();
    (mac, id)
}

fn run(scenario: &Scenario) -> Measured {
    let clock = DummyClock::new(0);
    let network = ModeledNetwork::with_clock(clock.clone());
    network.reseed(scenario.seed);
    network.set_carrier_sense(ModeledCarrierSense {
        blind_ms: scenario.blind_ms,
        miss_per_thousand: 0,
    });

    let nodes = scenario.repeaters.len();
    let mut radios = Vec::new();
    let mut macs = Vec::new();
    let mut identity_ids = Vec::new();
    let mut keys = Vec::new();
    for node in 0..nodes {
        let radio = network.add_radio_with_config(256, T_FRAME_MS);
        radios.push(radio.clone());
        let (mac, id) = boot(radio, &clock, scenario.repeaters[node], node, scenario.seed);
        keys.push(*mac.identity(id).unwrap().identity().public_key());
        identity_ids.push(id);
        macs.push(RefCell::new(mac));
    }
    let connect = |left: usize, right: usize, profile: ModeledLinkProfile| {
        network.set_link_profile(radios[left].id(), radios[right].id(), profile);
        network.set_link_profile(radios[right].id(), radios[left].id(), profile);
    };
    for &(left, right, profile) in &scenario.links {
        connect(left, right, profile);
    }
    let mesh = Mesh {
        macs,
        identity_ids,
        keys,
    };
    for &(left, right) in &scenario.pairs {
        mesh.pair(left, right);
    }
    if let Some((node, _, _)) = scenario.outage {
        assert!(scenario.repeaters[node], "only a repeater goes down");
    }

    let options = SendOptions::default().with_ack_requested(true).with_trace();
    let messages = RefCell::new(Vec::<Message>::new());
    let mut measured = Measured::default();
    let mut carried = MacCounters::default();
    let total = scenario.sends();
    let last_offer_ms = scenario.offered_at(total - 1);
    let mut next = 0usize;
    let mut down = false;
    let mut now = 0u64;

    loop {
        if let Some((node, from, to)) = scenario.outage {
            if !down && (from..to).contains(&now) {
                for &(left, right, _) in &scenario.links {
                    if left == node || right == node {
                        connect(left, right, ModeledLinkProfile::default());
                    }
                }
                down = true;
            } else if down && now >= to {
                // Back up with nothing it held before.
                let counters = mesh.macs[node].borrow().counters();
                add_counters(&mut carried, &counters);
                let (mac, _) = boot(
                    radios[node].clone(),
                    &clock,
                    true,
                    node,
                    scenario.seed.wrapping_add(1),
                );
                *mesh.macs[node].borrow_mut() = mac;
                for &(left, right, profile) in &scenario.links {
                    if left == node || right == node {
                        connect(left, right, profile);
                    }
                }
                down = false;
            }
        }

        while next < total && scenario.offered_at(next) <= now {
            let (from, to) = scenario.route_of(next);
            let mut message = Message {
                from,
                to,
                offered_ms: now,
                ..Message::default()
            };
            let payload = format!("m{next:04}");
            match mesh.macs[from].borrow_mut().queue_unicast(
                mesh.identity_ids[from],
                &mesh.keys[to],
                payload.as_bytes(),
                &options,
            ) {
                Ok(receipt) => message.receipt = receipt,
                Err(_) => message.refused = true,
            }
            messages.borrow_mut().push(message);
            next += 1;
        }

        for (node, mac) in mesh.macs.iter().enumerate() {
            if down && scenario.outage.is_some_and(|(off, _, _)| off == node) {
                continue;
            }
            let mut mac = mac.borrow_mut();
            block_on(mac.poll_cycle(|_, event| {
                record(&mut messages.borrow_mut(), node, now, &event);
            }))
            .unwrap();
            measured.peak_tx_queue = measured.peak_tx_queue.max(mac.tx_queue().len());
            measured.peak_pending_acks = measured
                .peak_pending_acks
                .max(pending_acks(&mac, mesh.identity_ids[node]));
            measured.peak_dup_cache = measured.peak_dup_cache.max(mac.dup_cache().len());
            if mac.dup_cache().len() >= DUP_CAPACITY {
                measured.dup_cache_full_ms.get_or_insert(now);
            }
            measured.peak_observations = measured
                .peak_observations
                .max(mac.transmitter_observations().len());
            measured.peak_peers = measured.peak_peers.max(mac.peer_registry().iter().count());
        }

        let quiet = !down
            && !network.has_pending_deliveries()
            && mesh.macs.iter().enumerate().all(|(node, mac)| {
                let mac = mac.borrow();
                mac.tx_queue().is_empty() && pending_acks(&mac, mesh.identity_ids[node]) == 0
            });
        if next == total && quiet {
            measured.settled = true;
            break;
        }
        if now >= last_offer_ms + DRAIN_MS {
            break;
        }
        network.advance_ms(STEP_MS);
        now += STEP_MS;
    }

    for mac in &mesh.macs {
        add_counters(&mut carried, &mac.borrow().counters());
    }
    for &node in scenario
        .pairs
        .iter()
        .flat_map(|(left, right)| [left, right])
    {
        measured.routes += mesh.macs[node]
            .borrow()
            .peer_registry()
            .iter()
            .filter(|(_, peer)| peer.route.is_some())
            .count();
    }
    let losses = network.losses();
    measured.frames = carried.tx_frames;
    measured.forward_retries = carried.forward_retried;
    measured.forwards_unconfirmed = carried.forward_unconfirmed;
    measured.frames_abandoned = carried.tx_abandoned;
    measured.dropped = losses.dropped;
    measured.collided = losses.collided;
    measured.ended_ms = now;
    measured.messages = messages.into_inner();
    measured
}

fn pending_acks(mac: &NodeMac, id: LocalIdentityId) -> usize {
    mac.identity(id).unwrap().pending_acks().count()
}

fn add_counters(total: &mut MacCounters, counters: &MacCounters) {
    total.tx_frames += counters.tx_frames;
    total.forward_retried += counters.forward_retried;
    total.forward_unconfirmed += counters.forward_unconfirmed;
    total.tx_abandoned += counters.tx_abandoned;
}

fn record(messages: &mut [Message], node: usize, now: u64, event: &MacEventRef<'_>) {
    let own = |receipt: &SendReceipt, messages: &mut [Message]| -> Option<usize> {
        messages
            .iter()
            .position(|m| m.from == node && m.receipt.as_ref() == Some(receipt))
    };
    match event {
        MacEventRef::Received(packet)
            if packet_matches(packet.packet_type(), PacketType::Unicast) =>
        {
            let Some(index) = core::str::from_utf8(packet.payload_bytes())
                .ok()
                .and_then(|text| text.strip_prefix('m'))
                .and_then(|digits| digits.parse::<usize>().ok())
            else {
                return;
            };
            let Some(message) = messages.get_mut(index) else {
                return;
            };
            assert_eq!(
                message.to, node,
                "m{index:04} reached a node it was not for"
            );
            message.deliveries += 1;
            message.delivered_ms.get_or_insert(now);
        }
        MacEventRef::AckReceived { receipt, .. } => {
            if let Some(index) = own(receipt, messages) {
                messages[index].acks += 1;
            }
        }
        MacEventRef::AckTimeout { receipt, .. } => {
            if let Some(index) = own(receipt, messages) {
                messages[index].timeouts += 1;
            }
        }
        MacEventRef::TxAbandoned {
            receipt: Some(receipt),
            ..
        } => {
            if let Some(index) = own(receipt, messages) {
                messages[index].abandoned += 1;
            }
        }
        MacEventRef::Transmitted {
            receipt: Some(receipt),
            ..
        } => {
            if let Some(index) = own(receipt, messages) {
                messages[index].transmissions += 1;
            }
        }
        _ => {}
    }
}

/// Two endpoints in range of each other.
fn direct() -> Scenario {
    Scenario::new("direct", &[false, false]).linked(&[(0, 1)], good())
}

/// Two endpoints out of each other's range, one repeater between.
fn one_repeater() -> Scenario {
    Scenario::new("one repeater", &[false, true, false]).linked(&[(0, 1), (1, 2)], good())
}

/// Three repeaters in a line, each hearing only its neighbors.
fn repeater_line() -> Scenario {
    Scenario::new("repeater line (3)", &[false, true, true, true, false])
        .linked(&[(0, 1), (1, 2), (2, 3), (3, 4)], good())
}

/// Two disjoint paths of two repeaters each, with a link across between
/// the first repeaters and one between the second; the upper path is the
/// stronger.
fn small_mesh() -> Scenario {
    let mut scenario = Scenario::new("small mesh", &[false, true, true, true, true, false]);
    // Upper path 0-1-3-5, lower path 0-2-4-5.
    scenario.links = vec![
        (0, 1, link(-80, 8, 0)),
        (1, 3, link(-80, 8, 0)),
        (3, 5, link(-80, 8, 0)),
        (0, 2, link(-95, 2, 0)),
        (2, 4, link(-95, 2, 0)),
        (4, 5, link(-95, 2, 0)),
        (1, 2, link(-100, 0, 0)),
        (3, 4, link(-100, 0, 0)),
    ];
    scenario
}

/// Two repeaters in a line over wandering links that lose
/// `drop_per_thousand` of their frames, two conversations crossing them at
/// once, and a channel check that is blind for the first 20 ms of a frame.
fn lossy(name: &'static str, drop_per_thousand: u16) -> Scenario {
    // Endpoints 0 and 3 talk across both repeaters; 4 beside the first and
    // 5 beside the second talk across them too, offset so their frames
    // meet.
    let mut scenario = Scenario::new(name, &[false, true, true, false, false, false]);
    scenario.links = [(0, 1), (1, 2), (2, 3), (4, 1), (5, 2)]
        .iter()
        .map(|&(left, right)| (left, right, variable(drop_per_thousand)))
        .collect();
    scenario.pairs = vec![(0, 3), (4, 5)];
    scenario.interval_ms = 7_500;
    scenario.blind_ms = 20;
    scenario
}

/// The small mesh with the upper path's first repeater off the air for
/// two minutes.
fn mesh_outage() -> Scenario {
    let mut scenario = small_mesh();
    scenario.name = "small mesh, repeater out";
    scenario.outage = Some((1, OUTAGE_FROM_MS, OUTAGE_TO_MS));
    scenario
}

/// The one-repeater line with its repeater off the air for two minutes:
/// there is no other way.
fn relay_outage() -> Scenario {
    let mut scenario = one_repeater();
    scenario.name = "one repeater, out";
    scenario.outage = Some((1, OUTAGE_FROM_MS, OUTAGE_TO_MS));
    scenario
}

const OUTAGE_FROM_MS: u64 = 200_000;
const OUTAGE_TO_MS: u64 = 320_000;

fn print_heading() {
    println!(
        "{:<26} {:>4} {:>6} {:>5} {:>5} {:>7} {:>7} {:>7} {:>6} {:>6} {:>7} {:>5} {:>5} {:>13} {:>6}",
        "scenario",
        "sent",
        "deliv%",
        "acked",
        "dups",
        "p50 ms",
        "p95 ms",
        "max ms",
        "tx/msg",
        "frames",
        "air/msg",
        "lost",
        "coll",
        "fwd retry/unc",
        "routes",
    );
}

fn print_row(scenario: &Scenario, measured: &Measured) {
    let delivered = measured.delivered().max(1) as u64;
    println!(
        "{:<26} {:>4} {:>6.1} {:>5} {:>5} {:>7} {:>7} {:>7} {:>6.2} {:>6} {:>7} {:>5} {:>5} {:>13} {:>6}",
        scenario.name,
        measured.sent(),
        measured.delivered() as f64 * 100.0 / measured.sent().max(1) as f64,
        measured.acked(),
        measured.duplicates(),
        measured.percentile(50),
        measured.percentile(95),
        measured.percentile(100),
        f64::from(measured.sender_transmissions()) / measured.sent().max(1) as f64,
        measured.frames,
        u64::from(measured.frames) * u64::from(T_FRAME_MS) / delivered,
        measured.dropped,
        measured.collided,
        format!(
            "{}/{}",
            measured.forward_retries, measured.forwards_unconfirmed
        ),
        measured.routes,
    );
}

fn scenarios() -> Vec<Scenario> {
    vec![
        direct(),
        one_repeater(),
        repeater_line(),
        small_mesh(),
        lossy("lossy line, 0% drop", 0),
        lossy("lossy line, 5% drop", 50),
        lossy("lossy line, 10% drop", 100),
        lossy("lossy line, 20% drop", 200),
        mesh_outage(),
        relay_outage(),
    ]
}

/// Not a test: the baseline table, and what each run held at its peak.
#[test]
#[ignore = "a survey that prints a table, not a check"]
fn survey_mesh_baseline() {
    print_heading();
    let mut runs = Vec::new();
    for scenario in scenarios() {
        let measured = run(&scenario);
        print_row(&scenario, &measured);
        runs.push((scenario, measured));
    }
    println!();
    println!(
        "{:<26} {:>8} {:>8} {:>8} {:>8} {:>8} {:>8} {:>8} {:>8} {:>8} {:>8} {:>9}",
        "scenario",
        "txq",
        "acks",
        "dup",
        "obs",
        "peers",
        "undeliv",
        "unres",
        "settled",
        "end s",
        "abandon",
        "dupfull s",
    );
    for (scenario, measured) in &runs {
        println!(
            "{:<26} {:>8} {:>8} {:>8} {:>8} {:>8} {:>8} {:>8} {:>8} {:>8} {:>8} {:>9}",
            scenario.name,
            measured.peak_tx_queue,
            measured.peak_pending_acks,
            measured.peak_dup_cache,
            measured.peak_observations,
            measured.peak_peers,
            measured.acked_undelivered(),
            measured.unresolved(),
            measured.settled,
            measured.ended_ms / 1000,
            measured.frames_abandoned,
            measured
                .dup_cache_full_ms
                .map_or("-".to_owned(), |ms| (ms / 1000).to_string()),
        );
    }
    println!();
    for (scenario, measured) in &runs {
        let unacked = measured.delivered_unacked();
        if !unacked.is_empty() {
            println!(
                "{:<26} delivered, never acknowledged, by times sent: {unacked:?}",
                scenario.name
            );
        }
    }
    println!();
    for (scenario, measured) in &runs {
        if scenario.outage.is_none() {
            continue;
        }
        println!(
            "{:<26} delivered before {:?}%, during {:?}%, after {:?}%",
            scenario.name,
            measured.delivered_percent_between(0, OUTAGE_FROM_MS),
            measured.delivered_percent_between(OUTAGE_FROM_MS, OUTAGE_TO_MS),
            measured.delivered_percent_between(OUTAGE_TO_MS, u64::MAX),
        );
    }
    println!(
        "MAC state per node: {} bytes",
        core::mem::size_of::<NodeMac>()
    );
}

/// Alice sends Bob an acknowledged message across `nodes - 2` repeaters
/// while nothing Bob sends can reach the node before him, so his first
/// acknowledgment is lost; then his link back is restored. Returns how the
/// send ended: acknowledged or not, and how many times Alice sent it.
fn lost_first_ack(nodes: usize) -> (bool, u32) {
    let mut scenario = build_modeled_line_scenario(nodes);
    install_endpoint_pairwise_keys(&mut scenario);
    let alice = 0;
    let bob = nodes - 1;
    scenario
        .network
        .disconnect(scenario.radio_ids[bob], scenario.radio_ids[bob - 1]);
    let receipt = scenario.macs[alice]
        .borrow_mut()
        .queue_unicast(
            scenario.identity_ids[alice],
            &scenario.keys[bob],
            b"m0000",
            &SendOptions::default().with_ack_requested(true).with_trace(),
        )
        .unwrap()
        .unwrap();
    let delivered = Cell::new(0u32);
    let sent = Cell::new(0u32);
    let acked = Cell::new(None::<bool>);
    let on_event = |node: usize, _: LocalIdentityId, event: &MacEventRef<'_>| match event {
        MacEventRef::Received(packet)
            if node == bob && packet_matches(packet.packet_type(), PacketType::Unicast) =>
        {
            delivered.set(delivered.get() + 1);
        }
        MacEventRef::Transmitted {
            receipt: Some(r), ..
        } if node == alice && *r == receipt => sent.set(sent.get() + 1),
        MacEventRef::AckReceived { receipt: r, .. } if node == alice && *r == receipt => {
            acked.set(Some(true));
        }
        MacEventRef::AckTimeout { receipt: r, .. } if node == alice && *r == receipt => {
            acked.set(Some(false));
        }
        _ => {}
    };
    // Until Bob has had the message and sent his acknowledgment into the
    // void.
    pump_modeled_until(
        &scenario.network,
        &scenario.macs,
        10,
        2_000,
        on_event,
        || {
            delivered.get() == 1
                && scenario.macs[bob].borrow().tx_queue().is_empty()
                && !scenario.network.has_pending_deliveries()
        },
        "bob to have the message",
    );
    connect_modeled_bidirectional(
        &scenario.network,
        scenario.radio_ids[bob],
        scenario.radio_ids[bob - 1],
    );
    pump_modeled_until(
        &scenario.network,
        &scenario.macs,
        10,
        20_000,
        on_event,
        || acked.get().is_some(),
        "the send to end",
    );
    assert_eq!(delivered.get(), 1, "the application had the message once");
    (acked.get().unwrap(), sent.get())
}

/// Checks every scenario must pass, lossy or not: the application is
/// handed each message at most once, nothing is acknowledged that never
/// arrived, every send ends exactly once, and the mesh drains with no
/// queue, acknowledgment table, or peer registry at its limit.
fn assert_sound(scenario: &Scenario, measured: &Measured) {
    let name = scenario.name;
    assert!(measured.settled, "{name}: the mesh fell quiet");
    assert_eq!(
        measured.duplicates(),
        0,
        "{name}: no message delivered twice"
    );
    assert_eq!(
        measured.acked_undelivered(),
        0,
        "{name}: nothing acknowledged that never arrived"
    );
    assert_eq!(measured.unresolved(), 0, "{name}: every send ended once");
    assert_eq!(
        measured.sent(),
        scenario.sends(),
        "{name}: the MAC queued every message"
    );
    assert!(
        measured.peak_tx_queue < TX_CAPACITY,
        "{name}: transmit queue"
    );
    assert!(
        measured.peak_pending_acks < ACK_CAPACITY,
        "{name}: acknowledgments awaited"
    );
    assert!(
        measured.peak_peers <= scenario.pairs.len() * 2,
        "{name}: peers"
    );
}

/// Without loss, every topology delivers and acknowledges every message,
/// each sent once.
#[test]
fn every_message_arrives_once_on_a_lossless_mesh() {
    for scenario in [direct(), one_repeater(), repeater_line(), small_mesh()] {
        let measured = run(&scenario);
        assert_sound(&scenario, &measured);
        assert_eq!(measured.delivered(), scenario.sends(), "{}", scenario.name);
        assert_eq!(measured.acked(), scenario.sends(), "{}", scenario.name);
        assert_eq!(
            measured.sender_transmissions() as usize,
            scenario.sends(),
            "{}: no retries",
            scenario.name
        );
    }
}

/// Loss, collisions and wandering links cost deliveries and
/// acknowledgments, never correctness.
#[test]
fn a_lossy_line_loses_messages_but_never_duplicates_or_strands_one() {
    for (name, drop) in [("10% drop", 100), ("20% drop", 200)] {
        let scenario = lossy(name, drop);
        let measured = run(&scenario);
        assert_sound(&scenario, &measured);
        assert!(measured.dropped > 0 && measured.collided > 0, "{name}");
    }
}

/// With another way around, traffic keeps arriving while a repeater on
/// its route is off the air.
#[test]
fn traffic_takes_the_other_path_while_a_repeater_is_out() {
    let scenario = mesh_outage();
    let measured = run(&scenario);
    assert_sound(&scenario, &measured);
    assert_eq!(measured.delivered(), scenario.sends());
}

/// With no other way, messages offered while the repeater is out fail,
/// and once it is back, having lost what it held, every one arrives again.
#[test]
fn a_repeater_back_from_a_power_cut_carries_traffic_again() {
    let scenario = relay_outage();
    let measured = run(&scenario);
    assert_sound(&scenario, &measured);
    assert_eq!(
        measured.delivered_percent_between(0, OUTAGE_FROM_MS),
        Some(100)
    );
    assert_eq!(
        measured.delivered_percent_between(OUTAGE_TO_MS, u64::MAX),
        Some(100)
    );
    assert!(measured.delivered() < scenario.sends());
}

/// The same scenario, run twice, measures the same.
#[test]
fn a_scenario_measures_the_same_every_run() {
    let scenario = lossy("10% drop", 100);
    let (first, second) = (run(&scenario), run(&scenario));
    let outcome = |measured: &Measured| {
        measured
            .messages
            .iter()
            .map(|m| {
                (
                    m.deliveries,
                    m.delivered_ms,
                    m.acks,
                    m.timeouts,
                    m.transmissions,
                )
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(outcome(&first), outcome(&second));
    assert_eq!(
        (first.frames, first.dropped, first.collided),
        (second.frames, second.dropped, second.collided)
    );
}

/// A lost acknowledgment is answered when the sender sends again: the
/// application has the message once and the sender hears it arrived.
#[test]
fn a_lost_acknowledgment_is_answered_on_the_retry() {
    for nodes in [2, 3, 4] {
        let (acked, sent) = lost_first_ack(nodes);
        assert!(acked, "{} hops", nodes - 1);
        assert_eq!(sent, 2, "{} hops: one retry", nodes - 1);
    }
}
