# Changelog

All notable changes to this project are documented here. The format is based on
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and this project adheres to
[Semantic Versioning](https://semver.org/spec/v2.0.0.html).

Changes that are merged but not yet released are listed under **Unreleased**
below. Each release series has its own file in [`changelog/`](changelog/); a
release opens with what to read before upgrading.

## [Unreleased]

### Added

- **`serial`, `user_name` and `version` on Python's `GigeDeviceInfo`.** The
  Rust `DeviceInfo` already carried them from the camera's discovery answer;
  Python now has them too, so a program can find a camera by its serial number
  without opening it. `FakeGigeCamera` has the values it reports as `SERIAL`,
  `USER_NAME` and `VERSION` ([#257]).
- **`StreamOptions::probe` and Python's `stream(probe=...)`.** The packet-size
  path probe can now be turned off for `Camera::open_stream` and from Python,
  as it already could on a `StreamBuilder`. A caller that sets a size its
  network is known to carry then asks the camera for no test packet and keeps
  that size ([#259]).
- **`FrameStream.packet_size` in Python** is the packet size the stream got,
  which is smaller than the size asked for when the camera clamps it or the
  probe lowers it ([#259]).
- **`FakeGigeCamera(max_on_wire=...)` in Python** drops stream packets larger
  than a size, as a network path narrower than both ends does ([#259]).
- **`vg.TimeoutError`, a `TransportError`, in Python.** A wait for a frame or
  an event that runs out raises it, so a caller can tell that from a stream
  that failed without matching the message. A GigE Vision camera that has gone
  away falls silent, so that is a `TimeoutError` too. `except
  vg.TransportError:` still catches both ([#258]).

### Fixed

- **A GVSP data packet that carries no data no longer completes a frame.**
  Taken as received, it passed for the block's short last packet, so a frame
  missing that packet's data was reported complete and `to_numpy()` failed on
  it. It now counts in `packets_ignored_malformed`, and with resend on the
  packet is asked for again ([#256]).
- **An image is no longer complete without its last packets when the GVSP
  trailer's packet id is too low.** The packets an uncompressed image still
  needs are now asked for again with resend on, and otherwise the frame is
  incomplete ([#NNN]).
- **A GigE stream no longer starts with frames sent before it was open.** A
  camera still sending an earlier acquisition could fill the new stream's
  socket while it was being set up. The packet-size probe threw that away as a
  side effect, but it does not run for a size of 1500 bytes or less ([#259]).
- **A string longer than its register is refused.** `set_string` returns
  `InvalidText` and writes nothing, where it wrote the first bytes that fit
  ([#266]).
- **A `<Float>`'s `<Inc>` and `<pInc>` are read.** `FeatureState::range` reports
  the increment, and `Node::inc` returns it; it is not verified on writing
  (§2.8.9). `NodeDecl::Float` and `FloatNode` gain `inc` and `p_inc`
  ([#265]).
- **A `<StructEntry>` honours `<pIsImplemented>`, `<pIsAvailable>` and
  `<pIsLocked>`.** Its own, else its `<StructReg>`'s (§2.8.6): they were read
  past, so an unavailable entry reported itself available and accepted writes
  ([#262]).
- **A feature over a register the device reports unavailable is unavailable.**
  `is_implemented` and `is_available` also evaluate the predicates of each node
  the feature takes its value from through `<pValue>`, so `feature_state` no
  longer reports it available; a write to it was refused before, too ([#264]).
- **An `<Enumeration>` can be a `<pIndex>`, `<pAddress>` or `<pLength>`
  provider.** The reference was refused as "an Enumeration, not an Integer";
  its integer value is now read, as in a formula ([#263]).
- **A feature over an `<Enumeration>` can be read and written.** A `<Boolean>`
  or `<Enumeration>` whose `<pValue>` names one was refused as "an Enumeration,
  not an Integer", as `VCDTriggerEnable` is on The Imaging Source's DMK
  33GP2000e and 33GX174; reading it now gives the current entry's value, and
  writing it, or an `<Integer>` over one, selects the entry with that value
  ([#267]).
- **An `<Enumeration>` or `<Integer>` whose value depends on itself is an
  error.** Reading one in a malformed document panicked or overflowed the stack
  ([#267]).
- **A write to a node with `<pValueCopy>` targets reaches them.** `set_integer`,
  `set_float`, `set_enum` and `set_bool` write the `<pValue>` and each target in
  the order the document gives them (GenICam Standard v2.1.1 §2.8.5), a target
  taking the value as its own kind. The first write that fails ends the
  sequence, and copies that lead back to a node being written are an error.
  `NodeMap::invalidated_by` includes the targets. `NodeMeta` gains
  `value_copies` and `copies_before_value` ([#261]).
- **A `<Converter>` or `<IntConverter>` whose `<pValue>` is an `<Enumeration>`
  or a `<Converter>` can be written.** The write failed with a type error; an
  enumeration now takes the entry with the converted value ([#261]).

[#256]: https://github.com/VitalyVorobyev/viva-genicam/pull/256
[#257]: https://github.com/VitalyVorobyev/viva-genicam/pull/257
[#258]: https://github.com/VitalyVorobyev/viva-genicam/pull/258
[#259]: https://github.com/VitalyVorobyev/viva-genicam/pull/259
[#261]: https://github.com/VitalyVorobyev/viva-genicam/pull/261
[#262]: https://github.com/VitalyVorobyev/viva-genicam/pull/262
[#263]: https://github.com/VitalyVorobyev/viva-genicam/pull/263
[#264]: https://github.com/VitalyVorobyev/viva-genicam/pull/264
[#265]: https://github.com/VitalyVorobyev/viva-genicam/pull/265
[#266]: https://github.com/VitalyVorobyev/viva-genicam/pull/266
[#267]: https://github.com/VitalyVorobyev/viva-genicam/pull/267
[#NNN]: https://github.com/VitalyVorobyev/viva-genicam/pull/NNN

## Releases

| Series | Releases | File |
|--------|----------|------|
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

[Unreleased]: https://github.com/VitalyVorobyev/viva-genicam/compare/v0.13.2...HEAD
