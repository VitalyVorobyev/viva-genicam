# Changelog

All notable changes to this project are documented here. The format is based on
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and this project adheres to
[Semantic Versioning](https://semver.org/spec/v2.0.0.html).

Changes that are merged but not yet released are listed under **Unreleased**
below. Each release series has its own file in [`changelog/`](changelog/); a
release opens with what to read before upgrading.

## [Unreleased]

### Added

- **Python: the limits on asking for lost packets.** `stream()` takes
  `resend_budget`, `resend_max_requests` and `resend_retry_ms`, which only Rust
  could set. With larger ones, frames survive a moment in which several cameras
  overload one link. The defaults are unchanged ([#275]).

### Changed

- **`Mono10p` and `Mono12p` images, and their Bayer counterparts, unpack two to
  six times faster.** A 2048 × 1536 image in `Mono12p` takes 2 ms instead of 7
  ([#276]).

### Fixed

- **The default block timeout no longer cuts short the requests for lost
  packets.** A frame closed 100 ms after its last packet, so of ten requests 40 ms
  apart only three were made. With the default limits only a frame that lost its
  end can stay open longer, until its third request has had 20 ms. A timeout set
  with `FrameStream::set_block_timeout` holds as before ([#275]).
- **A stream sends the camera at most 24 resend requests at a time**, and the next
  one when an answer has come, or after 50 ms without any. A Basler acA4024-8gm
  stops answering them, until it is reset, when about 130 wait. With larger limits
  than the defaults and heavy loss that happened ([#282]).
- **A float over an integer with an increment goes to the nearest step.** A
  Basler acA4024-8gm refused an `ExposureTimeAbs` of 1000 us, as the
  `ExposureTimeRaw` it writes through takes 35 us and every 35 us more. It is
  now set to 1015 us, as by pylon. A write to the integer itself still has to
  be on a step ([#274]).
- **A feature over a locked node reports itself read-only.** A Basler
  acA1600-20gm's `ExposureTimeAbs` showed `RW` while `ExposureTimeRaw`, which it
  writes through, was locked and refused the write. A saved configuration
  leaves such a feature out, as it does one with a lock of its own ([#269]).
- **A feature whose index selects an unavailable or locked node says so.** It
  reported itself available and `RW`, and the write was refused ([#269]).
- **A `<Float>` or `<String>` whose value depends on itself is an error.**
  Reading one in a malformed document, or writing such a `<String>`, overflowed
  the stack and ended the process ([#269]).
- **A GigE image with fewer lines than announced is complete again when it ends
  with an empty data packet.** 0.14.0 reported it incomplete. The trailer must
  give the number of lines. Where the size of a frame is not known, an empty
  packet still counts as lost data, as in 0.14.0 ([#269]).
- **A lost leader is asked for only while the camera should still have its
  frame**: early in the frame, or after it if the camera makes pauses between
  its frames. A FLIR Blackfly S stops sending when it is asked for the leader of a
  frame that it no longer has ([#278]).
- **A camera that has stopped sending in this way sends again in the next
  stream.** Opening one now closes the camera's stream channel first, unless it is
  multicast. Its first frame then has the number 1, also on cameras that counted on.
  A camera that is already taking pictures needs another `AcquisitionStart`, which
  the cameras tried needed before, too ([#283]).
- **Packets lost at the end of a frame are asked for again**, the trailer
  included. Nothing after them in the frame showed that they were missing, so
  it ended as `TrailerMissing` without a request ([#272]).
- **Most of the packets that a FLIR Blackfly S sends again with wrong bytes are no
  longer used.** A frame with such a packet counted as complete, with wrong pixels.
  They come right before the end of a frame. So while a frame is being sent, a packet
  that the camera marks as sent again now waits until more data of that frame have
  come. If the frame ends instead, the packet is dropped, counted in
  `packets_ignored_untrusted`, and asked for once more if the limits allow ([#286]).
- **The packet-size probe settles on a multiple of 4 bytes.** It could end at a
  size such as 6639, for example when a test packet was lost. A FLIR Blackfly S
  then sends shifted image data once it has sent a packet again, and the frame
  was reported complete. The size taken from the interface's MTU is rounded down
  in the same way ([#273]).

[#269]: https://github.com/VitalyVorobyev/viva-genicam/pull/269
[#272]: https://github.com/VitalyVorobyev/viva-genicam/pull/272
[#273]: https://github.com/VitalyVorobyev/viva-genicam/pull/273
[#274]: https://github.com/VitalyVorobyev/viva-genicam/pull/274
[#275]: https://github.com/VitalyVorobyev/viva-genicam/pull/275
[#276]: https://github.com/VitalyVorobyev/viva-genicam/pull/276
[#278]: https://github.com/VitalyVorobyev/viva-genicam/issues/278
[#282]: https://github.com/VitalyVorobyev/viva-genicam/pull/282
[#283]: https://github.com/VitalyVorobyev/viva-genicam/pull/283
[#286]: https://github.com/VitalyVorobyev/viva-genicam/pull/286

## Releases

| Series | Releases | File |
|--------|----------|------|
| 0.14 | 0.14.0 (2026-12-26) | [changelog/0.14.md](changelog/0.14.md) |
| 0.13 | 0.13.2 (2026-12-25), 0.13.1 (2026-12-07), 0.13.0 (2026-12-04) | [changelog/0.13.md](changelog/0.13.md) |
| 0.12 | 0.12.0 (2026-11-14) | [changelog/0.12.md](changelog/0.12.md) |
| 0.11 | 0.11.0 (2026-10-30) | [changelog/0.11.md](changelog/0.11.md) |
| 0.10 | 0.10.0 (2026-10-17) | [changelog/0.10.md](changelog/0.10.md) |
| 0.9 | 0.9.0 (2026-10-13) | [changelog/0.9.md](changelog/0.9.md) |
| 0.8 | 0.8.0 (2026-10-10) | [changelog/0.8.md](changelog/0.8.md) |
| 0.7 | 0.7.0 (2026-09-30) | [changelog/0.7.md](changelog/0.7.md) |
| 0.6 | 0.6.0 (2026-09-24) | [changelog/0.6.md](changelog/0.6.md) |
| 0.5 | 0.5.0 (2026-08-26) | [changelog/0.5.md](changelog/0.5.md) |
| 0.4 | 0.4.1 (2026-08-03), 0.4.0 (2026-07-31) | [changelog/0.4.md](changelog/0.4.md) |
| 0.3 | 0.3.1 (2026-07-31), 0.3.0 (2026-07-30) | [changelog/0.3.md](changelog/0.3.md) |
| 0.2 | 0.2.8 (2026-07-28), 0.2.7 (2026-07-28), 0.2.6 (2026-07-25), 0.2.5 (2026-04-15), 0.2.4 (2026-04-13), 0.2.3 (2026-04-12), 0.2.2 (2026-04-12), 0.2.1 (2026-04-12), 0.2.0 (2026-04-11) | [changelog/0.2.md](changelog/0.2.md) |
| 0.1 | 0.1.0 (2026-04-10) | [changelog/0.1.md](changelog/0.1.md) |

[Unreleased]: https://github.com/VitalyVorobyev/viva-genicam/compare/v0.14.0...HEAD
