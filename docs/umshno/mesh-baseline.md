# Mesh reliability baseline

How the UMSH MAC delivers acknowledged messages between endpoints, directly and through
repeaters, on the modeled radio network in `umsh_mac::test_support`. These numbers are the
reference later reliability work is measured against. They come from simulation only.

The scenarios and their regression tests are in `crates/umsh-mac/src/tests/mesh_baseline.rs`.
To print the tables below:

```sh
cargo test --release -p umsh-mac --lib survey_mesh_baseline -- --ignored --nocapture
```

## Method

- **Network:** `ModeledNetwork`, on virtual time, with fixed seeds. Every run of a scenario
  measures the same; `a_scenario_measures_the_same_every_run` checks it.
- **Nodes:** each is a `Mac` sized as a repeater or companion radio's
  (`DeviceNodeMac` without the communicator feature): one identity, 24 peers, 4 awaited
  acknowledgments, 4 transmit slots, and a 32-entry duplicate cache. Repeaters run
  `RepeaterMode::On`; endpoints do not repeat.
- **Radio:** every frame holds the channel for 200 ms, whatever its length. Nodes are polled
  every 10 ms of virtual time.
- **Traffic:** each endpoint of a pair sends 20 acknowledged messages, the two taking turns,
  15 s apart (7.5 s in the lossy scenarios, which carry two crossing pairs). Sends use
  `SendOptions::default().with_ack_requested(true).with_trace()`: an acknowledgment, the
  default 5-hop flood budget, and a trace so the reply teaches the route.
- **Links:** good links are -85 dBm at 6 dB SNR. Lossy links are -105 dBm at -3 dB, with
  ±8 dB of RSSI jitter, and drop the stated share of frames. In the lossy scenarios a channel
  check misses a frame's first 20 ms. Overlapping frames destroy each other.
- **Outage:** the repeater is off the air from 200 s to 320 s and comes back with nothing it
  held, as after a power cut.

## Scenarios

| Scenario | Topology |
|---|---|
| direct | Two endpoints in range |
| one repeater | Endpoint, repeater, endpoint |
| repeater line (3) | Endpoint, three repeaters in a line, endpoint |
| small mesh | Two disjoint two-repeater paths, one stronger, with links across between them |
| lossy line | Two repeaters in a line, a pair talking across both and a second pair across them, over lossy links |
| small mesh, repeater out | Small mesh; the stronger path's first repeater goes down and comes back |
| one repeater, out | One repeater, which goes down and comes back; there is no other way |

## Results

| Scenario | Sent | Delivered | Acked | Dup. | p50 ms | p95 ms | Max ms | Sends/msg | Frames | Airtime/delivered ms | Dropped | Collided | Fwd retries / unconfirmed |
|---|---|---|---|---|---|---|---|---|---|---|---|---|---|
| direct | 40 | 100% | 40 | 0 | 210 | 210 | 210 | 1.00 | 80 | 400 | 0 | 0 | 0 / 0 |
| one repeater | 40 | 100% | 40 | 0 | 420 | 420 | 530 | 1.00 | 160 | 800 | 0 | 0 | 0 / 0 |
| repeater line (3) | 40 | 100% | 40 | 0 | 840 | 840 | 1180 | 1.00 | 320 | 1600 | 0 | 0 | 0 / 0 |
| small mesh | 40 | 100% | 40 | 0 | 630 | 630 | 800 | 1.00 | 262 | 1310 | 0 | 6 | 1 / 1 |
| lossy line, 0% drop | 80 | 100% | 80 | 0 | 630 | 630 | 900 | 1.00 | 480 | 1200 | 0 | 0 | 0 / 0 |
| lossy line, 5% drop | 80 | 98.8% | 74 | 0 | 630 | 1760 | 8120 | 1.56 | 645 | 1632 | 81 | 55 | 35 / 7 |
| lossy line, 10% drop | 80 | 100% | 66 | 0 | 630 | 2100 | 7920 | 2.02 | 691 | 1727 | 156 | 66 | 39 / 12 |
| lossy line, 20% drop | 80 | 88.8% | 52 | 0 | 940 | 7910 | 9410 | 2.54 | 790 | 2225 | 346 | 85 | 84 / 24 |
| small mesh, repeater out | 40 | 100% | 40 | 0 | 630 | 630 | 800 | 1.00 | 258 | 1290 | 0 | 4 | 0 / 0 |
| one repeater, out | 40 | 82.5% | 33 | 0 | 420 | 420 | 7570 | 2.33 | 192 | 1163 | 0 | 0 | 0 / 0 |

- **Latency** runs from a message being offered to the recipient's application having it.
- **Sends/msg** counts the sender's own transmissions of a message, retries included.
- **Frames** counts every frame any node sent, acknowledgments and forwards included.
- **Airtime/delivered** is frames × 200 ms per delivered message.
- **Dropped** and **Collided** count lost receptions, per receiver.

Delivery during the outages, by when the message was offered:

| Scenario | Before | During | After |
|---|---|---|---|
| small mesh, repeater out | 100% | 100% | 100% |
| one repeater, out | 100% | 12% | 100% |

