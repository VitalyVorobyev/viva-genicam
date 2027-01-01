# ADR-0025: One GVSP Receive Engine

**Status:** Accepted
**Date:** 2026-10-11

## Context

Until 0.8 a GigE stream was assembled in two places, and they disagreed:

- **Linux and macOS** read packets only inside `FrameStream::next_block()`. Time
  the application spent on a frame was time nobody read the socket, so the
  kernel dropped packets that no counter saw. The frame timeout was a fixed
  100 ms **from the leader**, so any frame whose transfer took longer — about
  12 MB on 1 GigE, or less on a link paced by `GevSCPD` — never completed. Each
  packet was placed at `(packet id − 1) × (packet size − 36)`, assuming the
  8-byte header, so extended-ID streams (a 20-byte header, as a LUCID
  TRT009S-E sends) were written 12 bytes further off per packet. A trailer that
  overtook the last data packet dropped the frame; a repeated leader reset it.
- **Windows** used a reader thread — the path that made a JAI on a
  169.254.0.0/16 link stream 2 048 × 1 536 at 75 Mbit/s with no drops, confirmed
  on hardware by its reporter (#70, #72). But it appended packets in arrival
  order, dropped a frame at the first reordered packet, and truncated packed
  formats to `width × height × 1` byte (`bytes_per_pixel().unwrap_or(1)`).

Four more hand-written reassemblers (camctl `bench`, three examples) read the
socket themselves. `viva-gige` carried a fifth, unused (`Reassembler`,
`FrameQueue`, `BufferPool`). The counters (`StreamStats`) could not tell a
missing packet from a duplicate or a frame the camera skipped, and four of them
had no production caller at all (SR-07).

The tests for the PR that introduced this ADR reproduce each failure on the 0.8
code, through a harness that sends scripted GVSP datagrams from an ephemeral
loopback port — the old Windows path compiled on macOS for the truncation.

## Decision

**One receive engine, the same on every OS**, in `viva-genicam`'s `stream`
module:

- **Thread model.** Each `FrameStream` owns one `std::thread`. On Unix,
  receive and resend writes use **5 ms** socket timeouts, avoiding a separate
  readiness syscall per datagram. If timeout setup fails, and on other
  platforms, it waits for readiness then reads without blocking (`WSAPoll` on
  Windows). This October 2026 amendment follows the
  [acquisition measurements](../performance-2026-10-26.md); Windows retains its
  existing strategy because Winsock documents an expired blocking receive as
  leaving the socket indeterminate. Every wake-up, a datagram or the timeout,
  feeds the assembler and lets its timers fire, whether or not the application
  asks for frames. Dropping the stream sets a stop flag and joins; timeout
  resolution is subject to OS rounding, scheduling and current per-packet work,
  including individually bounded resend writes. A socket error that only
  reflects an ICMP reply (`WSAECONNRESET` on Windows, `ECONNREFUSED` elsewhere)
  is transient (SR-22); any other error ends the stream, reported once.
- **Delivery.** Finished frames go into a `DeliveryQueue`: a
  `Mutex<VecDeque>` with a `Condvar` for the blocking side and a
  `tokio::sync::Notify` for the async side. **Capacity 16** (originally 4; see the 2026-10-27 amendment); when it is full the
  oldest frame is dropped and counted as backpressure. Two front ends:
  `next_block().await` (cancel-safe, for `select!`) and
  `next_block_blocking(timeout)`, which needs no runtime and reports silence as
  `GenicamError::Timeout`.
- **Assembly** (`stream/assembly.rs`, no socket, no clock — instants are passed
  in, so every rule is unit-tested with invented time):
  - up to **3 blocks in flight**, keyed by block id; a fourth closes the oldest;
  - blocks leave **in the order they started**: a complete block waits behind
    an older open one;
  - completion needs the leader, the trailer and every data packet up to the
    one the trailer names, in any order; a plain image also needs those its
    pixels take beyond it (2026-12-26 amendment, SR-36). An early trailer only
    records the count; a repeated leader is a duplicate;
  - the **stride is `packet size − 20 − 8 − header length`**, the header length
    (8 or 20) taken from each packet;
  - the frame **buffer is allocated once** — at `PayloadSize` when the stream
    knows it (`Camera::open_stream` reads it), else from the leader's geometry
    (`ceil(width × bits / 8) + padding` per line, from the PFNC depth, capped at
    256 MiB) — and each packet is written in place. `PayloadSize` sizes the
    buffer but does not bound it: a value read before a ROI or format change
    grows rather than failing every frame, up to `max(256 MiB, PayloadSize)`.
    The buffer comes from a `BufferSource`, so a GenTL producer can hand in
    announced buffers;
  - the reusable bitmap is sized `ceil(payload / stride)`, bounded by the
    buffer whatever a trailer claims;
  - out-of-range packets are ignored and counted; a data packet longer than the
    stride is refused (written, it would overlap its neighbour), and a short one
    shown not to be the last is taken back out — its bit cleared, its bytes
    zeroed — so the frame closes `Incomplete` rather than `Complete` with shifted
    data (Codex review of #194). Its block is still counted once, as
    incomplete, and the packet in `packets_missing` as well as
    `packets_size_mismatch`; each kind is logged once with the observed size;
  - the **block timeout counts from the last packet**, default 100 ms
    (`set_block_timeout`, which replaces `set_frame_timeout`). The newest block
    does not time out while its leader is all it has. Where resend may ask for a
    lost packet for longer than the default, the block waits for the last
    request; a timeout that the application set holds.
- **Block ids** are compared wrap-aware: 16-bit ids cycle 1..=65535 skipping
  0, 64-bit ids do not wrap. A forward jump counts the skipped ids as missed
  frames; a block up to 100 ids behind the newest is late (its packets are
  ignored); further behind, or a **leader of block 1** from anything but its
  predecessor, is a restart. Only a leader starts an acquisition: a stray data
  packet or a repeat of an old block 1 is late.
- **Frames** carry `block_id`, the payload type as all 16 bits (TC-05: `0x4001`
  keeps its chunk bit) and a `FrameStatus`: `Complete`,
  `Incomplete { missing_packets }`, `DeviceStatus(u16)` or `TrailerMissing`.
  Only complete frames are delivered unless the stream opts in
  (`set_deliver_incomplete`). Other payload types parse as typed values and are
  counted as unsupported, not dropped at `trace`.
- **Counters** are atomics, written by the receive thread and the queue. Each
  block is counted once, when its fate is decided, so that
  `sent = complete + incomplete + missed + backpressure + unsupported`.
  Counters nothing can increment are gone; the resend counters arrived with
  resend (below).
  `StreamStats` lives with the engine in `viva-genicam`, and only the engine
  can record: the accumulator's recorders are crate-private.
- **One way in.** `Camera::open_stream(StreamOptions)` claims control,
  configures the stream channel (multicast included), negotiates the packet
  size, binds the socket and starts the engine with the camera's `PayloadSize`
  and time sync. Studio, `viva-service`, camctl and the Python bindings all
  use it; `StreamBuilder` plus `FrameStream::new` remain for a stream built on
  a `GigeDevice` of one's own, and `FrameStream::from_socket` for a camera
  configured elsewhere.
- **Receive buffer.** The engine requests `max(4 MiB, 2 × frame)` of
  `SO_RCVBUF`, reads back what was granted (halving Linux's doubled report), and
  warns once if it is under half, naming `net.core.rmem_max` or
  `kern.ipc.maxsockbuf`. A size the caller set explicitly is left alone.

### Resend and the source

Added in milestone S (backlog SR-04, SR-03, SR-22):

- **Only the camera is a source.** A stream opened on a camera accepts
  datagrams from the camera's own address and ignores the rest, counted in
  `packets_ignored_foreign`; `FrameStream::set_source_filter(None)` lifts it.
  The socket is bound to a port of its own (port 0 unless the caller names
  one) without `SO_REUSEPORT`, so two streams on one host no longer share a
  port and split each other's datagrams.
- **Gaps, not timers per packet.** Each block in flight keeps a list of gaps:
  a packet beyond the next one expected opens one covering every id in
  between, and an arrival inside a gap splits it (`stream/resend.rs`, no
  socket, no clock). A gap is asked for once it is 2 ms old — a packet only
  overtaken fills it first — as one request for the whole run, then every
  20 ms while it stays open, three requests at most. A block's requests,
  retries included, stop at a quarter of its packets (rounded up). The
  numbers are `FrameStream` setters. A lost trailer was originally never asked
  for (see the 2026-12-26 amendment for #260). A refused or short packet counts
  as arrived — the camera would send the same bytes again; one that carries no
  data does not (2026-12-26 amendment).
- **The request** is `PACKETRESEND_CMD` in the layout Wireshark dissects — 12
  bytes, or 20 with extended ids (flag `0x10`) — with no acknowledgement
  asked, sent by the receive thread **from the stream socket** to the camera's
  GVCP address. A failed send never ends the stream; a `WSAECONNRESET` from it,
  like one from a read, is not even logged above debug (SR-22).
- **When to ask.** `ResendPolicy::Auto` (the default) asks only when bit `0x4`
  of GVCP Capability (`0x0934`) is set, read once at open; a multicast stream
  and one from `FrameStream::from_socket` never ask unless told to
  (`enable_resend`) — a host that only watches must not.
- **Answers.** A camera that cannot resend says so with a bare GVSP header
  whose status names why, which the engine reads before parsing anything else
  and counts as an error-status packet. `0x800C` (`PACKET_UNAVAILABLE`) and
  `0x8012` (`PACKET_REMOVED_FROM_MEMORY`) stop retries for only the named
  requested packet; `0x8011` (`..._AND_PREVIOUS_...`) stops the named packet
  and earlier missing ids, preserving any higher tail. Only requested ids
  count as unavailable; duplicate answers do not count again; `0x8010`
  (`NOT_YET_AVAILABLE`) and `0x8014` (`TEMPORARILY_UNAVAILABLE`) leave the gap
  to its retries. Status names are Wireshark's.
- **Counters.** `resend_requested` counts each packet asked for once, however
  many requests it took; then at most once more, in `resend_recovered` if it
  arrived or `resend_unavailable` if the camera said so. A frame whose lost
  packets came back is `Complete`.

The fake camera answers `PACKETRESEND_CMD` from its own reading of the field
table: it keeps the last four blocks as built, before scripted loss, sends the
packets again from its stream socket, and answers a block it no longer holds
with one header-only `0x800C` packet per requested id, matching the recorded
Manta G-125B behavior. A mixed-outcome test refuses one id in a three-packet
range and recovers both neighbours.

Packet parsing and assembly are fuzzed (`fuzz/`, a short run per target in
CI): every byte of a GVSP datagram is remote input.

The fake camera gained the options these tests need, each written with its own
constants: extended ids, a payload-type override, `GevSCPD` pacing in timestamp
ticks with the tick frequency at bootstrap 0x093C/0x0940, a deterministic
`PacketScript` keyed by block and packet id, packed formats sized by bit depth,
and `blocks_sent()`.

### Corroboration and open questions

The GigE Vision specification is not available to us. Where a rule above is a
reading of the wire, aravis agrees with it, and that is corroboration only
(see the evidence hierarchy in `CLAUDE.md`):

- the extended header layout and its protocol overhead —
  `ArvGvspExtendedHeader`, `ARV_GVSP_PACKET_PROTOCOL_OVERHEAD(ext_ids)`; the
  LUCID capture pinned in `viva-gige`'s parser tests has the same zero bytes;
- the 100 ms default and its measurement from the last packet —
  `ARV_GV_STREAM_FRAME_RETENTION_US_DEFAULT`, `_check_frame_completion`;
- the late window of 100 block ids and the leader-only exception —
  `ARV_GV_STREAM_DISCARD_LATE_FRAME_THRESHOLD`, `_check_frame_completion`;
- the payload-type masks `0x3fff` and `0x4000`.

For resend, aravis likewise sends the request from the stream socket without
asking for an acknowledgement, checks the same capability bit, waits before a
first request (`initial-packet-timeout`) and caps requests at a share of the
frame (`packet-request-ratio`), and stops a frame's requests on `0x800C`,
`0x8011` and `0x8012`. Its standard-id request writes the block id as the whole
first word, so its channel half is always 0; ours follows Wireshark's field
table and carries the channel.

Where we depart from aravis, deliberately: frames missed are counted per
skipped id (aravis counts gap events); a return to block id 1 is a restart
for a leader (aravis treats a short backward jump as late, which would
discard the first blocks after a quick AcquisitionStop/Start); an oversized data packet is
refused (aravis writes it and truncates at the buffer end); a resend request is
retried a fixed number of times (aravis retries until the frame's ratio or its
retention runs out) and stops for the ids explicitly named by an "unavailable" answer (aravis
stops the whole frame). None of these has been checked against hardware, and neither has
anything about resend: whether cameras accept a request from a port other than
the control channel's, and how they answer one they cannot serve, are open
(backlog).

## Consequences

### Positive

- One implementation to test and fix; Windows gets reordering, extended ids and
  packed formats, Linux and macOS get a reader that never stalls on the
  application.
- A frame of any size or pacing completes; only silence ends it.
- The counters say where a frame went, and the accounting identity is a test.
- The assembler is socket-free, so the GVSP harness and unit tests never bind
  UDP 3956 and run beside the fake-camera suites.

### Negative

- A thread per stream on every OS, and a copy from the receive buffer into the
  frame buffer (the datagram itself is parsed without copying).
- Frames leave in block order, so a complete frame can wait up to one block
  timeout behind an older one that lost its trailer.
- `Frame`, `StreamStats` and `FrameStream` change shape; Viva Studio,
  `viva-service`, camctl and the Python bindings follow in the same release.
- Everything here is derived from aravis, Wireshark and arithmetic, and
  verified on the fake; the release notes say so until a reporter's hardware
  confirms it.

## Amendment — 2026-10-11 (milestone L)

- The receive thread no longer reads with a receive timeout. Microsoft
  documents a socket whose receive timed out as being in an indeterminate
  state; two Windows CI runs each lost one frame of a harness test with resend
  off, consistent with a datagram lost as the 5 ms timeout fired. It now waits
  for readiness and reads non-blocking (`viva_gige::nic::wait_readable`).
- `0x8011` closes and counts the earlier gaps (Codex review of #195), so each
  packet asked for still ends in exactly one outcome.
- A multicast stream leaves its group explicitly when it drops (SR-08), and
  `StreamOptions::monitor()` opens a receive-only stream on a group another
  application configured: nothing is claimed or written, group, port and
  packet size are read from the camera, and resend stays off.
- A frame carries the leader's `padding_x`; conversion reads each line from
  its own start when it is non-zero (`Frame::row_stride`).

**2026-10-25 amendment:** a per-packet refusal previously removed its entire
containing gap. A deterministic mixed-outcome regression showed that this
suppressed retries for recoverable neighbours and overcounted unavailability.
The gap is now split around just the refused id; an all-previous answer clips
at that id. Both remaining sides retain their request counts and due times.
An unsolicited single-packet refusal does not suppress an unrequested gap.
The public API, retry limits and request budget are unchanged. No new camera
claim is made: this is covered by pure state tests and ephemeral-loopback
receive-engine tests using the Manta’s already-recorded per-packet layout.


**2026-10-27 amendment (SR-28):** raise the completed-frame handoff from four
to sixteen frames. On the six-sensor device at about 2675 FPS, eight
complete frames were already evicted when `acquisition_start()` returned;
the first consumer read received block 9. In the instrumented unpaused runs,
the counter stayed unchanged afterward. Capacity 16 retained block 1 and
absorbed a controlled 3 ms consumer pause in the short hardware trials. The
[hardware record](../hardware-six-sensor-2026-10-26.md#high-rate-delivery) describes
the measurements and the subsequent production CLI checks.

The sixteen-frame bound provides headroom above the observed twelve-frame
startup burst. It does not promise loss-free delivery through arbitrary
startup delays or slow consumers. The cost is up to four times the queued
payload memory and greater pending-frame age during a pause. Per-frame
allocation, payload copying, assembly limits, event-queue capacity, wake-up
rules and stop behavior do not change. Keep the default shared with the U3V
frame handoff (ADR-0032); its constructor/enqueue/consumer regressions and fake
suite pass, while only GigE hardware was measured for this amendment. No buffer
pool, public configuration surface or CPU-speedup claim is introduced.

**2026-12-26 amendment (#255, #256):** a data packet that carries no data used
to count as a short one, so it could pass as the block's last packet: the frame
completed without that packet's data, and resend never asked for it. It is now
ignored, counted in `packets_ignored_malformed`, and its gap stays open: resend
asks for the packet, or the block closes `Incomplete`. It still ends the wait
for a leader sent early. The case was reproduced on the fake camera. A FLIR
Blackfly S once gave its user a frame reported complete with 609,552 of its
614,400 bytes, exactly its 68 full packets without the last; an empty packet
would explain it, and the reporter has since recorded one (2026-12-28 amendment
below). Which empty packets are accepted is in the SR-35 amendment and that one.

**2026-12-26 amendment (SR-36, #255):** a trailer whose packet id was too low
completed a frame without its last packets: its id less one was taken as the
last data packet, and nothing beyond it was missed. *Reported*: seen on the fake
camera only; its reporter, who uses a FLIR Blackfly S, has not seen a camera do
it. *Inferred*: everything below, from the code, the captures and records this
project has, and arithmetic.

**The rule.** The last data packet of a block is the one the trailer counts, or
the last one a plain image's pixels need, if that is later and no short packet
ended the data before it (`BlockInFlight::last_data_packet`). Everything that
asks how far a block goes uses that one answer: completion, the missing count,
the expected size, the resend budget, and which packets are out of range. Once
every packet the trailer counts is in, the ones beyond are gaps like any other,
asked for with the same delay, retries and budget. Data beyond the trailer's id
that the image needs is used, before or after the trailer.

A wrong refusal costs a camera every frame, and a missed one costs what it
always did, so the pixels are counted only where they are certain, and the
trailer's count stands otherwise:

- **A short last packet ends the data.** Data can only follow a full packet; a
  packet after a short one is a stride mismatch already. So a block that ends
  with a short packet completes as sent, whatever its geometry says. This is
  what protects a camera whose blocks are smaller than they claim for a reason
  we do not know, such as compression under a plain format's code, or one
  interlaced field under the frame's height: it is refused only for a block
  whose data fills its last packet exactly, or that has no data at all.
- **Payload type.** A plain image only: with chunks (`0x4001`, `0x0005`) the
  image is one part of the block. The Manta G-125B's chunk blocks and the
  Micro-Epsilon scanner's profiles are of these types.
- **Format.** Only one `viva-pfnc` names, so no vendor code and no code whose
  depth is all we know; and not event data, whose leader fields are not
  geometry (a captured LUCID TRT009S-E block: Size Y 64,000 in the leader and
  824 in the trailer, whose packet id counts one data packet).
- **Height.** The trailer's Size Y, which is what a variable-height frame
  delivered. At 0, where a camera does not fill it or the trailer is too short
  to hold it, a full frame and a short one look alike. Above the leader's
  height, one of the two is wrong and nothing says which. Neither is checked.
- **Bytes.** ⌈pixels × bits / 8⌉, with no padding and no completed packing
  group. The Manta declares no padding at an odd width in `Mono12Packed` and
  leaves the last group unfinished; whether a camera that declares padding
  sends it after the last line, or counts the group into the line, is open
  (PX-05). The cost: where padding fills whole packets, their loss under a low
  trailer is not noticed.
- **`PayloadSize`.** An image larger than it is not what the camera says it
  sends; without it, one larger than the 256 MiB estimate cap cannot be
  assembled.

What remains is a camera that sends a plain image in a format we name, reports
a Size Y it did not deliver, and fills its last packet exactly. Its frame is
incomplete, and the log says so once and asks for a report (backlog SR-36).

**2026-12-26 amendment (SR-35, #255):** 0.14.0 accepted an empty data packet
only where the packets before it held all the bytes announced, by the leader's
geometry or `PayloadSize`. A block that delivers less, such as a variable-height
frame or event data, was incomplete if it ended with one (Codex review of
#268). No camera has been seen to end a block so; what follows is reasoning.

**The rule.** An empty data packet is never an arrival. Once the trailer is in,
a block whose last data packet came empty is whole without it, unless a plain
image has pixels there (`BlockInFlight::last_needed`). That is judged when
everything else is in, so the order of arrival does not matter. Completion, the
missing count and the expected size use this one answer.

- **A plain image** has pixels there if the full packets before the empty one do
  not hold it. Its lines are the trailer's Size Y, with the certainty rules of
  SR-36. Where Size Y is 0 or above the leader's height, the leader's height is
  used: the one frame suspected of this fault was a plain `Mono16` image, we do
  not know what a Blackfly S writes in Size Y, and 0.14.0 was as strict. Without
  an empty packet such a block still completes at the trailer's count.
- **Any other block** *(superseded by the 2026-12-28 amendment: it is
  incomplete)* (event data, chunks, vendor and unnamed formats, an image
  above `PayloadSize`) has no size to hold the packet against. Refusing it would
  cost a camera that ends its blocks this way every such frame; accepting it
  wrongly costs what it did before #256. So it is accepted, but not before
  resend had its chance: with resend on, the packet is asked for like any other,
  and its data is used if it comes. The block is held only while resend can
  still bring it (`ResendState::may_bring`): it completes as soon as the camera
  sends the packet empty again or refuses it, or when the last request has had
  its time or the budget is spent. The price for such a camera is a round trip
  per block, or about 60 ms with the default retries if it never answers; the
  block timeout still bounds it. With resend off the block completes at once.

An empty packet accepted without a known size is still counted in
`packets_ignored_malformed`, so a complete frame that lacks data leaves a trace.

**2026-12-26 amendment (#260):** ask for packets lost at the end of a block, the
trailer included. Originally nothing did, as nothing after them in the block
says that they are missing, and the frame ended as `TrailerMissing`. A block now
counts as sent once its last data packet is in, or a newer block has started, and
it has been quiet for the resend delay; or once its data has stopped for half the
block timeout. In the newest block a leader alone does not count, as some cameras
send it early, and the blocks before a restarted acquisition are left alone. What
is then missing up to the trailer becomes a gap like any other.

A short last packet shows where the block ends (SR-36). Without one, the
leader's geometry does for a plain image, and `PayloadSize` for one with chunks
or without its leader. An empty packet right after the data moves the trailer
one further (SR-35). A gap that the budget does not cover is not opened: if the
camera had only paused, asking for the rest of the block would leave nothing for
a packet lost later. The block then counts in `resend_budget_spent` if it closes
without its trailer.

A request for an older block, whichever of its packets it is for, waits until the
newest block is as old as the resend delay (2 ms), or half as old as the time
between the last two blocks if that is less: at more than 500 blocks a second the
newest is never 2 ms old. Nor does it wait once the newest block's trailer is in, as
the receive thread may not look again before the next one starts: it only does when a
packet arrives, or after 5 ms. A camera that is just starting a block does not take a
request well: on a BFS-PGE-120S4M (firmware 2209.0.185.0), 57 of 65 requests that
arrived within half a millisecond of a leader made it leave out that block's first
packet, and in 5 of those 57 blocks the pixels from the middle on were the wrong
ones, with every packet there and no error status. With 226 requests sent 0.5 to
5 ms after the leader, neither happened. On a BFS-PGE-31S4M, 112 requests in the
same half millisecond did no harm.

The wait does not shift the tries that follow: each is due 20 ms after the one
before it was due, not after it went out. Two Blackfly S cameras that sent frames
of 20 ms without a pause, with 40% of nine packets near each frame's end dropped,
also when sent again, completed 75% of their frames before this rule and 66% with a
wait that did shift them: the third request came after the frame had been closed
to make room.

The end is asked for later than other packets. So that complete frames behind it
do not wait longer for a camera that no longer has it, a final refusal does not
keep a block open any more.

Measured on two FLIR Blackfly S cameras (BFS-PGE-31S4M, firmware 2201.0.192.0)
that ran freely while the host's firewall dropped 20% of the trailers: 569 of
578 frames were complete, against 451 of 581 without this rule. The cameras send a
trailer again when asked.

**2026-12-28 amendment (SR-35, #255):** an empty packet stands for lost data
unless the block's size proves otherwise. The amendment above took it for the end
of any block whose size nothing gives; that was never released.

*Reported* ([#255](https://github.com/VitalyVorobyev/viva-genicam/issues/255#issuecomment-8154409599)),
for two FLIR BFS-PGE-31S4M cameras with firmware 2201.0.192.0: while the camera
sends a packet again, it sometimes skips the frame's own next packet and sends an
empty one instead, about once in 550 to 900 packets sent again. In all 95 cases
examined, a packet with data had been skipped; the camera sends it only if asked.
Mostly the empty packet has the id of an earlier one, in 13 cases that of the
skipped one. If that is the last of the frame, 0.13.2 called the frame complete
with 609,552 of its 614,400 bytes, the frame first reported. With 0.14.0 none of
579,938 acquisitions that lost packets came out complete but short.

Chunks were off in those cases. With chunks on (payload type `0x0005`) the same
cameras [did the same](https://github.com/VitalyVorobyev/viva-genicam/issues/255#issuecomment-8158763987):
162 empty packets among 103,941 sent again, each in place of a skipped packet
with data. 143 had the id of an earlier packet, 17 that of the skipped one and 2
that of the one after it. Twice the skipped packet was the last of the frame. All
10,198 complete frames had their whole image and chunks, but no empty packet had
the id of a frame's last packet, so the case below was not reached on hardware.

**The rule.** The block can do without an empty last packet only where the full
packets before it hold all of its data (`BlockInFlight::last_needed`):

- **A plain image**: as above.
- **Any other block**: all the bytes announced, as in 0.14.0. That is
  `PayloadSize` with chunks, unless it is smaller than the leader's image and so
  stale; else the leader's geometry.
- **Where neither is known**, never.

Otherwise the packet is a gap like any other. Resend asks for it, and only its
data closes it: a refusal, another empty packet or the end of the requests leaves
the block `Incomplete`. The cost falls on a camera that does end a block of
unknown size with an empty packet. None has been seen (backlog SR-35), its frames
would be marked `Incomplete` rather than silently short, and 0.14.0 treats them
the same way.

**2026-12-28 amendment (#278):** ask for a leader only while the camera should still
have its block. Two FLIR Blackfly S models stop sending when they are asked for the
leader of a block that they no longer have. A new acquisition or stream does not bring
them back, only closing the stream channel (`GevSCPHostPort` 0) or the connection does.
For a data packet or a trailer of such a block they answer `PACKET_UNAVAILABLE`
(0x800C). One request is enough, without any loss: 9 of 9 runs.

A BFS-PGE-31S4M (firmware 2201.0.192.0) has room for 16 blocks, a BFS-PGE-120S4M
(firmware 2209.0.185.0) for 4, those still to be sent included. While a camera takes
pictures as fast as it can send them, each packet sent again puts it further behind.
Once all of its room is taken, a block is gone as soon as it has been sent. The second
request for its leader, 20 ms after the first, then came while the next block was
under way: with 10% of the stream packets dropped, repeated ones too, two BFS-PGE-31S4M
stopped 14 times in 5,653 blocks.

So a leader is asked for while the camera sends the first half of its block and has at
least 10 ms to go. These are for the answer. A camera answers one request after the other,
so no more than 4 other packets may be asked for and still to come. With up to 4 waiting,
the two BFS-PGE-31S4M answered 99% of the requests within 5 ms while they were sending at
45 MB/s, and the slowest of 247,000 answers took 11 ms. Other cameras may need more. An
earlier form did not look at what was waiting. At full speed and with 10% loss, the
cameras then stopped 15 times in 1,979 blocks of 960x720, which last 13 ms.

The leader is also asked for in a pause, once nothing has come for 5 ms after the end of
the block, if the camera had made such a pause before the block too, or if it is the
first of the stream: then it had nothing left to send, and has room. Without that
condition, a run of lost packets right after a block looks like a pause. With 10 ms of
them after one block in five, the two cameras then stopped 4 times in 5,852 blocks, and
35 times in 4,050 with larger limits. With both conditions they did not stop in these
tests.

100 ms after the last packet, or once a newer block has started, the leader is given up.
All of this is decided only when everything that has arrived was read. An earlier form
decided after each packet. With both cameras at full speed, more than their link carries,
the receive thread fell behind at times and took the camera for slower than it was. The
cameras then stopped 7 times in 20 seconds.

The price, for every camera: with less than 5 ms between the blocks, a lost leader is
asked for at most once if a block takes 12 to 44 ms, and not at all if it takes less. With
pauses between them, a block of less than 12 ms stays incomplete if its first data packet
is lost with the leader, because then it is not clear that there was a pause.

**2026-12-29 amendment (SR-39, #275):** a stream sends the camera at most 24 resend
requests at a time, apart from two cases below. With larger limits than the defaults, heavy
loss could send a camera more than it takes. A Basler acA4024-8gm (firmware V2.1-0) stops
answering, until it is reset, when about 130 of them wait: after 125 in a row it went on,
after 135 it did not. A BFS-PGE-120S4M (firmware 2209.0.185.0) takes about 32 and drops the
rest.

The stream keeps a list of the requests that are not answered yet (`Unanswered`). A
BFS-PGE-31S4M, a BFS-PGE-120S4M and the Basler answer them in the order they were sent. So
an answer to one of them, or a refusal, also settles all before it, whether their answers
came or were lost. While 24 are on the list, the next ones wait, for all blocks of the
stream together. A request for several packets in a row counts as one.

A FLIR Blackfly S marks the packets it sends again (`PACKET_RESEND`, 0x0100). Once a camera
has marked one, a packet without the mark settles nothing: it is only late. The Basler
marks none. There every packet that was asked for passes for an answer, also one that is
only late. All requests before it then count as answered, and the camera can get more
than 24.

After 50 ms without an answer one more request goes out, to see whether the camera answers
again. The others stay on the list: where nothing gets through for a while, the camera may
still have every one of them. So a camera that answers nothing gets 20 requests a second
for as long as packets are missing. The list keeps the last 96.

Waiting does not hold a silent block open. Once the time for all requests for a packet
would have been over without the wait, no more are sent for it. The last one sent still
gets its time to be answered, so a block can close later than before by up to the time
between two requests.

Measured on the Basler, with frames of 2048x1536 at 40 MB/s, 40% of all packets dropped,
repeated ones too, and the limits of the example in the user guide (a budget of 1, ten
requests, 40 ms apart), 25 seconds a run: without this rule it stopped answering in 5 of 6
runs, with it in none of 6. With 40 requests, 5 ms apart, and 90% dropped it was 2 of 2 and
none of 2. Complete were 64 of 460 frames with it and 54 of 666 without in the first case,
and none in the second. With the default limits we saw no difference: of the frames of
640x480 from two BFS-PGE-31S4M, with 10% dropped, 10,337 of 10,581 were complete without
the rule and 10,344 of 10,584 with it.

**2026-12-29 amendment (SR-40, #278):** opening a stream closes the camera's stream channel
first: `GevSCPHostPort` gets 0, then `GevSCDA` and the new port. Until now nothing ever
wrote that 0. So a Blackfly S that had stopped sending, as described above, stayed silent
in the next stream too. On two BFS-PGE-31S4M and a BFS-PGE-120S4M we asked for a leader
that was gone, 24 times with each version. The next stream brought frames 24 times with
this rule, and never without it.

It is done when a stream opens, not when one ends: in Rust, a `FrameStream` does not hold
the camera, so it cannot write a register then. A camera that refuses the 0 gets the new
destination all the same.

A multicast group is left alone, as other hosts may be receiving from it. When the channel
is closed while they take pictures, these cameras and a Basler acA4024-8gm send nothing
until the next `AcquisitionStart`. Without the 0, a new stream to the same group goes on at
once, and a second receiver misses nothing. To a single host the 0 makes no difference
there: without it, too, a new stream got at most one frame until the next
`AcquisitionStart`.

Opening a stream takes one register write longer: about 1.5 ms on the Blackfly S, 3.6 ms on
the Basler. All four cameras now start each unicast stream with block 1. Before, they went
on counting from the last one.

**2026-12-30 amendment (SR-37, #284):** while the camera is sending a block, a data packet
that it marks as sent again (`PACKET_RESEND`, 0x0100) is held back. A FLIR Blackfly S spoils
some of these packets: from some byte on they hold filler. The id and the status are right,
and most often the length. So the engine cannot see it, and the block was reported complete.
One that is cut short was refused already, unless it was the last of its block, and that
block stayed incomplete.

It happens where a block ends. With 10% of the packets dropped, every packet that came
again was compared with the camera's test pattern:

| When the packet came | Wrong, two BFS-PGE-31S4M (firmware 2201.0.192.0) | Wrong, BFS-PGE-120S4M (firmware 2209.0.185.0) |
|---|---|---|
| right after the last data packet of a block, where the trailer belongs | 541 of 541 | 3 of 3 |
| any other place, and the next new packet was the trailer or of the next block | 11 of 740 | 0 of 8 |
| any other place, and the next new packet had more data of that block | 0 of 159,479 | 0 of 3,948 |
| after the trailer | 0 of 23,424 | 0 of 1,755 |

The block here is the one that the camera was sending at that moment. The packet itself can
belong to an older one. It is frequent only at a high data rate: of these 555 packets, 479 came
at a `DeviceLinkThroughputLimit` of 82.7 MB/s, 76 at 60 MB/s and none at 30 MB/s.

So while the newest block is being sent, a marked packet that was missing waits for the next
new one, which is sent for the first time, and that decides:

- If it has more data of the newest block, what was held back is good.
- If it is the trailer or belongs to the next block, what was held back is dropped, and
  asked for once more. The same happens if nothing comes for 5 ms, as the trailer may be
  lost. The next request counts against the limits like any other.

Of several marked packets in a row, only the first eight wait. In 24 recordings of a minute
each, with 10% of the packets dropped and nearly all at 60 or 82.7 MB/s, the first one
between the last data packet of a block and its trailer was wrong 1,394 of 1,415 times, the
second 12 of 405, the third 1 of 346 and a later one never (518). A few more wait because the
count starts too early where a new packet is lost.

What comes after the trailer, or after those 5 ms, is used at once, until the next block
starts.

It cannot notice every wrong packet:

- One that comes for the first time has no mark. A BFS-PGE-120S4M that gets a request
  right after a leader at times sends the wrong pixels for the rest of that block, and the
  engine avoids that moment (2026-12-26 amendment for #260).
- Where cameras send more than their link carries, more wrong packets look good: some come
  for the first time, also from a BFS-PGE-31S4M, and some have the mark but come in the
  middle of a block. With two BFS-PGE-31S4M that both sent at 82.7 MB/s over one 1 Gb/s
  link, with the limits of the example in the user guide and packets dropped on purpose,
  too, 0 of 2,409 complete blocks had wrong pixels with the rule and 26 of 2,671 without
  it. With an earlier form of the rule it was 1 of 1,607.
- One that comes after a trailer is used. In about a day of recordings at 30 MB/s, among
  more than 40 million packets that were sent again, we found six wrong ones there, each
  right before the leader of the next block. An earlier form held back what came after a
  trailer for 1 ms. But then more blocks stayed incomplete if they were short and followed
  each other closely: with a BFS-PGE-31S4M at 369 blocks of 640x128 a second and 2% of the
  packets dropped, it was 4.7% with that wait, 3.0% without it and 2.7% without the rule.
- A stream that does not ask for lost packets itself uses all that come.

Measured with 10% of all packets dropped, repeated ones too, streams of six blocks of
640x480 `Mono16` at 82.7 MB/s and the default limits: on the two BFS-PGE-31S4M, 157 of
6,837 complete blocks had wrong pixels without the rule and 0 of 7,019 with it; on the
BFS-PGE-120S4M 4 of 1,039 and 0 of 1,037. On the BFS-PGE-31S4M, 6,837 of 14,850 blocks
were complete without it and 7,019 of 14,862 with it.

The price: the rule also drops good packets, and the next request counts against the
limits. With one block per trigger, on the two BFS-PGE-31S4M, 3.5% of 9,000 blocks stayed
incomplete instead of 2.5%; at 30 MB/s there was no such difference. Still, more of all
blocks were right with it: 96.7% instead of 95.3% in the 5,400 whose pixels we compared.
Where the two cameras sent more than their link carries, fewer were: 11.1% instead of
12.4%. A camera that does not mark what it sends again, such as a Basler acA4024-8gm, is
not affected.

**2027-01-01 amendment (#278):** a stream can be told which image the camera sends
(`FrameStream::set_image`, `image=` in Python). A block is then complete without its
leader. Since the amendment of 2026-12-28, a lost leader is asked for only while the camera
should still have its block, and otherwise the block stays incomplete although all of its
pixels are there. An application that has just set up the camera knows what the leader
says: width, height and pixel format. Only the time is missing, so such a frame has no
`ts_dev` and no `ts_host`.

- The application says it, the engine does not take it from the registers or from the
  blocks before. So a frame without a timestamp only comes to somebody who asked for it.
- The leader is never asked for then. So a Blackfly S can't be stopped by such a request.
  But the time of a frame is lost with it, also where it could have been asked for.
- Without its leader, a block counts as that image only if its trailer says it is an
  image without chunks, if the trailer's Size Y is the height (or 0, where a camera does
  not say it), and if just the bytes of that image came. So a wrong size does not pass.
  Two mistakes do, until the next leader comes: another format with as many bits, and,
  where the trailer does not say the height, width and height that are exchanged. Where a
  line of packed pixels ends inside a byte, the sizes by all three ways to round up are
  accepted (by line, by image, by group of pixels).
- So this is for blocks of one size. A camera that cuts images short, such as a line-scan
  camera, had better not be told: its short blocks stay incomplete without their leaders,
  and these are not asked for.
- Every leader that comes is compared, also one that is late. If one says something else,
  what the application said counts for no block any more, those in flight included, and the
  log says so. A leader whose status reports an error is not used, as before, and counts as
  lost.

Measured on two BFS-PGE-31S4M with 10% of all packets dropped, repeated ones too. At
400x300 `Mono8` and 14.5 MB/s, without a pause, a block takes 8 ms and its leader is
never asked for: 18,026 of 21,571 blocks were complete with the image told and 16,215 of
21,570 without. At 640x480 and 25 blocks per second, with a budget of 1 and 40 requests
10 ms apart, 2,242 of 2,242 were complete and 2,219 of 2,238, and the other 19 lacked
only their leader. Where a block takes longer (400x300 `Mono16`, 17 ms), its leader can
be asked for once, and there was little difference: 8,692 of 10,688 and 8,559 of 10,686.
With every leader dropped, 720 of 720 blocks of four cameras were complete (these two, a
BFS-PGE-120S4M and a Basler acA4024-8gm).
