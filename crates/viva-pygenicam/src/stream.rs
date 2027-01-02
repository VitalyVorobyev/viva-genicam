//! Sync frame iterator wrapping the async `FrameStream` / `U3vFrameStream`.

use std::net::Ipv4Addr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use pyo3::prelude::*;
use pyo3::types::PyDict;

use viva_genicam::gige::Iface;
use viva_genicam::{
    FrameStream, GenicamError, ResendPolicy, StreamBlock, StreamOptions, StreamStats,
    U3vFrameStream as U3vStream, U3vStreamOptions,
};

use crate::camera::{lock_open, GigeCamera, U3vCamera};
use crate::errors::{genicam_error, parse_error, timeout_error, IntoPyErr};
use crate::evs::PyEvsBlock;
use crate::frame::PyFrame;
use viva_pfnc::PixelFormat;

/// Boxed so the enum costs every `PyFrameStream` one pointer whichever
/// transport it streams.
enum StreamInner {
    Gige(Box<FrameStream>),
    U3v(Box<U3vStream>),
}

/// Both streams are `Send + Sync` — the GigE receive engine runs on a thread
/// of its own — so a frame stream may be handed to a worker thread.
#[pyclass(name = "FrameStream", module = "viva_genicam._native")]
pub(crate) struct PyFrameStream {
    inner: Option<StreamInner>,
    /// Default per-frame timeout when `__next__` is called with no argument.
    default_timeout: Duration,
    /// The GVSP packet size the stream opened with; `None` on USB3 Vision.
    packet_size: Option<u32>,
}

impl PyFrameStream {
    fn gige(stream: FrameStream) -> Self {
        let packet_size = Some(stream.params().packet_size);
        Self {
            inner: Some(StreamInner::Gige(Box::new(stream))),
            default_timeout: Duration::from_secs(5),
            packet_size,
        }
    }

    fn u3v(stream: U3vStream) -> Self {
        Self {
            inner: Some(StreamInner::U3v(Box::new(stream))),
            default_timeout: Duration::from_secs(5),
            packet_size: None,
        }
    }

    /// The open stream, and how long a read waits.
    fn inner_and_timeout(
        &mut self,
        timeout_ms: Option<u64>,
    ) -> PyResult<(&mut StreamInner, Duration)> {
        let to = timeout_ms
            .map(Duration::from_millis)
            .unwrap_or(self.default_timeout);
        let inner = self
            .inner
            .as_mut()
            .ok_or_else(|| parse_error("frame stream is closed"))?;
        Ok((inner, to))
    }
}

/// What `next_block` hands Python: an image as a `Frame`, event data as an
/// `EvsBlock`.
#[derive(IntoPyObject)]
pub(crate) enum PyBlock {
    Frame(PyFrame),
    Evs(PyEvsBlock),
}

/// A blocking read's result, its timeout as `viva_genicam.TimeoutError`, a
/// `TransportError`.
fn timed<T>(result: Result<T, GenicamError>) -> PyResult<T> {
    match result {
        Err(GenicamError::Timeout(_)) => Err(timeout_error("timeout waiting for frame")),
        other => other.into_py_err(),
    }
}

/// `StreamStats` as a dict of its fields; durations in seconds.
fn stats_dict<'py>(py: Python<'py>, stats: &StreamStats) -> PyResult<Bound<'py, PyDict>> {
    let dict = PyDict::new(py);
    let counters: [(&str, u64); 24] = [
        ("frames_complete", stats.frames_complete),
        ("frames_incomplete", stats.frames_incomplete),
        ("frames_missed", stats.frames_missed),
        ("frames_backpressure", stats.frames_backpressure),
        ("frames_unsupported", stats.frames_unsupported),
        ("packets_received", stats.packets_received),
        ("packets_duplicate", stats.packets_duplicate),
        ("packets_missing", stats.packets_missing),
        ("packets_ignored_malformed", stats.packets_ignored_malformed),
        (
            "packets_ignored_unsupported",
            stats.packets_ignored_unsupported,
        ),
        (
            "packets_ignored_out_of_range",
            stats.packets_ignored_out_of_range,
        ),
        ("packets_ignored_late", stats.packets_ignored_late),
        (
            "packets_ignored_error_status",
            stats.packets_ignored_error_status,
        ),
        ("packets_ignored_foreign", stats.packets_ignored_foreign),
        ("packets_ignored_untrusted", stats.packets_ignored_untrusted),
        ("packets_size_mismatch", stats.packets_size_mismatch),
        ("resend_requested", stats.resend_requested),
        ("resend_recovered", stats.resend_recovered),
        ("resend_unavailable", stats.resend_unavailable),
        ("resend_budget_spent", stats.resend_budget_spent),
        ("transfer_errors", stats.transfer_errors),
        ("bytes", stats.bytes),
        ("frames_lost", stats.frames_lost()),
        ("packets_ignored", stats.packets_ignored()),
    ];
    for (name, value) in counters {
        dict.set_item(name, value)?;
    }
    dict.set_item("last_frame_dt", stats.last_frame_dt.as_secs_f64())?;
    dict.set_item("avg_fps", stats.avg_fps)?;
    dict.set_item("avg_mbps", stats.avg_mbps)?;
    dict.set_item("avg_latency_ms", stats.avg_latency_ms)?;
    dict.set_item("elapsed", stats.elapsed.as_secs_f64())?;
    dict.set_item("packets_per_second", stats.packets_per_second)?;
    Ok(dict)
}

