# Image transfer: getting images to 40 nodes fast

Status: brainstorming. How the master sends images (btrfs send streams) to
nodes. This is the **data channel**, separate from the control channel that
carries jobs and status. Whatever protocol the control channel uses, images
never go through it.

## 1. The problem in numbers

Assume a full image of 15 GB, 40 nodes, and 1 Gbit/s Ethernet (about
110 MB/s in practice).

| Method | Time for a full image to 40 nodes |
|---|---|
| Master sends to each node one by one (unicast) | 40 × 15 GB at 110 MB/s ≈ **90 minutes**. Sending in parallel doesn't help: the master's single 1 Gbit/s link is the bottleneck. |
| Same, with compression (below, about 8 GB) | ≈ **50 minutes** |
| **Chain relay** or **multicast**, compressed | ≈ **1.5 to 3 minutes** for all 40 together |
| An incremental update (a teacher installed some software, about 300 MB) | **seconds** with any method |

Two levers matter: **send fewer bytes**, and **don't make the master's link
carry one copy per node.**

## 2. Send fewer bytes

1. **Incremental by default.** When a node already has the previous version,
   send only the difference: `btrfs send -p <previous> <new>`. Most updates
   after the first are hundreds of MB, not GB.
2. **Compress on disk, send compressed.** Mount node and master btrfs with
   `compress=zstd`. Use `btrfs send --proto 2 --compressed-data`, which sends
   compressed extents as they are on disk, with no decompressing and
   recompressing. A typical Debian desktop compresses about 2:1, so the 15 GB
   image becomes about 8 GB on the wire, at no CPU cost. (Needs send protocol
   v2: kernel 6.0+ and btrfs-progs 6.0+. Trixie has both; verify in the
   spike.)
3. **Keep the image lean.** Clean apt caches, logs, and temp files at capture
   time (already part of sealing).

## 3. Don't send one copy per node

### Option A: chain relay (recommended default)

The master sends the stream to node 1. Node 1 writes it into `btrfs receive`
**and at the same time forwards it** to node 2, which forwards to node 3, and
so on:

```
master ──▶ PC-01 ──▶ PC-02 ──▶ PC-03 ──▶ ... ──▶ PC-40
            │          │          │                 │
       btrfs receive  btrfs receive ...         btrfs receive
```

- On a switched network every link is full duplex, so each node receives at
  full speed and sends at full speed at the same time. **Total time is about
  one transfer, whether there are 4 nodes or 40**, plus a fraction of a second
  per hop.
