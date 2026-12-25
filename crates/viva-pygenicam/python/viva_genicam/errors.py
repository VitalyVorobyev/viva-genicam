"""Exception hierarchy for viva-genicam.

All exceptions raised by the native extension subclass ``GenicamError``.
They are defined on the Rust side and re-exported here so users can do
``except vg.TransportError:`` without reaching into ``_native``.

``TimeoutError`` is a ``TransportError``: a wait for a frame or an event
that ran out. A GigE Vision camera that has gone away falls silent, so a
wait on it ends the same way. It is not Python's built-in ``TimeoutError``;
refer to it as ``vg.TimeoutError``.
"""

from __future__ import annotations

from . import _native

GenicamError = _native.GenicamError
GenApiError = _native.GenApiError
TransportError = _native.TransportError
TimeoutError = _native.TimeoutError
ParseError = _native.ParseError
MissingChunkFeatureError = _native.MissingChunkFeatureError
UnsupportedPixelFormatError = _native.UnsupportedPixelFormatError

__all__ = [
    "GenicamError",
    "GenApiError",
    "TransportError",
    "TimeoutError",
    "ParseError",
    "MissingChunkFeatureError",
    "UnsupportedPixelFormatError",
]