#[pymethods]
impl PyFrameStream {
    /// Pull the next frame. Returns `None` on clean stream end, raises on error.
    #[pyo3(signature = (timeout_ms=None))]
    fn next_frame(&mut self, py: Python<'_>, timeout_ms: Option<u64>) -> PyResult<Option<PyFrame>> {
        let (inner, to) = self.inner_and_timeout(timeout_ms)?;
        py.detach(|| match inner {
            // The receive engine's own blocking front end: no runtime needed.
            StreamInner::Gige(s) => timed(s.next_frame_blocking(to)),
            // So is the USB3 Vision reader's.
            StreamInner::U3v(s) => timed(s.next_frame_blocking(to)),
        })
        .map(|opt| opt.map(PyFrame::new))
    }

    /// Pull the next block: a `Frame`, or an `EvsBlock` for event data. A
    /// USB3 Vision stream has only frames.
    #[pyo3(signature = (timeout_ms=None))]
    fn next_block(&mut self, py: Python<'_>, timeout_ms: Option<u64>) -> PyResult<Option<PyBlock>> {
        let (inner, to) = self.inner_and_timeout(timeout_ms)?;
        let block = py.detach(|| match inner {
            StreamInner::Gige(s) => timed(s.next_block_blocking(to)).map(|b| b.map(Into::into)),
            StreamInner::U3v(s) => {
                timed(s.next_frame_blocking(to)).map(|f| f.map(StreamBlock::Image))
            }
        })?;
        block
            .map(|block| match block {
                StreamBlock::Image(frame) => Ok(PyBlock::Frame(PyFrame::new(frame))),
                StreamBlock::Evs(events) => Ok(PyBlock::Evs(PyEvsBlock::new(events))),
                _ => Err(genicam_error(
                    "a stream block kind this binding does not know",
                )),
            })
            .transpose()
    }

    /// The stream's counters: every block's fate, and on GigE Vision every
    /// packet's and the resends asked for; on USB3 Vision `packets_received`
    /// counts bulk transfers and `transfer_errors` the failed ones the
    /// stream recovered from.
    fn stats<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyDict>> {
        match self.inner.as_ref() {
            Some(StreamInner::Gige(s)) => stats_dict(py, &s.stats()),
            Some(StreamInner::U3v(s)) => stats_dict(py, &s.stats()),
            None => Err(parse_error("frame stream is closed")),
        }
    }

    /// The GVSP packet size the stream receives, in bytes
    /// (`GevSCPSPacketSize`); `None` on USB3 Vision.
    #[getter]
    fn packet_size(&self) -> Option<u32> {
        self.packet_size
    }

    /// Close the stream (Python context manager / explicit shutdown).
    fn close(&mut self, py: Python<'_>) {
        if let Some(inner) = self.inner.take() {
            // Dropping joins the receive thread: not with the GIL held.
            py.detach(move || drop(inner));
        }
    }

