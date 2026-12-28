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

### Fixed

- **The default block timeout no longer cuts short the requests for lost
  packets.** A frame closed 100 ms after its last packet, so of ten requests 40 ms
  apart only three were made. With the default limits nothing changes, and a
  timeout set with `FrameStream::set_block_timeout` holds as before ([#275]).
- **A feature over a locked node reports itself read-only.** A Basler
  acA1600-20gm's `ExposureTimeAbs` showed `RW` while `ExposureTimeRaw`, which it
  writes through, was locked and refused the write. A saved configuration
  leaves such a feature out, as it does one with a lock of its own ([#269]).
- **A feature whose index selects an unavailable or locked node says so.** It
  reported itself available and `RW`, and the write was refused ([#269]).
- **A `<Float>` or `<String>` whose value depends on itself is an error.**
  Reading one in a malformed document, or writing such a `<String>`, overflowed
  the stack and ended the process ([#269]).
- **A GigE frame that ends with an empty data packet is complete again when it
  carries less than announced**, such as a variable-height frame or event data;
  0.14.0 reported it incomplete. An image that lacks pixels there is still
  incomplete, and the packet is asked for again with resend on ([#269]).

[#269]: https://github.com/VitalyVorobyev/viva-genicam/pull/269
[#275]: https://github.com/VitalyVorobyev/viva-genicam/pull/275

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
