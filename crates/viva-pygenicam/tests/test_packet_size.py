"""The packet size a stream got, and the path probe turned off.

The fake drops every stream packet above ``PATH_CEILING`` bytes, as a network
path narrower than both ends does (#112). A stream that asks for more is
probed down to the ceiling; one opened with ``probe=False`` keeps the size it
asked for. Both are checked on the camera's register too.
"""

from __future__ import annotations

import struct
from concurrent.futures import ThreadPoolExecutor
from typing import Iterator

import pytest

import viva_genicam as vg
from viva_genicam.testing import FakeGigeCamera

PATH_CEILING = 4000
REQUESTED = 4096
GEV_SCPS_PACKET_SIZE = 0x0D04  # stream channel 0; the size is the low 16 bits


def u32(data: bytes) -> int:
    return struct.unpack(">I", data)[0]


@pytest.fixture(scope="module")
def narrow_path() -> Iterator[FakeGigeCamera]:
    with FakeGigeCamera(width=320, height=240, fps=15, max_on_wire=PATH_CEILING) as fake:
        yield fake


def test_a_stream_reports_the_size_the_probe_negotiated(narrow_path):
    cam = vg.connect_gige(narrow_path.device_info())
    try:
        with cam.stream(packet_size=REQUESTED) as frames:
            assert frames.packet_size == PATH_CEILING
            assert u32(narrow_path.peek(GEV_SCPS_PACKET_SIZE, 4)) & 0xFFFF == PATH_CEILING
            assert frames.next_frame(timeout_ms=5000) is not None
    finally:
        cam.close()


def test_probe_false_keeps_the_requested_size(narrow_path):
    cam = vg.connect_gige(narrow_path.device_info())
    try:
        with cam.stream(packet_size=REQUESTED, probe=False) as frames:
            assert frames.packet_size == REQUESTED
            assert u32(narrow_path.peek(GEV_SCPS_PACKET_SIZE, 4)) & 0xFFFF == REQUESTED
    finally:
        cam.close()


def test_packet_size_reads_while_another_thread_waits_for_a_frame(narrow_path):
    cam = vg.connect_gige(narrow_path.device_info())
    cam.enable_trigger("FrameStart", "Software")
    try:
        with cam.stream(packet_size=1500) as frames, ThreadPoolExecutor(1) as pool:
            waiting = pool.submit(frames.next_frame, timeout_ms=1000)
            reads = 0
            while not waiting.done():
                assert frames.packet_size == 1500
                reads += 1
            assert reads > 1, "a read must not wait for the frame"
            with pytest.raises(vg.TransportError):
                waiting.result()
    finally:
        cam.disable_trigger("FrameStart")
        cam.close()
