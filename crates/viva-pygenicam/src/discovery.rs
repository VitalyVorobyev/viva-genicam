//! Discovery bindings: GigE Vision (async UDP) and USB3 Vision (nusb).

use std::time::Duration;

use pyo3::prelude::*;
use viva_genicam::gige;

use crate::camera::iface_from_str;
use crate::errors::transport_error;
use crate::runtime::runtime;

#[pyclass(
    name = "GigeDeviceInfo",
    frozen,
    from_py_object,
    module = "viva_genicam._native"
)]
#[derive(Clone)]
pub(crate) struct PyGigeDeviceInfo {
    #[pyo3(get)]
    ip: String,
    #[pyo3(get)]
    mac: String,
    #[pyo3(get)]
    manufacturer: Option<String>,
    #[pyo3(get)]
    model: Option<String>,
    /// The serial number as printed on the device.
    #[pyo3(get)]
    serial: Option<String>,
    /// The user-programmable device name.
    #[pyo3(get)]
    user_name: Option<String>,
    /// The device version string.
    #[pyo3(get)]
    version: Option<String>,
    pub(crate) inner: gige::DeviceInfo,
}

impl From<gige::DeviceInfo> for PyGigeDeviceInfo {
    fn from(info: gige::DeviceInfo) -> Self {
        let ip = info.ip.to_string();
        let mac = info
            .mac
            .iter()
            .map(|b| format!("{b:02X}"))
            .collect::<Vec<_>>()
            .join(":");
        Self {
            ip,
            mac,
            manufacturer: info.manufacturer.clone(),
            model: info.model.clone(),
            serial: info.serial.clone(),
            user_name: info.user_name.clone(),
            version: info.version.clone(),
            inner: info,
        }
    }
}

#[pymethods]
impl PyGigeDeviceInfo {
    fn __repr__(&self) -> String {
        format!(
            "GigeDeviceInfo(ip={:?}, mac={:?}, manufacturer={:?}, model={:?}, serial={:?}, \
             user_name={:?}, version={:?})",
            self.ip,
            self.mac,
            self.manufacturer,
            self.model,
            self.serial,
            self.user_name,
            self.version,
        )
    }
}

#[pyclass(
    name = "U3vDeviceInfo",
    frozen,
    from_py_object,
    module = "viva_genicam._native"
)]
#[derive(Clone)]
pub(crate) struct PyU3vDeviceInfo {
    #[pyo3(get)]
    bus: String,
    #[pyo3(get)]
    address: u8,
    #[pyo3(get)]
    vendor_id: u16,
    #[pyo3(get)]
    product_id: u16,
    #[pyo3(get)]
    serial: Option<String>,
    #[pyo3(get)]
    manufacturer: Option<String>,
    #[pyo3(get)]
    model: Option<String>,
    /// The link speed the OS reports, such as "high speed (480 Mbit/s, USB 2)".
    #[pyo3(get)]
    speed: Option<String>,
    pub(crate) inner: viva_u3v::U3vDeviceInfo,
}

impl From<viva_u3v::U3vDeviceInfo> for PyU3vDeviceInfo {
    fn from(info: viva_u3v::U3vDeviceInfo) -> Self {
        Self {
            bus: info.bus.clone(),
            address: info.address,
            vendor_id: info.vendor_id,
            product_id: info.product_id,
            serial: info.serial.clone(),
            manufacturer: info.manufacturer.clone(),
            model: info.model.clone(),
            speed: info.speed.map(|s| s.to_string()),
            inner: info,
        }
    }
}

#[pymethods]
impl PyU3vDeviceInfo {
    fn __repr__(&self) -> String {
        format!(
            "U3vDeviceInfo(bus={:?}, address={}, vendor_id=0x{:04x}, product_id=0x{:04x}, \
             serial={:?}, manufacturer={:?}, model={:?}, speed={:?})",
            self.bus,
            self.address,
            self.vendor_id,
            self.product_id,
            self.serial,
            self.manufacturer,
            self.model,
            self.speed,
        )
    }
}

#[pyfunction]
#[pyo3(signature = (timeout_ms=500, iface=None, all=false, allow_broadcast_ack=false))]
fn discover_gige(
    py: Python<'_>,
    timeout_ms: u64,
    iface: Option<&str>,
    all: bool,
    allow_broadcast_ack: bool,
) -> PyResult<Vec<PyGigeDeviceInfo>> {
    let timeout = Duration::from_millis(timeout_ms);
    // `iface` may be an IPv4 address or an OS interface name; the underlying
    // discovery call takes a name, so resolve first (#109).
    let resolved = iface.map(iface_from_str).transpose()?;
    let mut options = gige::DiscoveryOptions::new()
        .include_loopback(all)
        .allow_broadcast_ack(allow_broadcast_ack);
    if let Some(iface) = &resolved {
        options = options.interface(iface.name());
    }
    let devices = py.detach(|| runtime().block_on(gige::discover_with(timeout, &options)));
    let devices = devices.map_err(|e| transport_error(e.to_string()))?;
    Ok(devices.into_iter().map(PyGigeDeviceInfo::from).collect())
}

/// Ask the camera at `ip` directly (unicast), for one that broadcast
/// discovery does not reach: on a routed subnet, typically.
#[pyfunction]
#[pyo3(signature = (ip, timeout_ms=500))]
fn discover_gige_ip(
    py: Python<'_>,
    ip: &str,
    timeout_ms: u64,
) -> PyResult<Option<PyGigeDeviceInfo>> {
    let ip: std::net::Ipv4Addr = ip.parse().map_err(|err| {
        pyo3::exceptions::PyValueError::new_err(format!("{ip:?} is not an IPv4 address: {err}"))
    })?;
    let timeout = Duration::from_millis(timeout_ms);
    let device = py
        .detach(|| runtime().block_on(gige::discover_ip(ip, timeout)))
        .map_err(|e| transport_error(e.to_string()))?;
    Ok(device.map(PyGigeDeviceInfo::from))
}

#[pyfunction]
fn discover_u3v(py: Python<'_>) -> PyResult<Vec<PyU3vDeviceInfo>> {
    let devices = py
        .detach(viva_u3v::discover)
        .map_err(|e| transport_error(e.to_string()))?;
    Ok(devices.into_iter().map(PyU3vDeviceInfo::from).collect())
}

pub(crate) fn register(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add_class::<PyGigeDeviceInfo>()?;
    m.add_class::<PyU3vDeviceInfo>()?;
    m.add_function(wrap_pyfunction!(discover_gige, m)?)?;
    m.add_function(wrap_pyfunction!(discover_gige_ip, m)?)?;
    m.add_function(wrap_pyfunction!(discover_u3v, m)?)?;
    Ok(())
}
