# External Git dependencies

Reviewed 2026-11-27 for milestone M1, and again on 2026-12-01. Everything else comes from
crates.io, pinned by `Cargo.lock` with checksums.

## What is pinned

| Dependency | Source | Pinned commit | Used by | Fork vs. its upstream (2026-12-01) |
|---|---|---|---|---|
| `lora-phy`, `lora-modulation` | `darconeous/lora-rs` | `0a97a66d2c63` | Both workspaces (`[patch.crates-io]`) | 11 ahead, 270 behind `lora-rs/lora-rs` |
| `trouble-host` (BLE host stack, pairing) | `darconeous/trouble` | `bd44f6ec51ed` | Both workspaces | `9c4f8c0fbfd1` plus four commits: the short ATT PDU fix the UMSHNO mirror carried as `993cc5132b3a`, and three that gate and shrink the host for peripheral-only controllers, which the nRF52840 images now need |
| `esp-hal` and siblings | `darconeous/esp-hal` | `ec2b0160f903` | `firmware-esp32` | Two Xtensa startup fixes on `6477a7b71ef8`, which was 7 ahead, 348 behind `esp-rs/esp-hal` |
| `nrf-sdc`, `nrf-mpsl` | `alexmoon/nrf-sdc` | `abe49d22ebfc` | nRF52840 firmware | Upstream project itself, 19 commits since |
| `esp32*` PACs | `esp-rs/esp-pacs` | `33d9b665f3f9` | `firmware-esp32` | Upstream project itself, 24 commits since |

`buoyant`, pinned at the M1 review, left the tree with the communicator UI rewrite
(`d35c5833e`).

Every pin is a full commit hash recorded in the lockfile, and every pinned commit was still
reachable on 2026-12-01. A force-push cannot silently change what builds; a different commit
fails the build instead.

## Risks

1. **Availability.** Two of the five live on one person's GitHub account. If a fork is
   deleted or its history rewritten and garbage-collected, a clean checkout stops building,
   firmware included. None builds from a UMSHNO-controlled copy since the sync of
   2026-12-25; `KrakenSaten/trouble` does not carry the commit now pinned.
2. **Stale security fixes.** The forks are far behind their upstreams. `trouble` matters
   most: it implements BLE pairing and bonding, the boundary security finding S4 is about.
   Its fork branched on 2026-07-13, and none of its four private commits is a fix.
   `embassy-rs/trouble` has made security fixes since then that the fork's base lacks.
   Which of them affect UMSHNO firmware is handled as a security matter and not recorded
   here.
3. **Review burden.** Moving a pin means reviewing a fork's private changes plus whatever it
   merged from upstream. The patches are not tracked anywhere else.
4. **No policy gate.** Nothing stops a pull request from adding a new Git source, or a
   crates.io dependency with a known advisory.

## Recommendations

In order of value:

1. **Mirror the other four pinned repositories under a UMSHNO-controlled account**, as
   `KrakenSaten/trouble` is (each as a fork, so the relationship stays visible), and point
   `[patch.crates-io]` and the ESP32 workspace at the mirrors **at the same commits**. The
   lockfiles then change only in their source URLs, and the build is unchanged. This needs
   new GitHub repositories, so it waits for maintainer approval.
2. **Carry `trouble`'s upstream security fixes onto the pinned base** in the mirror. Firmware
   is affected, so each lands with a hardware check (M3) and is offered to upstream UMSH.
3. **Add `cargo-deny` to CI** with an allow-list of Git sources (the mirrors) and the RustSec
   advisory database, failing on a new Git source or an advisory. It runs in seconds.
4. **Record each fork's private patches** (the "ahead" commits) in this file, so moving a pin
   is a bounded review, and offer them to their upstreams where they are general.
