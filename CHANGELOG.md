# Changelog

All notable changes to this project are documented here. The format is based on
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and this project adheres to
[Semantic Versioning](https://semver.org/spec/v2.0.0.html).

Changes that are merged but not yet released are listed under **Unreleased**
below. Each release series has its own file in [`changelog/`](changelog/); a
release opens with what to read before upgrading.

## [Unreleased]

### Fixed

- **zip 9.0.1 → 9.7.3 and url 2.5.8 → 2.5.9**, which clear RUSTSEC-2026-0548
  and RUSTSEC-2026-0592. The library reads XML archives with `ZipArchive`, not
  the affected `ZipStreamReader`; url arrives only through zenoh's WebSocket
  link, in `viva-service` and Viva Studio. The release archives, wheels and
  Studio bundles carry the patched versions from the next release ([#241]).
- **`viva-camctl report --usb` keeps the raw SBRM bytes a camera answers.**
  The report read the whole SBRM in one request; a FLIR Blackfly S
  BFS-U3-04S2M refused that with `INVALID_ADDRESS` (#191), so the report showed
  none of it. The SBRM and SIRM are now read register by register: a refused
  register shows as `??` and is named on a `… refused` line ([#242]).
- **Viva Studio notices a camera that stopped answering in about 5 s, not 7
  to 11.** Its own health check, run while holding control, waited for the
  device lock behind the keepalive's retries and then retried as long again;
  on the fake camera a pulled cable took 9.3 s to show while streaming. It
  now takes the keepalive's verdict, and probes on its own only while the
  device is free ([#245]).
- **The packet-size probe no longer takes a stray datagram for its test
  packet.** Any datagram that reached the stream socket while it waited
  counted as an answer, so a GVSP packet of an acquisition still running
  could pass a size the path does not carry, and the stream then lost every
  data packet. Only a datagram of the size asked for answers now ([#246]).
- **`viva-fake-gige` no longer starts an acquisition by itself.** An
  AcquisitionStart that reached the fake while it was finishing the previous
  acquisition made the next AcquisitionStop start a new one, streaming to the
  next host that configured the channel; `FakeGigeCamera` in Python is the
  same fake ([#246]).

### Added

- **`GigeRegisterIo::keepalive_unanswered` and `try_lock_device`.** The first
  counts the keepalive probes in a row a camera left unanswered, so an
  application can tell the camera is gone without sending a probe of its own;
  the second takes the device lock only if it is free ([#245]).
- **`StreamOptions::max_payload_size`.** A stream refuses a `PayloadSize`
  above it — 1 GiB by default (`DEFAULT_MAX_PAYLOAD_SIZE`) — with
  `GenicamError::PayloadTooLarge`, naming the value and the limit, before the
  stream channel is configured, instead of allocating every frame buffer at
  that size. A camera whose frames really are larger must raise it ([#246]).
- **`StreamStats::resend_budget_spent`** counts frames whose resend requests
  stopped at the budget (a quarter of their packets) with packets still
  missing, so a frame lost to the budget can be told from one lost to the
  camera. camctl's stream line (`budget_spent=`), Viva Studio's statistics,
  the Zenoh `StreamCounters` and Python's `StreamStats` show it ([#246]).

### Changed

- **`FakeGigeCamera.device_info()` returns as soon as the fake answers.** It
  asks the fake at its own address instead of broadcasting, which always
  waited out the whole `timeout_ms` (1.5 s by default). The signature and
  the result are unchanged ([#243]).

[#241]: https://github.com/VitalyVorobyev/viva-genicam/pull/241
[#242]: https://github.com/VitalyVorobyev/viva-genicam/pull/242
[#243]: https://github.com/VitalyVorobyev/viva-genicam/pull/243
[#245]: https://github.com/VitalyVorobyev/viva-genicam/pull/245
[#246]: https://github.com/VitalyVorobyev/viva-genicam/pull/246

## Releases

| Series | Releases | File |
|--------|----------|------|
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

[Unreleased]: https://github.com/VitalyVorobyev/viva-genicam/compare/v0.12.0...HEAD
