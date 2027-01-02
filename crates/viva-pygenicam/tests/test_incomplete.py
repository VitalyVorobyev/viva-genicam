"""Frames that lost packets: counted always, handed out when asked (PY-03).

The fake never sends packet 3 of block 2 and does not resend, so block 2 can
only close incomplete — by the fake's doing, not the receiver's.
"""

from __future__ import annotations

import pytest

import viva_genicam as vg
from viva_genicam.testing import FakeGigeCamera

DROPPED_BLOCK = 2


def frames_up_to(cam: vg.Camera, last_block: int, **stream_args) -> tuple[list[vg.Frame], vg.StreamStats]:
    got: list[vg.Frame] = []
    with cam.stream(packet_size=1500, resend=False, **stream_args) as frames:
        # Bounded: a stream whose block ids never reach `last_block` fails
        # below rather than hanging here.
        while len(got) < 20 and (not got or got[-1].block_id < last_block):
            got.append(frames.next_frame(timeout_ms=5000))
        stats = frames.stats()
    return got, stats


def test_an_incomplete_frame_is_delivered_when_asked_for():
    with FakeGigeCamera(fps=20, packet_resend=False, drop_packets=[(DROPPED_BLOCK, 3)]) as fake:
        cam = vg.connect_gige(fake.device_info())
        got, stats = frames_up_to(cam, DROPPED_BLOCK + 1, deliver_incomplete=True)
        cam.close()
    damaged = [f for f in got if f.block_id == DROPPED_BLOCK]
    assert len(damaged) == 1
    frame = damaged[0]
    assert frame.status is vg.FrameStatus.INCOMPLETE
    assert not frame.is_complete
    assert frame.missing_packets == 1
    assert all(f.status is vg.FrameStatus.COMPLETE for f in got if f.block_id != DROPPED_BLOCK)
    assert stats.frames_incomplete == 1
    assert stats.packets_missing == 1


def test_an_incomplete_frame_is_counted_but_not_delivered_by_default():
    with FakeGigeCamera(fps=20, packet_resend=False, drop_packets=[(DROPPED_BLOCK, 3)]) as fake:
        cam = vg.connect_gige(fake.device_info())
        got, stats = frames_up_to(cam, DROPPED_BLOCK + 1)
        cam.close()
    assert DROPPED_BLOCK not in [f.block_id for f in got]
    assert stats.frames_incomplete == 1
    assert stats.frames_lost >= 1


@pytest.mark.parametrize(("budget", "whole"), [({}, False), ({"resend_budget": 1.0}, True)])
def test_a_frame_that_lost_more_than_a_quarter_needs_a_larger_budget(budget, whole):
    """The fake's 640x480 frame is 210 packets of 1500 bytes. Sixty lost in a
    row are more than the quarter that is asked for again by default; this
    fake sends them again when asked."""
    burst = [(DROPPED_BLOCK, packet) for packet in range(100, 160)]
    with FakeGigeCamera(fps=20, drop_packets=burst) as fake:
        cam = vg.connect_gige(fake.device_info())
        with cam.stream(packet_size=1500, deliver_incomplete=True, **budget) as frames:
            got = [frames.next_frame(timeout_ms=5000) for _ in range(3)]
            stats = frames.stats()
        cam.close()
    frame = next(f for f in got if f.block_id == DROPPED_BLOCK)
    assert frame.is_complete is whole
    assert stats.resend_recovered == (60 if whole else 0)
    assert stats.resend_budget_spent == (0 if whole else 1)


@pytest.mark.parametrize(
    ("image", "whole"),
    [(None, False), ((640, 480, "Mono8"), True), ((640, 480, "BayerRG8"), False)],
)
def test_a_frame_without_its_leader_is_complete_if_its_image_is_known(image, whole):
    """Only the leader of block 2 is lost, and this fake does not resend. The
    leader of block 1 contradicts a wrong image, which then counts no more."""
    with FakeGigeCamera(fps=20, packet_resend=False, drop_packets=[(DROPPED_BLOCK, 0)]) as fake:
        cam = vg.connect_gige(fake.device_info())
        got, _ = frames_up_to(cam, DROPPED_BLOCK + 1, deliver_incomplete=True, image=image)
        cam.close()
    frame = next(f for f in got if f.block_id == DROPPED_BLOCK)
    assert frame.is_complete is whole
    assert frame.ts_dev is None
    if whole:
        assert (frame.width, frame.height, frame.pixel_format) == image
        assert frame.to_numpy().shape == (480, 640)
    assert all(f.is_complete and f.ts_dev is not None for f in got if f is not frame)


@pytest.mark.parametrize(
    ("option", "value", "says"),
    [
        ("resend_budget", -0.1, "from 0 to 1"),
        ("resend_budget", 1.1, "from 0 to 1"),
        ("resend_budget", float("nan"), "from 0 to 1"),
        ("resend_max_requests", 0, "at least 1"),
        ("resend_retry_ms", -1.0, "resend_retry_ms"),
        ("resend_retry_ms", float("inf"), "resend_retry_ms"),
        ("image", (640, 480, "Mono9"), "is not the name of a pixel format"),
    ],
)
def test_a_stream_option_that_makes_no_sense_is_refused(option, value, says):
    with FakeGigeCamera() as fake:
        cam = vg.connect_gige(fake.device_info())
        with pytest.raises(vg.ParseError, match=says):
            cam.stream(packet_size=1500, **{option: value})
        cam.close()