    fn __iter__(slf: PyRef<'_, Self>) -> PyRef<'_, Self> {
        slf
    }

    fn __next__(mut slf: PyRefMut<'_, Self>, py: Python<'_>) -> PyResult<PyFrame> {
        match slf.next_frame(py, None)? {
            Some(frame) => Ok(frame),
            None => Err(pyo3::exceptions::PyStopIteration::new_err(())),
        }
    }
}

/// How Python asked for a GigE stream, beyond the interface.
pub(crate) struct GigeStreamRequest {
    pub packet_size: Option<u32>,
    pub auto_packet_size: bool,
    pub multicast: Option<Ipv4Addr>,
    pub destination_port: Option<u16>,
    pub packet_delay_ns: Option<u64>,
    pub resend: bool,
    pub deliver_incomplete: bool,
    pub monitor: bool,
    pub probe: bool,
    pub resend_budget: Option<f64>,
    pub resend_max_requests: Option<u32>,
    pub resend_retry_ms: Option<f64>,
    pub image: Option<(u32, u32, String)>,
}

pub(crate) fn build_gige_stream(
    py: Python<'_>,
    camera: Arc<Mutex<Option<GigeCamera>>>,
    iface: Option<Iface>,
    request: GigeStreamRequest,
) -> PyResult<PyFrameStream> {
    let GigeStreamRequest {
        packet_size,
        auto_packet_size,
        multicast,
        destination_port,
        packet_delay_ns,
        resend,
        deliver_incomplete,
        monitor,
        probe,
        resend_budget,
        resend_max_requests,
        resend_retry_ms,
        image,
    } = request;
    if auto_packet_size && packet_size.is_some() {
        return Err(parse_error(
            "pass at most one of auto_packet_size=True and packet_size=...",
        ));
    }
    if monitor
        && (packet_size.is_some()
            || auto_packet_size
            || multicast.is_some()
            || destination_port.is_some()
            || packet_delay_ns.is_some())
    {
        return Err(parse_error(
            "a monitor watches the stream another application configured: \
             pass no packet size, multicast group, port or packet delay with monitor=True",
        ));
    }
    if resend_budget.is_some_and(|share| !(0.0..=1.0).contains(&share)) {
        return Err(parse_error(
            "resend_budget is a share of a frame's packets: pass a number from 0 to 1",
        ));
    }
    if resend_max_requests == Some(0) {
        return Err(parse_error(
            "resend_max_requests must be at least 1; resend=False asks for nothing",
        ));
    }
    let resend_retry = resend_retry_ms
        .map(|ms| std::time::Duration::try_from_secs_f64(ms / 1000.0))
        .transpose()
        .map_err(|e| parse_error(format!("resend_retry_ms: {e}")))?;
    let image = image
        .map(
            |(width, height, name)| match PixelFormat::from_name(&name) {
                PixelFormat::Unknown(_) => Err(parse_error(format!(
                    "image: {name:?} is not the name of a pixel format"
                ))),
                format => Ok((width, height, format)),
            },
        )
        .transpose()?;

    let frame_stream = py.detach(|| {
        let mut guard = lock_open(&camera)?;
        let cam = guard
            .as_mut()
            .expect("lock_open checked the camera is open");
        let mut options = if monitor {
            StreamOptions::monitor()
        } else {
            StreamOptions::new()
        };
        if let Some(iface) = iface {
            options = options.iface(iface);
        }
        if auto_packet_size {
            options = options.auto_packet_size();
        } else if let Some(size) = packet_size {
            options = options.packet_size(size);
        }
        if let Some(port) = destination_port {
            options = options.destination_port(port);
        }
        if let Some(group) = multicast {
            options = options.multicast(group);
        }
        if let Some(ns) = packet_delay_ns {
            options = options.packet_delay(std::time::Duration::from_nanos(ns));
        }
        if !resend {
            options = options.resend(ResendPolicy::Off);
        }
        options = options.probe(probe);
        let mut stream = cam.open_stream(options).into_py_err()?;
        stream.set_deliver_incomplete(deliver_incomplete);
        if let Some(share) = resend_budget {
            stream.set_resend_budget(share);
        }
        if let Some(requests) = resend_max_requests {
            stream.set_resend_max_requests(requests);
        }
        if let Some(interval) = resend_retry {
            stream.set_resend_retry_interval(interval);
        }
        if let Some((width, height, format)) = image {
            stream.set_image(width, height, format);
        }
        Ok::<_, PyErr>(stream)
    })?;
    Ok(PyFrameStream::gige(frame_stream))
}

pub(crate) fn build_u3v_stream(
    py: Python<'_>,
    camera: Arc<Mutex<Option<U3vCamera>>>,
) -> PyResult<PyFrameStream> {
    let stream = py.detach(|| {
        let mut guard = lock_open(&camera)?;
        let cam = guard
            .as_mut()
            .expect("lock_open checked the camera is open");
        // The reader is a thread of its own: no runtime needed.
        cam.open_stream(U3vStreamOptions::default()).into_py_err()
    })?;
    Ok(PyFrameStream::u3v(stream))
}

pub(crate) fn register(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add_class::<PyFrameStream>()?;
    Ok(())
}