- Plain TCP: reliable, works on any switch, no multicast or IGMP setup.
- Small to build: the agent reads from one TCP socket and writes to two
  places (`btrfs receive` stdin and the next node's socket). This is the idea
  behind the classic cloning tool Dolly.
- **Weakness:** if a node in the middle fails, the nodes after it stall. The
  master notices (every node reports progress on the control channel), cuts
  the failed node out, and restarts the nodes after it as a new chain fed by
  the master. They lose the transfer done so far; at a few minutes per full
  image, that's acceptable.
- **Speed is set by the slowest node** in the chain, usually a node with a
  slow disk. The master can put slow nodes at the end of the chain or in
  their own chain.

### Option B: multicast

The master sends each packet once, and the switch delivers it to every node
(`udp-sender`/`udp-receiver` from udpcast, as Clonezilla uses).

- Just as fast as the chain, and a failed node doesn't affect the others.
- **Needs the network to cooperate:** the switch must pass multicast (fine on
  a simple dedicated switch, needs IGMP snooping setup on managed ones), and
  it can't cross routers without extra configuration.
- Every node must be ready when the session starts, so it fits the bulk
  installer (§6 of node-setup.md) and scheduled switches well.

### Option C: peer-to-peer (BitTorrent-style)

Nodes exchange pieces among themselves.

- Robust, handles late joiners, no special network.
- **Needs staging space:** the stream is stored as a file first, then
  received, which temporarily needs an extra image's worth of disk on every
  node. More complex to build than the chain.
- **Not worth it** for one room on one switch. Reconsider if labs are spread
  across several network segments.

### Recommendation

For our lab (**unmanaged switches, SSDs in every node**):

- **Multicast is the default for room-wide transfers:** installs, switches,
  and pre-staging. An unmanaged switch simply floods multicast to every port,
  so it works with no setup, and every node receives the stream at line rate.
  It also costs almost no code: the agent pipes `udp-receiver` into
  `btrfs receive`, and the master runs `udp-sender`.
- **Unicast from the master** for one node, for nodes that missed a
  multicast session, and for small incremental updates.
- **Chain relay** is the fallback, built only if multicast causes trouble
  (see the caveats below). Nothing else in the design depends on it.

**Packet loss.** UDP itself doesn't recover lost packets, but udpcast adds
its own reliability on top (checked in the `udp-sender` man page, udpcast
20250223 in Debian):

- The data goes out in slices. Each receiver acknowledges every slice over a
  return channel, and the sender re-sends whatever was missed before moving
  on, so every node gets the complete stream in order.
- `--fec` adds forward error correction (redundant packets), so a few
  losses are repaired without waiting for a re-send.
- A receiver that stops answering is dropped after `--retries-until-drop`
  attempts, so one crashed PC doesn't stall the room. The master then sends
  that PC its copy by unicast.
- **Never use `--async`**: it turns off acknowledgements, and a receiver
  aborts as soon as it misses data that FEC can't repair.

On top of that, the master checks a checksum of the whole stream, and
`btrfs receive` rejects a corrupt stream, so a damaged image can never be
switched to.

**One slow PC slows the room.** In reliable mode the sender waits for every
receiver to acknowledge a slice, so the session runs at the speed of the
slowest PC. udpcast only drops receivers that stop answering, not ones that
are merely slow. The usual causes are a bad cable or port that links at
100 Mbit/s (cutting the whole room to a tenth of normal speed), a lossy link
that keeps triggering re-sends, or, unlikely with SSDs, a slow disk.
Handling:

1. **Check before sending.** Agents report link speed and NIC error counters
   in their facts. The master leaves out any PC below 1 Gbit/s or with many
   errors, sends it a unicast copy afterwards, and flags it in the UI ("PC-07:
   link at 100 Mbit/s, check the cable").
2. **Drop laggards during the transfer.** Agents report progress on the
   control channel. If the session runs well below normal speed and one PC is
   clearly behind, the master tells that agent to leave the session; udpcast
   drops it, the room speeds up again, and the PC gets a unicast copy later.
3. `--fec` absorbs occasional loss without waiting for re-sends.
4. Pre-staging (§4) makes most slowdowns harmless: the transfer finishes
   later, but nobody is waiting on it.

Other methods have the same coupling: in a chain, a slow PC slows every PC
after it; unicast avoids it but makes the master's link the bottleneck.

Caveats of multicast on an unmanaged switch:

- **Flooding reaches every port**, including devices that aren't nodes.
  Fine on a dedicated lab network; on a shared one, the transfer competes
  with everyone's traffic.
- **No Wi-Fi access point on the lab switch.** Access points send multicast at
  their lowest data rate, so a 1 Gbit/s multicast stream would take down the
  Wi-Fi network for the whole transfer. Check this before the first room
  install. If an access point must stay, use the chain relay instead.
- **Rate-limit during class hours.** Pre-staging while students work floods
  their links too. `udp-sender --max-bitrate` caps it (for example 300
  Mbit/s during class, full speed outside class hours).
- Cascaded unmanaged switches are fine: flooding crosses them.

With SSDs the disk is never the bottleneck, so the network sets the pace:
about 110 MB/s, or **about 75 seconds for an 8 GB compressed image, to the
whole room at once**.

## 4. Make the transfer invisible: pre-stage, then switch

The transfer doesn't have to happen while people wait:

1. **Pre-stage in the background.** The master sends the new image while the
   nodes are in normal use, during a class or overnight. The agent receives
   it into `@snapshots/images/` and nothing changes for the user. The master
   can throttle the transfer during class hours so it doesn't slow the
   network.
2. **Switch at a chosen time.** "Switch lab2 to `programming@v5` at 07:00
   Monday", or "now". The switch itself is a snapshot, two renames, and a
   reboot: **under a minute**, no matter how big the image is.

The teacher experience becomes "click Switch, PCs restart, done", and the
transfer speed only matters for how far ahead it has to be scheduled.

## 5. Other things that limit speed

- **Node disks.** `btrfs receive` on an SSD keeps up with 1 Gbit/s easily. An
  old spinning disk may manage 80 to 100 MB/s and become the bottleneck.
- **The master's own link.** With a chain, the master sends only one copy, so
  1 Gbit/s is enough. If unicast is ever needed for many nodes at once, a
  switch with a 10 Gbit/s uplink to the master cuts that time by 10×.
- **Verification.** The master publishes a checksum of each stream; nodes
  check it as they receive, and `btrfs receive` also rejects corrupt
  streams. This costs almost nothing.

## 6. Answers and open questions

- Network: **unmanaged switches**. Disks: **SSD**. This made multicast the
  default (§3).
- Still open: is any Wi-Fi access point connected to the lab switches? Is
  the lab network dedicated, or shared with offices? Roughly how big will the
  first full image be?