## Routing state and memory

The MAC is statically sized, 31,200 bytes per node here, so memory cannot grow; what can is how
full its tables run. Peaks over each run, on any one node:

| Scenario | Transmit queue (of 4) | Awaited acks (of 4) | Duplicate cache (of 32) | Cache first full at | Peers |
|---|---|---|---|---|---|
| direct | 0 | 1 | 0 | never | 1 |
| one repeater | 1 | 1 | 32 | 226 s | 1 |
| repeater line (3) | 1 | 1 | 32 | 227 s | 1 |
| small mesh | 1 | 1 | 32 | 226 s | 1 |
| lossy line, 0% drop | 1 | 1 | 32 | 114 s | 1 |
| lossy line, 5% drop | 2 | 2 | 32 | 98 s | 1 |
| lossy line, 10% drop | 2 | 2 | 32 | 112 s | 1 |
| lossy line, 20% drop | 2 | 2 | 32 | 100 s | 1 |
| small mesh, repeater out | 1 | 1 | 32 | 226 s | 1 |
| one repeater, out | 1 | 1 | 32 | 541 s | 1 |

Every run ended with every transmit queue empty and no acknowledgment awaited.

## Findings

What held in every scenario, now checked by the regression tests:

- No message reached an application twice.
- Nothing was acknowledged that did not arrive.
- Every send ended exactly once: acknowledged, timed out, or abandoned.
- The mesh drained, with no transmit queue, acknowledgment table, or peer registry at its
  limit. Repeaters' duplicate caches did reach theirs (limitation 3).
- Without loss, every message arrived and was acknowledged on its first send.
- A repeater's power cut cost nothing where there was another path, and nothing once it was
  back where there was not.
- A lost acknowledgment is answered when the sender sends again
  (`a_lost_acknowledgment_is_answered_on_the_retry`, over one, two, and three hops).

No defect was found. Measured limitations:

1. **Delivered messages left unconfirmed.** On lossy links many messages arrived but their
   sender never heard so: 5 at 5% drop, 14 at 10%, 19 at 20%. In each, every acknowledgment
   the recipient sent was lost on the way back. The apps show such a message as unconfirmed
   rather than failed, and a resend under the same message ID is not shown twice; a resend
   as a new message is. Senders sent
   those messages up to 8 times. That fits the MAC's limits: one Route Retry after the
   original, each with up to `MAX_FORWARD_RETRIES` (3) resends when no forward is overheard,
   and one retry per hop for a routed acknowledgment (`MAX_ACK_FORWARD_RETRIES`). The
   per-message breakdown is in the survey's output.
2. **Latency under loss** is set by the acknowledgment timeout: p95 rises from 630 ms to
   1.8–7.9 s, and the worst cases (8–9 s) wait out a whole timeout before the Route Retry.
3. **Duplicate cache capacity.** A repeater's 32-entry duplicate cache filled within 98–227 s,
   at one message every 7.5–15 s. Its entries are meant to live 10 minutes
   (`DUP_CACHE_TTL_MS`); from then on each new entry evicts the oldest. The 10 minutes is a
   ceiling, not a need: an entry has to outlast the copies of one flood and its forwarding
   retries, which here all arrived within a few seconds. Roughly half of a full ring is MAC
   ack entries, whose lifetime is under a second but which wait behind longer-lived entries
   until they reach the front (`DuplicateCache::expire`). Whether the remaining window stays
   longer than a flood's copies at city traffic levels needs a higher-load scenario that
   measures the age of evicted entries, which this survey does not.
4. **Abandoned frames** in the small mesh (8, and 5 with the repeater out) are forwards on the
   weaker path whose acknowledgment was overheard. Those get one channel check by design
   (`ACK_HINTED_CAD_ATTEMPTS`), so they are not a fault.

## Limitations of the model

- **Airtime** is 200 ms per frame whatever its length, and there is no duty-cycle limit. The
  airtime figures compare scenarios; they are not seconds on a given LoRa preset.
- **Links** lose frames independently, with no fading over time and no bursts, and each link
  is the same in both directions. The capture effect is off.
- **Channel checks** are perfect except for the blind spell set in the lossy scenarios.
- **Stub crypto:** data frames' MICs are distinct, but MAC ack tags repeat across messages
  (40 acknowledgments carry 8 distinct tags in the one-repeater run). Repeats fall about
  30 s apart, well past an ack's duplicate-cache lifetime and its sender's wait, so they do
  not change these runs, but the "nothing acknowledged that did not arrive" check cannot
  catch an acknowledgment credited to the wrong delivered message.
- **Scope:** the MAC only. The node layer, the apps' retries, BLE, and flash
  persistence (frame counters across a power cut) are not modeled.
- **Polling:** nodes run every 10 ms, which can add up to 10 ms per hop to latency.
- **Size:** at most six nodes, two conversations, and light traffic. Nothing here says how a
  city-scale mesh behaves.
- **Seeds:** one seed per scenario, so each row is one sample, not a distribution.
