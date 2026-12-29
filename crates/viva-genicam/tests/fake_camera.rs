//! Integration tests using the in-process fake GigE Vision camera.
//!
//! These tests require no external dependencies — `fake-gige` provides a
//! self-contained GVCP/GVSP camera on localhost.
//!
//! ```sh
//! cargo test -p genicam --test fake_camera
//! ```

mod common;

use std::sync::{Arc, Mutex};
use std::time::Duration;
#[allow(clippy::single_component_path_imports)]
use viva_genapi_xml;
use viva_genicam::{Camera, GigeRegisterIo, connect_gige, connect_gige_with_xml, gige};

/// Helper: discover the fake camera via loopback.
async fn discover_fake() -> gige::DeviceInfo {
    // Unicast to loopback: answered at once, where a broadcast always waits
    // out its whole window, which cost every test here 2 s.
    gige::discover_ip(std::net::Ipv4Addr::LOCALHOST, Duration::from_secs(2))
        .await
        .expect("discovery failed")
        .expect("fake camera not found on loopback")
}

/// Helper: connect to the fake camera, returning a shared handle safe for spawn_blocking.
async fn connect_fake() -> Arc<Mutex<Camera<GigeRegisterIo>>> {
    let device = discover_fake().await;
    let camera = connect_gige(&device).await.expect("connect failed");
    Arc::new(Mutex::new(camera))
}

/// Run a blocking camera operation from an async context.
async fn blocking_get(
    camera: &Arc<Mutex<Camera<GigeRegisterIo>>>,
    name: &str,
) -> Result<String, viva_genicam::GenicamError> {
    let cam = camera.clone();
    let name = name.to_string();
    tokio::task::spawn_blocking(move || {
        let cam = cam.lock().unwrap();
        cam.get(&name)
    })
    .await
    .unwrap()
}

async fn blocking_set(
    camera: &Arc<Mutex<Camera<GigeRegisterIo>>>,
    name: &str,
    value: &str,
) -> Result<(), viva_genicam::GenicamError> {
    let cam = camera.clone();
    let name = name.to_string();
    let value = value.to_string();
    tokio::task::spawn_blocking(move || {
        let mut cam = cam.lock().unwrap();
        cam.set(&name, &value)
    })
    .await
    .unwrap()
}

/// Read raw register bytes through the camera's own transport, bypassing the
/// nodemap. Used to pin what the device actually stores before asserting what
/// the codec makes of it.
async fn blocking_read_register(
    camera: &Arc<Mutex<Camera<GigeRegisterIo>>>,
    address: u64,
    len: usize,
) -> Vec<u8> {
    use viva_genicam::genapi::RegisterIo;
    let cam = camera.clone();
    tokio::task::spawn_blocking(move || {
        let cam = cam.lock().unwrap();
        cam.transport().read(address, len).expect("raw read")
    })
    .await
    .unwrap()
}

/// Resolve the loopback network interface (platform-independent).
fn loopback_iface() -> gige::Iface {
    gige::Iface::from_ipv4(std::net::Ipv4Addr::LOCALHOST).expect("loopback iface")
}

// ---------------------------------------------------------------------------
// Phase 1: Discovery & Connection
// ---------------------------------------------------------------------------

/// The next fixture must hear its own single discovery request, even when it
/// starts immediately after the previous fixture stops on the same UDP port.
#[tokio::test]
async fn test_awaited_fake_shutdown_allows_repeated_rebind_and_discovery() {
    for generation in 1..=8 {
        let mac = [0x02, 0, 0, 0, 0, generation];
        let fake = common::TestCamera::start_with(|builder| builder.mac(mac)).await;

        // A second fixture cannot acquire the shared port while this one lives.
        assert!(
            tokio::time::timeout(Duration::from_millis(10), common::TestCamera::start())
                .await
                .is_err(),
            "the active fixture must retain the shared port guard"
        );
        let found = gige::discover_ip(std::net::Ipv4Addr::LOCALHOST, Duration::from_secs(2))
            .await
            .expect("unicast discovery")
            .expect("the newly bound fake answered its single discovery request");
        assert_eq!(found.mac, mac, "discovery reached a previous fixture");
        assert_eq!(fake.fake().discovery_requests().len(), 1);

        fake.stop().await;
    }
}

#[tokio::test]
async fn test_discovery_finds_fake_camera() {
    let _cam = common::TestCamera::start().await;

    let devices = gige::discover_all(Duration::from_secs(2))
        .await
        .expect("discovery failed");

    assert!(!devices.is_empty(), "expected at least one device");
    let fake = devices
        .iter()
        .find(|d| d.ip.is_loopback())
        .expect("no loopback device found");

    // Assert the values, not merely that some field is populated. The previous
    // `model.is_some() || manufacturer.is_some()` disjunction passed happily
    // while the MAC was being read two bytes off (#57), and would have passed
    // with every string field empty. Per ADR-0019, identity assertions check
    // exactly what the fake was configured to report.
    assert_eq!(fake.mac, viva_fake_gige::FAKE_MAC, "MAC address mismatch");
    assert_eq!(
        fake.manufacturer.as_deref(),
        Some(viva_fake_gige::FAKE_MANUFACTURER)
    );
    assert_eq!(fake.model.as_deref(), Some(viva_fake_gige::FAKE_MODEL));
    assert_eq!(fake.version.as_deref(), Some(viva_fake_gige::FAKE_VERSION));
    assert_eq!(fake.serial.as_deref(), Some(viva_fake_gige::FAKE_SERIAL));
    assert_eq!(
        fake.user_name.as_deref(),
        Some(viva_fake_gige::FAKE_USER_NAME)
    );

    _cam.stop().await;
}

/// A fake configured with its own identity reports it, so two fakes can stand
/// in for two cameras of one model (#137) instead of one camera seen twice.
#[tokio::test]
async fn test_discovery_reports_a_configured_identity() {
    let mac = [0x02, 0x00, 0x00, 0x00, 0x00, 0x02];
    let _cam = common::TestCamera::start_with(|b| {
        b.mac(mac)
            .model("OtherModel")
            .serial("FAKE-002")
            .user_name("Right")
    })
    .await;

    let fake = discover_fake().await;
    assert_eq!(fake.mac, mac);
    assert_eq!(fake.model.as_deref(), Some("OtherModel"));
    assert_eq!(fake.serial.as_deref(), Some("FAKE-002"));
    assert_eq!(fake.user_name.as_deref(), Some("Right"));

    // The bootstrap registers must agree with the ACK, or a client reading the
    // MAC after connecting would see a different camera than it discovered.
    let camera = connect_gige(&fake).await.expect("connect failed");
    let camera = Arc::new(Mutex::new(camera));
    let high = blocking_read_register(&camera, 0x0008, 4).await;
    let low = blocking_read_register(&camera, 0x000C, 4).await;
    assert_eq!([high[2], high[3], low[0], low[1], low[2], low[3]], mac);

    drop(camera);
    _cam.stop().await;
}

/// Discovery records the host address each camera answered at. A broadcast
/// meant for one camera — FORCEIP to a camera on another subnet — has to leave
/// from it: sent to 255.255.255.255 from an unbound socket, it leaves through
/// an interface the OS picks, usually the default route's, which on a direct
/// camera link is the wrong one (backlog ST-37).
#[tokio::test]
async fn test_discovery_records_the_host_address_a_camera_answered_at() {
    let _cam = common::TestCamera::start().await;

    let fake = discover_fake().await;
    assert_eq!(fake.local_ip, Some(std::net::Ipv4Addr::LOCALHOST));

    _cam.stop().await;
}

/// Check the fake's Discovery ACK **bytes** against the specification's field
/// table, without going through `parse_discovery_payload`.
///
/// This is the ADR-0019 rule in practice. Routing the fake's output through our
/// own parser only proves the two agree with each other — which they did for
/// three separate wire bugs (the SCPS overhead, unaligned READMEM, and the MAC
/// offset in #57), each time while both disagreed with the standard.
#[tokio::test]
async fn test_fake_discovery_ack_matches_spec_layout() {
    use tokio::net::UdpSocket;

    let _cam = common::TestCamera::start().await;

    let socket = UdpSocket::bind("127.0.0.1:0").await.expect("bind");
    let request_id: u16 = 0x0142;

    // GVCP command: 0x42 key, flags, opcode, length, request id.
    let mut cmd = Vec::new();
    cmd.push(0x42);
    cmd.push(0x11); // ACK_REQUIRED | BROADCAST
    cmd.extend_from_slice(&0x0002u16.to_be_bytes()); // DISCOVERY_CMD
    cmd.extend_from_slice(&0u16.to_be_bytes()); // no payload
    cmd.extend_from_slice(&request_id.to_be_bytes());
    socket
        .send_to(&cmd, ("127.0.0.1", gige::GVCP_PORT))
        .await
        .expect("send discovery");

    let mut buf = vec![0u8; 1024];
    let (len, _) = tokio::time::timeout(Duration::from_secs(2), socket.recv_from(&mut buf))
        .await
        .expect("timed out waiting for discovery ack")
        .expect("recv");

    // 8-byte GVCP ack header.
    assert!(len >= 8 + 248, "ack shorter than a 248-byte payload: {len}");
    assert_eq!(u16::from_be_bytes([buf[0], buf[1]]), 0x0000, "status");
    assert_eq!(
        u16::from_be_bytes([buf[2], buf[3]]),
        0x0003,
        "DISCOVERY_ACK"
    );
    assert_eq!(u16::from_be_bytes([buf[4], buf[5]]), 248, "payload length");
    assert_eq!(u16::from_be_bytes([buf[6], buf[7]]), request_id);

    let p = &buf[8..8 + 248];
    let text = |at: usize, n: usize| {
        let field = &p[at..at + n];
        let end = field.iter().position(|&b| b == 0).unwrap_or(field.len());
        String::from_utf8_lossy(&field[..end]).to_string()
    };

    // Offsets from the specification's field table, corroborated by
    // Wireshark's dissect_discovery_ack().
    assert_eq!(&p[10..16], &viva_fake_gige::FAKE_MAC, "MAC at offset 10");
    assert_eq!(&p[36..40], &[127, 0, 0, 1], "current IP at offset 36");
    assert_eq!(text(72, 32), viva_fake_gige::FAKE_MANUFACTURER, "offset 72");
    assert_eq!(text(104, 32), viva_fake_gige::FAKE_MODEL, "offset 104");
    assert_eq!(text(136, 32), viva_fake_gige::FAKE_VERSION, "offset 136");
    assert_eq!(text(216, 16), viva_fake_gige::FAKE_SERIAL, "offset 216");
    assert_eq!(text(232, 16), viva_fake_gige::FAKE_USER_NAME, "offset 232");

    // Bytes 8..10 are the padding half of the MAC-high register. If a future
    // change reintroduces the old 4-byte skip, the MAC slides here.
    assert_eq!(&p[8..10], &[0, 0], "reserved MAC-high padding at offset 8");

    _cam.stop().await;
}

#[tokio::test]
async fn test_connect_and_fetch_xml() {
    let _cam = common::TestCamera::start().await;

    let device = discover_fake().await;
    let (camera, xml) = connect_gige_with_xml(&device)
        .await
        .expect("connect failed");

    // XML should be non-empty and look like GenICam XML.
    assert!(!xml.is_empty(), "XML should not be empty");
    assert!(
        xml.contains("RegisterDescription") || xml.contains("Category"),
        "XML should contain GenICam elements"
    );

    // NodeMap should contain standard SFNC nodes.
    let nodemap = camera.nodemap();
    assert!(
        nodemap.node("Width").is_some(),
        "NodeMap should contain Width"
    );
    assert!(
        nodemap.node("Height").is_some(),
        "NodeMap should contain Height"
    );

    drop(camera);
    _cam.stop().await;
}

/// A register whose address is `<Address>` + `<pIndex>` must resolve to the
/// sum, over the wire.
///
/// The GigE stream-channel block lives at `0x0D00 + channel * 0x40`, so
/// `GevSCPSPacketSize` is a fixed offset plus a scaled index. Dropping the
/// `<pIndex>` term would still return a plausible value — channel 0's — which
/// is why this needs an end-to-end check rather than a unit test.
#[tokio::test]
async fn test_summed_address_resolves_over_the_wire() {
    let _cam = common::TestCamera::start().await;
    let camera = connect_fake().await;

    // Channel 0 lives at 0x0D04, channel 1 at 0x0D44, and the fake camera gives
    // them different packet sizes. An ignored <pIndex> term would return
    // channel 0's value both times.
    let channel0 = blocking_get(&camera, "GevSCPSPacketSize")
        .await
        .expect("read channel 0 packet size");
    assert_eq!(channel0, "1500");

    blocking_set(&camera, "GevStreamChannelSelector", "1")
        .await
        .expect("select channel 1");
    let channel1 = blocking_get(&camera, "GevSCPSPacketSize")
        .await
        .expect("read channel 1 packet size");
    assert_eq!(
        channel1, "9000",
        "the <pIndex> term did not move the address"
    );

    drop(camera);
    _cam.stop().await;
}

/// `<StructReg>` bits addressed through `<pAddress>` + `<Address>` read the
/// right register, and read as 1 rather than -1.
#[tokio::test]
async fn test_struct_reg_inquiry_bits_over_the_wire() {
    let _cam = common::TestCamera::start().await;
    let camera = connect_fake().await;

    // The fake camera reports 0xC0000000: capability bits 0 and 1 set, 2 clear.
    for (bit, expected) in [
        ("FrameRateControlInq_Bit", "1"),
        ("ChunkSupportInq_Bit", "1"),
        ("SequencerInq_Bit", "0"),
    ] {
        let value = blocking_get(&camera, bit).await.expect("read inquiry bit");
        assert_eq!(value, expected, "{bit} read as {value}");
    }

    drop(camera);
    _cam.stop().await;
}

#[tokio::test]
async fn test_connect_with_zipped_xml() {
    // Many real cameras (Basler, FLIR, Hikrobot, ...) serve their GenApi XML
    // as a ZIP archive; issue #35 hit exactly this path. The archive length
    // is also virtually never 4-byte aligned, which exercises the READMEM
    // alignment handling against the strict fake GVCP server.
    let _cam = common::TestCamera::start_with(|builder| builder.zip_xml(true)).await;

    let device = discover_fake().await;
    let (camera, xml) = connect_gige_with_xml(&device)
        .await
        .expect("connect with zipped XML failed");

    assert!(
        xml.contains("RegisterDescription"),
        "decompressed XML should contain GenICam elements"
    );
    let nodemap = camera.nodemap();
    assert!(
        nodemap.node("Width").is_some(),
        "NodeMap should contain Width"
    );

    drop(camera);
    _cam.stop().await;
}

#[tokio::test]
async fn test_connect_with_zipped_xml_bad_extra_field() {
    // Issue #236: a Basler acA2440-20gc's XML archive carries 20 bytes of
    // extra field that are not ZIP extra records. Read as one, they are ID
    // 0x4347 with a size of 12374 bytes, of which 16 follow. Info-ZIP and
    // pylon read the archive; the extra field says nothing we need.
    const EXTRA: &[u8] = b"GCV0\x01\0\0\0\x01\0\0\0\x03\0\x08\0\0\0\0\0";
    let _cam = common::TestCamera::start_with(|builder| builder.zip_xml_extra(EXTRA)).await;

    let device = discover_fake().await;
    let (camera, xml) = connect_gige_with_xml(&device)
        .await
        .expect("connect with a vendor extra field in the XML archive failed");

    assert!(
        xml.contains("RegisterDescription"),
        "decompressed XML should contain GenICam elements"
    );
    assert!(
        camera.nodemap().node("Width").is_some(),
        "NodeMap should contain Width"
    );

    drop(camera);
    _cam.stop().await;
}

#[tokio::test]
async fn test_connect_with_cdata_tooltip() {
    // Issue #45: a FLIR BFS-PGE camera could not be opened because a CDATA
    // section in a text element was run through XML unescaping, which chokes on
    // the literal `&` that is legal there. Connecting must succeed and the
    // tooltip must survive intact.
    let _cam = common::TestCamera::start().await;

    let device = discover_fake().await;
    let camera = connect_gige(&device).await.expect("connect failed");

    let tooltip = camera
        .nodemap()
        .node("Gain")
        .expect("NodeMap should contain Gain")
        .tooltip()
        .expect("Gain should have a tooltip");
    assert!(
        tooltip.contains("0 < gain & gain < 48"),
        "CDATA tooltip should be preserved verbatim, got: {tooltip}"
    );

    drop(camera);
    _cam.stop().await;
}

#[tokio::test]
async fn test_claim_control_visible_via_register_read() {
    let _cam = common::TestCamera::start().await;

    let device_info = discover_fake().await;
    use std::net::{IpAddr, SocketAddr};

    let control_addr = SocketAddr::new(IpAddr::V4(device_info.ip), gige::GVCP_PORT);
    let mut device = gige::GigeDevice::open(control_addr)
        .await
        .expect("open device");

    device.claim_control().await.expect("claim CCP");

    let privilege = device
        .read_register(gige::consts::CONTROL_CHANNEL_PRIVILEGE as u32)
        .await
        .expect("read CCP register");
    let controller_bits = gige::consts::CCP_CONTROL | gige::consts::CCP_EXCLUSIVE;
    assert_ne!(
        privilege & controller_bits,
        0,
        "CCP register should report an active controller, got 0x{privilege:08x}"
    );

    device.release_control().await.expect("release CCP");

    drop(device);
    _cam.stop().await;
}

// ---------------------------------------------------------------------------
// Phase 2: Feature Read / Write
// ---------------------------------------------------------------------------

#[tokio::test]
async fn test_read_width_height() {
    let _cam = common::TestCamera::start().await;
    let camera = connect_fake().await;

    let width = blocking_get(&camera, "Width").await.expect("read Width");
    let height = blocking_get(&camera, "Height").await.expect("read Height");

    let w: i64 = width.parse().expect("Width should be an integer");
    let h: i64 = height.parse().expect("Height should be an integer");
    assert!(w > 0, "Width should be positive, got {w}");
    assert!(h > 0, "Height should be positive, got {h}");

    drop(camera);
    _cam.stop().await;
}

#[tokio::test]
async fn test_read_pixel_format() {
    let _cam = common::TestCamera::start().await;
    let camera = connect_fake().await;

    let pf = blocking_get(&camera, "PixelFormat")
        .await
        .expect("read PixelFormat");
    assert!(
        !pf.is_empty(),
        "PixelFormat should return a non-empty string"
    );

    drop(camera);
    _cam.stop().await;
}

#[tokio::test]
async fn test_read_exposure_time() {
    let _cam = common::TestCamera::start().await;
    let camera = connect_fake().await;

    let exp = blocking_get(&camera, "ExposureTime")
        .await
        .expect("read ExposureTime");

    let v: f64 = exp.parse().expect("ExposureTime should be a float");
    // Fake camera seeds ExposureTime at 5000.0 µs as IEEE 754 f64.
    // Prior to the Float-encoding fix this came back as `4662219572839973000`
    // (the f64 bit pattern of 5000.0 interpreted as i64).
    assert!(
        (v - 5000.0).abs() < 1.0,
        "ExposureTime should be ≈ 5000.0 µs, got {v}"
    );

    drop(camera);
    _cam.stop().await;
}

#[tokio::test]
async fn test_read_acquisition_frame_rate() {
    let _cam = common::TestCamera::start().await;
    let camera = connect_fake().await;

    let rate = blocking_get(&camera, "AcquisitionFrameRate")
        .await
        .expect("read AcquisitionFrameRate");

    let v: f64 = rate
        .parse()
        .expect("AcquisitionFrameRate should be a float");
    // Fake camera seeds AcquisitionFrameRate at 30.0 fps as IEEE 754 f32.
    // Prior to the Float-encoding fix this came back as `1106247680`.
    assert!(
        (v - 30.0).abs() < 1e-3,
        "AcquisitionFrameRate should be ≈ 30.0 fps, got {v}"
    );

    drop(camera);
    _cam.stop().await;
}

#[tokio::test]
async fn test_exposure_time_roundtrip() {
    let _cam = common::TestCamera::start().await;
    let camera = connect_fake().await;

    blocking_set(&camera, "ExposureTime", "7500.0")
        .await
        .expect("set ExposureTime");

    let exp = blocking_get(&camera, "ExposureTime")
        .await
        .expect("read ExposureTime");
    let v: f64 = exp.parse().expect("ExposureTime should be a float");
    assert!((v - 7500.0).abs() < 1.0, "got {v}");

    blocking_set(&camera, "ExposureTime", "5000.0")
        .await
        .expect("restore ExposureTime");

    drop(camera);
    _cam.stop().await;
}

#[tokio::test]
async fn test_set_and_readback_width() {
    let _cam = common::TestCamera::start().await;
    let camera = connect_fake().await;

    // Read current width first.
    let original = blocking_get(&camera, "Width").await.expect("read Width");
    let original_val: i64 = original.parse().unwrap();

    // Set to a different valid value.
    let new_val = if original_val > 128 { 128 } else { 256 };
    blocking_set(&camera, "Width", &new_val.to_string())
        .await
        .expect("set Width");

    let readback = blocking_get(&camera, "Width")
        .await
        .expect("readback Width");
    let readback_val: i64 = readback.parse().unwrap();
    assert_eq!(
        readback_val, new_val,
        "Width readback should match set value"
    );

    // Restore original.
    blocking_set(&camera, "Width", &original)
        .await
        .expect("restore Width");

    drop(camera);
    _cam.stop().await;
}

#[tokio::test]
async fn test_exec_acquisition_commands() {
    let _cam = common::TestCamera::start().await;
    let camera = connect_fake().await;

    let cam = camera.clone();
    tokio::task::spawn_blocking(move || {
        let mut cam = cam.lock().unwrap();
        cam.acquisition_start().expect("acquisition_start");
        cam.acquisition_stop().expect("acquisition_stop");
    })
    .await
    .unwrap();

    drop(camera);
    _cam.stop().await;
}

#[tokio::test]
async fn test_read_nonexistent_node() {
    let _cam = common::TestCamera::start().await;
    let camera = connect_fake().await;

    let result = blocking_get(&camera, "NonExistentNode12345").await;
    assert!(result.is_err(), "reading nonexistent node should fail");

    drop(camera);
    _cam.stop().await;
}

// ---------------------------------------------------------------------------
// Phase 3: Streaming
// ---------------------------------------------------------------------------

/// Helper: set up a streaming session.
async fn setup_stream(
    device_info: &gige::DeviceInfo,
) -> (
    viva_genicam::FrameStream,
    Arc<Mutex<Camera<GigeRegisterIo>>>,
) {
    let (stream, camera) = setup_stream_owned(device_info).await;
    (stream, Arc::new(Mutex::new(camera)))
}

/// As [`setup_stream`], but hands back the `Camera` itself.
///
/// `configure_events` is `async` and takes `&mut self`, so a caller that needs
/// it cannot go through the `Arc<Mutex<_>>` wrapper — a std `MutexGuard` cannot
/// be held across an await.
async fn setup_stream_owned(
    device_info: &gige::DeviceInfo,
) -> (viva_genicam::FrameStream, Camera<GigeRegisterIo>) {
    setup_stream_sized(device_info, Some(1500)).await
}

/// As [`setup_stream_owned`], but leaves the packet size to the caller.
///
/// `None` means [`StreamBuilder::auto_packet_size`] (NIC MTU + SR-13 probe) —
/// the path SR-02 / SR-13 cover, where a camera can clamp or a path can bisect.
/// Pass `Some(n)` for an explicit ceiling. Preserve-by-default is tested
/// separately (ADR-0021 / SR-14).
async fn setup_stream_sized(
    device_info: &gige::DeviceInfo,
    packet_size: Option<u32>,
) -> (viva_genicam::FrameStream, Camera<GigeRegisterIo>) {
    setup_stream_with(device_info, packet_size, |builder| builder).await
}

/// As [`setup_stream_sized`], with further builder settings applied last.
async fn setup_stream_with(
    device_info: &gige::DeviceInfo,
    packet_size: Option<u32>,
    customize: impl for<'a> FnOnce(viva_genicam::StreamBuilder<'a>) -> viva_genicam::StreamBuilder<'a>,
) -> (viva_genicam::FrameStream, Camera<GigeRegisterIo>) {
    use std::net::{IpAddr, SocketAddr};
    let control_addr = SocketAddr::new(IpAddr::V4(device_info.ip), gige::GVCP_PORT);
    try_setup_stream_at(control_addr, packet_size, customize)
        .await
        .expect("build stream")
}

/// As [`setup_stream_with`], for the camera answering GVCP at `control_addr`,
/// returning the builder's error instead of panicking on it.
async fn try_setup_stream_at(
    control_addr: std::net::SocketAddr,
    packet_size: Option<u32>,
    customize: impl for<'a> FnOnce(viva_genicam::StreamBuilder<'a>) -> viva_genicam::StreamBuilder<'a>,
) -> Result<(viva_genicam::FrameStream, Camera<GigeRegisterIo>), viva_genicam::GenicamError> {
    // Fetch XML via a temporary connection.
    let xml = viva_genapi_xml::fetch_and_load_xml({
        let addr = control_addr;
        move |address, length| {
            let addr = addr;
            async move {
                let mut dev = gige::GigeDevice::open(addr)
                    .await
                    .map_err(viva_genapi_xml::XmlError::transport)?;
                dev.read_mem(address, length)
                    .await
                    .map_err(viva_genapi_xml::XmlError::transport)
            }
        }
    })
    .await
    .expect("fetch XML");

    let model = viva_genapi_xml::parse(&xml).expect("parse XML");
    let nodemap = viva_genicam::genapi::NodeMap::try_from_xml(model).expect("build nodemap");

    // Main device: claim CCP, configure stream.
    let mut device = gige::GigeDevice::open(control_addr)
        .await
        .expect("open device");
    device.claim_control().await.expect("claim control");

    let iface = loopback_iface();
    let mut builder = viva_genicam::StreamBuilder::new(&mut device).iface(iface);
    // Callers pin the packet size so reassembly is exercised over ~200 packets.
    // Loopback reports a jumbo MTU, which would reduce a 640x480 frame to a
    // handful of datagrams and stop testing the stride arithmetic that #34 got
    // wrong — unless they intentionally ask for Auto.
    if let Some(size) = packet_size {
        builder = builder.packet_size(size);
    } else {
        builder = builder.auto_packet_size();
    }
    let stream = customize(builder).build().await?;
    let frame_stream = viva_genicam::FrameStream::new(stream, None);

    let handle = tokio::runtime::Handle::current();
    let transport = GigeRegisterIo::new(handle, device);

    Ok((frame_stream, Camera::new(transport, nodemap)))
}

/// A camera that clamps `GevSCPSPacketSize` must be followed, not assumed —
/// backlog SR-02, reported as
/// [#112](https://github.com/VitalyVorobyev/viva-genicam/issues/112).
///
/// Loopback reports a jumbo MTU, so the builder asks for one; the fake caps the
/// register at 1 500 and acknowledges the write, exactly as the Vieworks
/// FS3200T in the report does. Before the read-back landed,
/// `StreamParams.packet_size` kept the *request*, `gvsp_payload_size` derived
/// every reassembly offset from it, and the stream carried packets while
/// completing no frame — the reporter's "0 frames on every Start".
///
/// This could not have been written before: the fake accepted any packet size,
/// so it could not express the camera that caused the report. That is the
/// ADR-0019 failure mode — a fake and a client agreeing only with each other —
/// and it is why `max_packet_size` exists.
///
/// The cap is deliberately **below** 1 500 rather than at it. `nic::mtu` used to
/// return a hardcoded 1 500 on macOS, where a 1 500-byte cap left request and
/// cap equal and the test passed without ever exercising the clamp — verified
/// then by re-running it with the read-back disabled. Wherever the MTU falls
/// back to 1 500 that still holds.
#[tokio::test]
async fn test_clamped_packet_size_is_followed_not_assumed() {
    const CAMERA_MAX: u32 = 1000;

    let _cam = common::TestCamera::start_with(|builder| builder.max_packet_size(CAMERA_MAX)).await;
    let device_info = discover_fake().await;

    // `None` = auto_packet_size (NIC MTU + probe), which on loopback is well
    // above the cap so the camera clamp is exercised.
    let (mut frame_stream, camera) = setup_stream_sized(&device_info, None).await;
    let camera = Arc::new(Mutex::new(camera));

    assert_eq!(
        frame_stream.params().packet_size,
        CAMERA_MAX,
        "the stream must follow the size the camera actually holds, not the one requested"
    );

    let cam = camera.clone();
    tokio::task::spawn_blocking(move || {
        let mut cam = cam.lock().unwrap();
        cam.acquisition_start().expect("start acquisition");
    })
    .await
    .unwrap();

    let frame = tokio::time::timeout(Duration::from_secs(5), frame_stream.next_frame())
        .await
        .expect("timeout waiting for frame — the clamped packet size was not followed")
        .expect("frame error")
        .expect("stream ended without a frame");

    // A stride disagreement of this kind does not merely drop frames; when one
    // does complete it is the wrong length, so assert the payload too.
    assert_eq!(
        frame.payload.len(),
        (frame.width * frame.height) as usize,
        "frame payload length must match width*height for Mono8"
    );

    let cam = camera.clone();
    tokio::task::spawn_blocking(move || {
        let mut cam = cam.lock().unwrap();
        cam.acquisition_stop().expect("stop acquisition");
    })
    .await
    .unwrap();

    drop(frame_stream);
    drop(camera);
    _cam.stop().await;
}

/// ADR-0021 / SR-14: default StreamBuilder must not rewrite GevSCPSPacketSize.
#[tokio::test]
async fn test_default_preserves_camera_packet_size() {
    const PRESET: u32 = 2500;

    let _cam = common::TestCamera::start().await;
    let device_info = discover_fake().await;

    let control_addr = std::net::SocketAddr::new(device_info.ip.into(), gige::GVCP_PORT);
    let mut device = gige::GigeDevice::open(control_addr)
        .await
        .expect("open device");
    device.claim_control().await.expect("claim control");
    device
        .set_stream_packet_size(0, PRESET)
        .await
        .expect("preset GevSCPSPacketSize");

    let stream = viva_genicam::StreamBuilder::new(&mut device)
        .iface(loopback_iface())
        .build()
        .await
        .expect("build with default preserve");

    assert_eq!(
        stream.params().packet_size,
        PRESET,
        "default must keep the camera register, not overwrite from NIC MTU"
    );
    let held = device
        .get_stream_packet_size(0)
        .await
        .expect("read back after preserve build");
    assert_eq!(held, PRESET, "preserve must not write the camera register");

    drop(stream);
    drop(device);
    _cam.stop().await;
}

/// The probe borrows `GevSCPSPacketSize`'s do-not-fragment bit and gives it
/// back as it found it. An Allied Vision Manta G-125B stores the bit and reads
/// it back (`0x400005DC` before a stream); after streams that probed, it read
/// `0x000005DC`. The fake stores it too, and is read directly.
#[tokio::test]
async fn the_probe_leaves_the_do_not_fragment_bit_as_it_found_it() {
    let cam = common::TestCamera::start().await;
    let device_info = discover_fake().await;
    let scps = gige::consts::STREAM_CHANNEL_BASE + gige::consts::STREAM_PACKET_SIZE;
    let control_addr = std::net::SocketAddr::new(device_info.ip.into(), gige::GVCP_PORT);
    // 2500, above the probe's 1500-byte floor, so the probe runs.
    for preset in [0x4000_09C4u32, 0x0000_09C4] {
        let mut device = gige::GigeDevice::open(control_addr)
            .await
            .expect("open device");
        device.claim_control().await.expect("claim control");
        device
            .write_register(scps as u32, preset)
            .await
            .expect("preset GevSCPSPacketSize");
        assert_eq!(cam.fake().peek(scps, 4).await, preset.to_be_bytes());
        let stream = viva_genicam::StreamBuilder::new(&mut device)
            .iface(loopback_iface())
            .build()
            .await
            .expect("build: preserve, probed");
        assert_eq!(stream.params().packet_size, 2500);
        drop(stream);
        assert_eq!(
            u32::from_be_bytes(cam.fake().peek(scps, 4).await.try_into().unwrap()),
            preset,
            "GevSCPSPacketSize after the probe"
        );
        // An explicit size keeps the bit as well.
        device
            .set_stream_packet_size(0, 1400)
            .await
            .expect("set the size");
        assert_eq!(
            u32::from_be_bytes(cam.fake().peek(scps, 4).await.try_into().unwrap()),
            (preset & 0x4000_0000) | 1400,
            "GevSCPSPacketSize after an explicit size"
        );
        device.release_control().await.expect("release");
    }

    cam.stop().await;
}

/// Accumulates every `WARN` this test binary emits.
#[derive(Clone, Default)]
struct LogCapture(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for LogCapture {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for LogCapture {
    type Writer = Self;
    fn make_writer(&'a self) -> Self::Writer {
        self.clone()
    }
}

/// Install a **global** `WARN` capture, once per process.
///
/// A thread-local subscriber (`tracing::subscriber::set_default`) is not
/// enough. On Windows the receive loop runs on its own std thread inside
/// `windows_frame_receiver`, which never sees a subscriber installed on the
/// test's thread — the first Windows CI run of this test captured an empty log
/// for exactly that reason, while the wiring it checks was present and correct.
/// Assertions below are `contains`, so warnings interleaved from other tests
/// are harmless.
fn captured_warnings() -> &'static LogCapture {
    static CAPTURE: std::sync::OnceLock<LogCapture> = std::sync::OnceLock::new();
    CAPTURE.get_or_init(|| {
        let capture = LogCapture::default();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(capture.clone())
            .with_max_level(tracing::Level::WARN)
            // Colour escapes would sit between the words the assertions match.
            .with_ansi(false)
            .finish();
        tracing::subscriber::set_global_default(subscriber)
            .expect("no other test may install a global subscriber");
        capture
    })
}

/// The probe must find a ceiling that lives in the **path**, not the device —
/// backlog `SR-13`, reported as
/// [#112](https://github.com/VitalyVorobyev/viva-genicam/issues/112).
///
/// The numbers are the reporter's, measured by hand on a Vieworks FS3200T: the
/// camera declares `Max=16366`, accepts and stores 16114 without complaint, and
/// streams nothing, because 9198 is the largest datagram the link carries
/// (`9198 + 18 = 9216`). Nothing readable from the device says so. `SR-02`'s
/// read-back returns 16114 and is perfectly correct; only a test packet finds
/// the real limit.
///
/// So the fake accepts any size into the register and drops anything larger
/// than 9198 in flight, and the probe has to land on 9196, the largest multiple
/// of 4 that fits: some cameras shift the image at other sizes.
#[tokio::test]
async fn test_probe_finds_a_path_ceiling_the_device_does_not_report() {
    const PATH_CEILING: u32 = 9198;
    const NEGOTIATED: u32 = 9196;
    // The reporter's host MTU, requested explicitly rather than via `None`:
    // the auto path would ask for whatever loopback's MTU is on the runner
    // (65 535 after clamping on Linux, 16 384 on macOS), not the reporter's.
    const HOST_MTU: u32 = 16114;

    let _cam = common::TestCamera::start_with(|b| b.max_on_wire(PATH_CEILING)).await;
    let device_info = discover_fake().await;

    let (mut frame_stream, camera) = setup_stream_sized(&device_info, Some(HOST_MTU)).await;
    let camera = Arc::new(Mutex::new(camera));

    assert_eq!(
        frame_stream.params().packet_size,
        NEGOTIATED,
        "the probe must bisect to the largest multiple of 4 the path carries"
    );

    // Landing on the right answer is only half of it: the device has to be left
    // *configured* at that answer. The fake now enforces its ceiling on the
    // stream as well as on test packets, so a camera left one byte above it
    // delivers nothing and this times out. Before the write-back, the bisection
    // on exactly these numbers negotiated 9198 and left the register at 9199 —
    // the first size the reporter measured as failing.
    let cam = camera.clone();
    tokio::task::spawn_blocking(move || {
        let mut cam = cam.lock().unwrap();
        cam.acquisition_start().expect("start acquisition");
    })
    .await
    .unwrap();

    let frame = tokio::time::timeout(Duration::from_secs(5), frame_stream.next_frame())
        .await
        .expect("timeout waiting for frame — the negotiated size never reached the camera")
        .expect("frame error")
        .expect("stream ended without a frame");

    assert_eq!(
        frame.payload.len(),
        (frame.width * frame.height) as usize,
        "frame payload length must match width*height for Mono8"
    );

    let cam = camera.clone();
    tokio::task::spawn_blocking(move || {
        let mut cam = cam.lock().unwrap();
        cam.acquisition_stop().expect("stop acquisition");
    })
    .await
    .unwrap();

    drop(frame_stream);
    drop(camera);
    _cam.stop().await;
}

/// Open a device, claim it, and build a stream, handing back the device so the
/// caller can read `GevSCPSPacketSize` afterwards.
///
/// [`setup_stream_sized`] moves the device into a `GigeRegisterIo`, and the only
/// way back to the register from there is a GenApi node read — which #112 showed
/// is a *different address* (`0x190A04` against the bootstrap `0x0D04`) and a
/// cached one. So the tests that care about the register open their own device.
async fn build_stream_keeping_device(
    device_info: &gige::DeviceInfo,
    configure: impl FnOnce(viva_genicam::StreamBuilder<'_>) -> viva_genicam::StreamBuilder<'_>,
) -> (viva_genicam::Stream, gige::GigeDevice) {
    use std::net::{IpAddr, SocketAddr};

    let control_addr = SocketAddr::new(IpAddr::V4(device_info.ip), gige::GVCP_PORT);
    let mut device = gige::GigeDevice::open(control_addr)
        .await
        .expect("open device");
    device.claim_control().await.expect("claim control");

    let builder = viva_genicam::StreamBuilder::new(&mut device).iface(loopback_iface());
    let stream = configure(builder).build().await.expect("build stream");

    (stream, device)
}

/// After probing, the device must hold the size the probe chose.
///
/// Asking for a test packet *is* a write to `GevSCPSPacketSize` — bit 31 rides
/// in the same register as the size — so a probe that does not put its answer
/// back leaves the camera at the last size it happened to *test*. The bisection
/// ends on a failing midpoint about half the time, and from the 16366 that the
/// reporter's camera declares as its maximum it ends on 9200 while reporting
/// 9196.
///
/// That is `SR-02` again from the other direction: host and camera disagree
/// about the stride, and this time we caused it. Asserting `params()` alone
/// cannot see it, which is why the original `SR-13` test passed throughout.
#[tokio::test]
async fn test_probe_leaves_the_device_holding_the_negotiated_size() {
    const PATH_CEILING: u32 = 9198;
    const NEGOTIATED: u32 = 9196;
    const REQUESTED: u32 = 16366;

    let cam = common::TestCamera::start_with(|b| b.max_on_wire(PATH_CEILING)).await;
    let device_info = discover_fake().await;

    let (stream, mut device) =
        build_stream_keeping_device(&device_info, |b| b.packet_size(REQUESTED)).await;

    assert_eq!(stream.params().packet_size, NEGOTIATED);

    // The bisection only converges if the fake fires a test packet for each
    // probe, and `GevSCPSPacketSize` is one register — so every probe must have
    // gone out as WRITEREG and the fake must serve test packets from it
    // (TC-22, TC-23). Before TC-23 the fake fired them from WRITEMEM only.
    use viva_fake_gige::GvcpCommand;
    let scps = gige::consts::STREAM_CHANNEL_BASE + gige::consts::STREAM_PACKET_SIZE;
    let commands = cam.fake().commands();
    assert!(
        commands.at(GvcpCommand::WriteReg, scps) > 1,
        "the probe writes GevSCPSPacketSize with WRITEREG"
    );
    assert_eq!(commands.at(GvcpCommand::WriteMem, scps), 0);

    let held = device
        .get_stream_packet_size(0)
        .await
        .expect("read GevSCPSPacketSize back");
    assert_eq!(
        held, NEGOTIATED,
        "the device must be left holding the negotiated size, not the last one probed"
    );

    drop(stream);
    drop(device);
    cam.stop().await;
}

/// Every size the library picks itself is a multiple of 4: the interface's MTU,
/// also below the smallest size that is probed, and a size the path carries as
/// it is. A size the caller set stands where nothing is probed.
#[tokio::test]
async fn test_sizes_picked_by_the_library_are_multiples_of_4() {
    // `target_mtu` only lowers the MTU of the interface: 1500 for Windows' loopback.
    let jumbo = gige::mtu(&loopback_iface()).bytes().min(8950) / 4 * 4;
    for (mtu, explicit, probe, expected) in [
        (Some(1450), None, true, 1448),
        (Some(8950), None, true, jumbo),
        (Some(8950), None, false, jumbo),
        (None, Some(8999), true, 8996),
        (None, Some(1450), true, 1450),
        (None, Some(8999), false, 8999),
    ] {
        let case = format!("MTU {mtu:?}, size {explicit:?}, probe {probe}");
        let cam = common::TestCamera::start_with(|b| b.max_on_wire(16_000)).await;
        let device_info = discover_fake().await;
        let (stream, mut device) = build_stream_keeping_device(&device_info, |b| {
            let b = b.probe(probe);
            match (mtu, explicit) {
                (Some(mtu), _) => b.auto_packet_size().target_mtu(mtu),
                (_, Some(size)) => b.packet_size(size),
                _ => b,
            }
        })
        .await;
        assert_eq!(stream.params().packet_size, expected, "{case}");
        let held = device.get_stream_packet_size(0).await.expect("read back");
        assert_eq!(held, expected, "{case}");
        drop(stream);
        drop(device);
        cam.stop().await;
    }
}

/// A device that answers no test packet must be left as it was found.
///
/// The control probe writes [`PROBE_FLOOR`]-worth of bytes into
/// `GevSCPSPacketSize` before it can learn anything, so "change nothing" is not
/// the same as "return early" — the register has already moved. Without the
/// write-back, every camera that has never implemented test packets ends up
/// configured at 1500 while the host strides at the size it asked for, and no
/// frame completes. That is the common path, not an edge case.
#[tokio::test]
async fn test_probe_restores_the_requested_size_when_no_test_packet_returns() {
    const REQUESTED: u32 = 9000;

    let _cam = common::TestCamera::start_with(|b| b.max_on_wire(0)).await;
    let device_info = discover_fake().await;

    let (stream, mut device) =
        build_stream_keeping_device(&device_info, |b| b.packet_size(REQUESTED)).await;

    assert_eq!(stream.params().packet_size, REQUESTED);

    let held = device
        .get_stream_packet_size(0)
        .await
        .expect("read GevSCPSPacketSize back");
    assert_eq!(
        held, REQUESTED,
        "a silent device must keep the requested size, not the probe's control size"
    );

    drop(stream);
    drop(device);
    _cam.stop().await;
}

/// When no test packet comes back at all, the requested size stands.
///
/// This is the regression that matters most about `SR-13`. Most cameras have
/// worked for years without ever being asked for a test packet, and a probe
/// that read "no answer" as "too big" would walk every one of them down to
/// 1500 — turning a fix for one link into a throughput collapse everywhere
/// else. The control probe at the floor exists precisely so silence is
/// diagnosed as silence rather than as narrowness.
///
/// The fake is configured to drop every test packet, which is indistinguishable
/// on the wire from a device that ignores the request — and deliberately so:
/// the probe cannot tell those apart and must not need to. Both mean "no
/// evidence", and the safe reading of no evidence is to change nothing.
#[tokio::test]
async fn test_probe_leaves_the_size_alone_when_no_test_packet_returns() {
    let _cam = common::TestCamera::start_with(|b| b.max_on_wire(0)).await;
    let device_info = discover_fake().await;

    let (frame_stream, _camera) = setup_stream_sized(&device_info, Some(9000)).await;

    assert_eq!(
        frame_stream.params().packet_size,
        9000,
        "a device that answers no test packet must keep the requested size"
    );

    drop(frame_stream);
    drop(_camera);
    _cam.stop().await;
}

/// `StreamOptions::probe(false)` is `StreamBuilder::probe(false)` for
/// `Camera::open_stream`: the requested size stands, written once, and the
/// camera is asked for no test packet. Behind a path narrower than the
/// request, the default negotiates down and `probe(false)` does not.
#[test]
fn stream_options_can_turn_the_probe_off() {
    use viva_fake_gige::GvcpCommand;
    use viva_genicam::StreamOptions;

    const PATH_CEILING: u32 = 4000;
    const REQUESTED: u32 = 4096;

    let fake_runtime = tokio::runtime::Runtime::new().expect("runtime for the fake");
    let cam = fake_runtime.block_on(common::TestCamera::start_with(|b| {
        b.max_on_wire(PATH_CEILING)
    }));
    let info = gige::DeviceInfo::from_ip(std::net::Ipv4Addr::LOCALHOST);
    let mut camera = viva_genicam::blocking::connect(&info).expect("connect");
    let requested = || {
        StreamOptions::new()
            .iface(loopback_iface())
            .packet_size(REQUESTED)
    };

    let probed = camera.open_stream(requested()).expect("open the stream");
    assert_eq!(
        probed.params().packet_size,
        PATH_CEILING,
        "the probe is on by default"
    );
    drop(probed);

    let scps = gige::consts::STREAM_CHANNEL_BASE + gige::consts::STREAM_PACKET_SIZE;
    cam.fake().commands().reset();
    let literal = camera
        .open_stream(requested().probe(false))
        .expect("open the stream");
    assert_eq!(literal.params().packet_size, REQUESTED);
    assert_eq!(
        cam.fake().commands().at(GvcpCommand::WriteReg, scps),
        1,
        "the requested size is written once, and no test packet is asked for"
    );
    drop(literal);

    // The default policy starts from the size the camera holds, and keeps it.
    cam.fake().commands().reset();
    let preserved = camera
        .open_stream(StreamOptions::new().iface(loopback_iface()).probe(false))
        .expect("open the stream");
    assert_eq!(preserved.params().packet_size, REQUESTED);
    assert_eq!(cam.fake().commands().at(GvcpCommand::WriteReg, scps), 0);

    drop(preserved);
    drop(camera);
    fake_runtime.block_on(cam.stop());
}

/// A camera may still be sending an earlier acquisition when a new stream's
/// channel is configured. What arrives before the stream is open is not part
/// of it. The path probe discarded that while it waited for its test packets,
/// so this opens a stream with the probe off, and one at a size too small to
/// be probed. The camera takes 400 ms to say whether it can resend, and sends
/// several frames meanwhile.
#[test]
fn a_stream_does_not_start_with_frames_sent_before_it_was_open() {
    use viva_genicam::StreamOptions;

    let fake_runtime = tokio::runtime::Runtime::new().expect("runtime for the fake");
    let cam = fake_runtime.block_on(common::TestCamera::start_with(|b| {
        b.delay_ack(gige::consts::GVCP_CAPABILITY, Duration::from_millis(400))
    }));
    let info = gige::DeviceInfo::from_ip(std::net::Ipv4Addr::LOCALHOST);
    for options in [
        StreamOptions::new().packet_size(4000).probe(false),
        StreamOptions::new().packet_size(1500),
    ] {
        let mut camera = viva_genicam::blocking::connect(&info).expect("connect");
        let before = cam.fake().blocks_sent();
        camera.acquisition_start().expect("an earlier acquisition");
        let mut stream = camera
            .open_stream(options.iface(loopback_iface()))
            .expect("open the stream");
        let sent = cam.fake().blocks_sent() - before;
        let first = stream
            .next_frame_blocking(Duration::from_secs(5))
            .expect("a frame")
            .expect("the stream is open");
        // Half, not all: a frame or two may be sent before `sent` is read.
        assert!(
            first.block_id > sent / 2,
            "the stream began with block {} of the {sent} sent before it was open",
            first.block_id
        );
        camera.acquisition_stop().expect("stop");
    }
    fake_runtime.block_on(cam.stop());
}

/// Check the fake's GVSP **bytes** against the specification's field tables,
/// with none of our own receive path in between (backlog `TC-04`, ADR-0019).
///
/// `viva-gige`'s unit tests already assert the *parser* against golden bytes.
/// This is the other direction, and the one that catches the failure mode the
/// ADR exists for: producer and consumer agreeing with each other while both
/// disagree with the standard. That has happened three times here — the SCPS
/// overhead, unaligned READMEM, and the Discovery ACK MAC offset in #57 — and
/// each time every test passed.
///
/// So the datagrams are read from a plain `UdpSocket` this test binds itself,
/// configured through `GigeDevice` directly. `StreamBuilder`, `Stream`,
/// `FrameStream` and `gvsp::parse_packet_ref` are all deliberately absent; a round
/// trip through them would prove only that they agree with the fake.
#[tokio::test]
async fn test_fake_gvsp_packets_match_spec_layout() {
    use tokio::net::UdpSocket;

    const PACKET_SIZE: u32 = 1500;
    // GevSCPSPacketSize counts the IP datagram, so a data packet carries
    // packet_size - (20 IP + 8 UDP + 8 GVSP) bytes of image.
    const PAYLOAD_STRIDE: usize = PACKET_SIZE as usize - 36;

    // A deliberately small frame: 8 192 Mono8 bytes is six data packets, five
    // full and one partial, which is every stride case the assertions below
    // check. The default 640x480 is 210 packets, and a block is only usable
    // here if *all* of them arrive — on Windows CI loopback dropped at least
    // one from every block for 20 s and the test timed out with no block
    // captured. Fewer packets per block is what makes a whole block likely,
    // not a longer deadline.
    const WIDTH: u32 = 256;
    const HEIGHT: u32 = 32;

    let _cam = common::TestCamera::start_with(|builder| builder.width(WIDTH).height(HEIGHT)).await;
    let device_info = discover_fake().await;
    let control_addr = std::net::SocketAddr::new(device_info.ip.into(), gige::GVCP_PORT);

    let xml = viva_genapi_xml::fetch_and_load_xml({
        let addr = control_addr;
        move |address, length| async move {
            let mut dev = gige::GigeDevice::open(addr)
                .await
                .map_err(viva_genapi_xml::XmlError::transport)?;
            dev.read_mem(address, length)
                .await
                .map_err(viva_genapi_xml::XmlError::transport)
        }
    })
    .await
    .expect("fetch XML");
    let model = viva_genapi_xml::parse(&xml).expect("parse XML");
    let nodemap = viva_genicam::genapi::NodeMap::try_from_xml(model).expect("build nodemap");

    // Our own socket, so nothing of ours touches the bytes.
    let sink = UdpSocket::bind("127.0.0.1:0")
        .await
        .expect("bind GVSP sink");
    let sink_port = sink.local_addr().expect("sink addr").port();

    let mut device = gige::GigeDevice::open(control_addr)
        .await
        .expect("open device");
    device.claim_control().await.expect("claim control");
    device
        .set_stream_destination(0, std::net::Ipv4Addr::LOCALHOST, sink_port)
        .await
        .expect("set stream destination");
    device
        .set_stream_packet_size(0, PACKET_SIZE)
        .await
        .expect("set packet size");

    let handle = tokio::runtime::Handle::current();
    let camera = Arc::new(Mutex::new(Camera::new(
        GigeRegisterIo::new(handle, device),
        nodemap,
    )));

    let cam = camera.clone();
    tokio::task::spawn_blocking(move || {
        cam.lock().unwrap().acquisition_start().expect("start");
    })
    .await
    .unwrap();

    // Collect blocks until one arrives whole.
    //
    // UDP on loopback does drop datagrams: Windows CI lost a trailer here on
    // the first run, and the collector ran on into the next block and compared
    // its packets against the previous block's id. An incomplete block is a
    // flaky test rather than a real finding, so discard it and follow the next
    // one — while keeping every assertion strict on the block that is kept.
    //
    // The completeness filter is deliberately weak: it checks only that the
    // trailer's packet id accounts for every data packet, i.e. that nothing
    // went missing. Each packet's own id, the stride and the byte total are
    // asserted below and are not implied by that count.
    let block_id_of = |pkt: &[u8]| u16::from_be_bytes([pkt[2], pkt[3]]);
    let packet_id_of = |pkt: &[u8]| u32::from_be_bytes([0, pkt[5], pkt[6], pkt[7]]);

    /// One GVSP block as it arrived: leader, data packets in receipt order,
    /// trailer.
    struct Block {
        leader: Vec<u8>,
        payloads: Vec<Vec<u8>>,
        trailer: Vec<u8>,
    }

    let mut captured: Option<Block> = None;
    let mut leader: Vec<u8> = Vec::new();
    let mut payloads: Vec<Vec<u8>> = Vec::new();
    let mut buf = vec![0u8; 4096];
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    while captured.is_none() && tokio::time::Instant::now() < deadline {
        let Ok(Ok((len, _))) =
            tokio::time::timeout(Duration::from_secs(3), sink.recv_from(&mut buf)).await
        else {
            break;
        };
        let pkt = buf[..len].to_vec();
        // Byte 4: the low nibble is the packet format, the high bit is the
        // extended-block-ID flag. Dispatch on the nibble so a future fake that
        // sets the flag fails the explicit assertion below rather than timing
        // out here with nothing to say.
        let same_block = !leader.is_empty() && block_id_of(&pkt) == block_id_of(&leader);
        match pkt[4] & 0x0F {
            // A leader always begins a fresh block; if one was in progress it
            // lost its trailer.
            0x01 => {
                leader = pkt;
                payloads.clear();
            }
            0x03 if same_block => payloads.push(pkt),
            0x02 if same_block => {
                if packet_id_of(&pkt) == payloads.len() as u32 + 1 {
                    captured = Some(Block {
                        leader: std::mem::take(&mut leader),
                        payloads: std::mem::take(&mut payloads),
                        trailer: pkt,
                    });
                } else {
                    leader.clear();
                    payloads.clear();
                }
            }
            _ => {}
        }
    }
    let cam = camera.clone();
    tokio::task::spawn_blocking(move || {
        let _ = cam.lock().unwrap().acquisition_stop();
    })
    .await
    .unwrap();

    let Block {
        leader,
        payloads,
        trailer,
    } = captured.expect("no complete GVSP block arrived within the deadline");
    assert!(!payloads.is_empty(), "a block with no data packets");

    let be16 = |b: &[u8], at: usize| u16::from_be_bytes([b[at], b[at + 1]]);
    let be32 = |b: &[u8], at: usize| u32::from_be_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]]);

    // ── Data Leader ────────────────────────────────────────────────────────
    // Standard 8-byte header: status(2) block_id(2) format(1) packet_id(3),
    // then a 36-byte image leader payload.
    assert_eq!(leader.len(), 44, "8-byte header + 36-byte image leader");
    assert_eq!(be16(&leader, 0), 0x0000, "status at offset 0");
    let block_id = be16(&leader, 2);
    assert_ne!(block_id, 0, "block id at offset 2 (0 is reserved)");
    assert_eq!(leader[4], 0x01, "packet format at offset 4: leader");
    assert_eq!(
        u32::from_be_bytes([0, leader[5], leader[6], leader[7]]),
        0,
        "the leader is packet 0 of its block"
    );
    assert_eq!(be16(&leader, 8), 0, "reserved at offset 8");
    assert_eq!(
        be16(&leader, 10),
        0x0001,
        "payload type at offset 10: image"
    );
    // Offset 12..20 is the timestamp; the fake's clock is free-running, so
    // assert only that it is set rather than pinning a value.
    assert_ne!(
        u64::from_be_bytes(leader[12..20].try_into().unwrap()),
        0,
        "timestamp at offset 12"
    );
    assert_eq!(
        be32(&leader, 20),
        0x0108_0001,
        "pixel format at offset 20: Mono8"
    );
    assert_eq!(be32(&leader, 24), WIDTH, "size_x at offset 24");
    assert_eq!(be32(&leader, 28), HEIGHT, "size_y at offset 28");
    assert_eq!(be32(&leader, 32), 0, "offset_x at offset 32");
    assert_eq!(be32(&leader, 36), 0, "offset_y at offset 36");
    assert_eq!(be16(&leader, 40), 0, "padding_x at offset 40");
    assert_eq!(be16(&leader, 42), 0, "padding_y at offset 42");

    // ── Data Payload ───────────────────────────────────────────────────────
    // Image bytes begin immediately after the 8-byte header — no payload-type
    // field, unlike the leader and trailer.
    for (i, pkt) in payloads.iter().enumerate() {
        assert_eq!(be16(pkt, 0), 0x0000, "status, packet {i}");
        assert_eq!(be16(pkt, 2), block_id, "same block id, packet {i}");
        assert_eq!(pkt[4], 0x03, "packet format: payload, packet {i}");
        assert_eq!(
            u32::from_be_bytes([0, pkt[5], pkt[6], pkt[7]]),
            i as u32 + 1,
            "data packets are numbered from 1, the leader being 0"
        );
    }
    // Every packet but the last carries a full stride. This is the accounting
    // that was wrong in both the fake and the receiver at once — they
    // subtracted different overheads and agreed anyway, because each only ever
    // talked to the other.
    for pkt in &payloads[..payloads.len() - 1] {
        assert_eq!(
            pkt.len() - 8,
            PAYLOAD_STRIDE,
            "a full data packet carries packet_size - 36 image bytes"
        );
    }
    let total: usize = payloads.iter().map(|p| p.len() - 8).sum();
    assert_eq!(
        total,
        (WIDTH * HEIGHT) as usize,
        "the data packets must carry exactly one Mono8 frame"
    );

    // ── Data Trailer ───────────────────────────────────────────────────────
    assert_eq!(be16(&trailer, 0), 0x0000, "status at offset 0");
    assert_eq!(be16(&trailer, 2), block_id, "same block id");
    assert_eq!(trailer[4], 0x02, "packet format at offset 4: trailer");
    assert_eq!(
        u32::from_be_bytes([0, trailer[5], trailer[6], trailer[7]]),
        payloads.len() as u32 + 1,
        "the trailer closes the block after the last data packet"
    );
    assert_eq!(be16(&trailer, 8), 0, "reserved at offset 8");
    assert_eq!(
        be16(&trailer, 10),
        0x0001,
        "payload type at offset 10, not offset 2 — the TC-17 defect"
    );
    assert_eq!(be32(&trailer, 12), HEIGHT, "size_y at offset 12");

    drop(camera);
    _cam.stop().await;
}

/// The DX-09 warning must actually reach the log.
///
/// `SilenceWatch` itself is unit-tested; what this covers is the wiring into
/// the receive loop — which differs by platform, and needed a poll deadline on
/// `recv` off Windows before the loop could turn at all while nothing arrived.
///
/// The stream is built and then never given an `AcquisitionStart`, so not one
/// GVSP datagram arrives — the shape of a firewall block or a control privilege
/// held elsewhere, which is what the "no GVSP packet" verdict names.
#[tokio::test]
async fn test_silent_stream_warns_and_names_the_candidates() {
    let capture = captured_warnings();

    let _cam = common::TestCamera::start().await;
    let device_info = discover_fake().await;

    let (mut frame_stream, _camera) = setup_stream_sized(&device_info, Some(1500)).await;

    // Acquisition is deliberately never started, so this can only time out.
    let outcome = tokio::time::timeout(Duration::from_secs(5), frame_stream.next_frame()).await;
    assert!(
        outcome.is_err(),
        "a camera that was never told to acquire must not produce a frame"
    );

    let log = String::from_utf8_lossy(&capture.0.lock().unwrap().clone()).into_owned();
    assert!(
        log.contains("no GVSP packet has arrived"),
        "the receive loop must emit the DX-09 warning; captured log was:\n{log}"
    );
    // The value of the warning is the list, not the fact of it.
    for candidate in ["firewall", "control privilege", "trigger", "1500"] {
        assert!(
            log.contains(candidate),
            "the warning must name '{candidate}'; captured log was:\n{log}"
        );
    }

    drop(frame_stream);
    drop(_camera);
    _cam.stop().await;
}

/// An explicitly configured packet size must be bounded like the probed one.
///
/// `best_packet_size` clamps the MTU to what an IPv4 datagram can carry, but
/// `--packet-size` bypassed that (the leftover in backlog TC-08) and reached
/// `GevSCPSPacketSize`, whose size field is 16 bits — so `--packet-size 70000`
/// silently configured 4 464 and produced a stream nobody could explain.
#[tokio::test]
async fn test_oversized_packet_size_is_refused_not_truncated() {
    let _cam = common::TestCamera::start().await;
    let device_info = discover_fake().await;

    let control_addr = std::net::SocketAddr::new(device_info.ip.into(), gige::GVCP_PORT);
    let mut device = gige::GigeDevice::open(control_addr)
        .await
        .expect("open device");
    device.claim_control().await.expect("claim control");

    // `Stream` is not `Debug`, so unwrap the result by hand rather than via
    // `expect_err`.
    let message = match viva_genicam::StreamBuilder::new(&mut device)
        .iface(loopback_iface())
        .packet_size(70_000)
        .build()
        .await
    {
        Ok(_) => panic!("a packet size wider than GevSCPSPacketSize must be refused"),
        Err(err) => err.to_string(),
    };
    assert!(
        message.contains("70000") && message.contains("65535"),
        "the error must name both the value and the bound, got: {message}"
    );

    drop(device);
    _cam.stop().await;
}

#[tokio::test]
async fn test_stream_receives_frames() {
    let _cam = common::TestCamera::start().await;
    let device_info = discover_fake().await;

    let (mut frame_stream, camera) = setup_stream(&device_info).await;

    // Start acquisition.
    let cam = camera.clone();
    tokio::task::spawn_blocking(move || {
        let mut cam = cam.lock().unwrap();
        cam.acquisition_start().expect("start acquisition");
    })
    .await
    .unwrap();

    // Receive at least one frame.
    let frame = tokio::time::timeout(Duration::from_secs(5), frame_stream.next_frame())
        .await
        .expect("timeout waiting for frame")
        .expect("frame error")
        .expect("stream ended without a frame");

    assert!(frame.width > 0, "frame width should be positive");
    assert!(frame.height > 0, "frame height should be positive");

    // Mono8: the payload must be exactly width*height bytes. A mismatch means
    // the reassembly stride disagrees with the sender's packet chunking
    // (e.g. GevSCPSPacketSize header-overhead accounting).
    let expected_len = (frame.width * frame.height) as usize;
    assert_eq!(
        frame.payload.len(),
        expected_len,
        "frame payload length must match width*height for Mono8"
    );
    // The test pattern is non-constant; an all-identical payload means the
    // image data never actually landed in the buffer.
    let first = frame.payload[0];
    assert!(
        frame.payload.iter().any(|&b| b != first),
        "frame payload should contain a non-constant test pattern"
    );

    let cam = camera.clone();
    tokio::task::spawn_blocking(move || {
        let mut cam = cam.lock().unwrap();
        cam.acquisition_stop().expect("stop acquisition");
    })
    .await
    .unwrap();

    drop(frame_stream);
    drop(camera);
    _cam.stop().await;
}

/// A stream whose time sync has no samples has no device-to-host mapping, so
/// a frame's host time is unknown — not the wall clock. Python handed every
/// GigE stream such a sync, and `frame.ts_host` was `SystemTime::now()`
/// passed off as a device-mapped time (backlog DOC-11).
#[tokio::test]
async fn an_uncalibrated_stream_reports_no_host_time() {
    let _cam = common::TestCamera::start().await;
    let device_info = discover_fake().await;
    let (mut frame_stream, camera) = setup_stream(&device_info).await;
    frame_stream.set_time_sync(viva_genicam::TimeSync::new());

    let cam = camera.clone();
    tokio::task::spawn_blocking(move || cam.lock().unwrap().acquisition_start().unwrap())
        .await
        .unwrap();
    let frame = tokio::time::timeout(Duration::from_secs(5), frame_stream.next_frame())
        .await
        .expect("timeout waiting for frame")
        .expect("frame error")
        .expect("stream ended without a frame");
    let cam = camera.clone();
    tokio::task::spawn_blocking(move || cam.lock().unwrap().acquisition_stop().unwrap())
        .await
        .unwrap();

    assert_eq!(
        frame.ts_host, None,
        "an unmapped device time became {:?}",
        frame.ts_host
    );

    drop(frame_stream);
    drop(camera);
    _cam.stop().await;
}

/// Once calibrated, a frame's host time is its device time mapped through the
/// fit: close to now, since the frame has just been taken.
#[tokio::test(flavor = "multi_thread")]
async fn a_calibrated_stream_maps_device_time_to_host_time() {
    let _cam = common::TestCamera::start().await;
    let device_info = discover_fake().await;
    let (mut frame_stream, camera) = setup_stream(&device_info).await;

    let cam = camera.clone();
    let sync = tokio::task::spawn_blocking(move || {
        let mut cam = cam.lock().unwrap();
        tokio::runtime::Handle::current()
            .block_on(cam.time_calibrate(4, 10))
            .expect("calibrate");
        cam.acquisition_start().unwrap();
        cam.time_sync().clone()
    })
    .await
    .unwrap();
    frame_stream.set_time_sync(sync);

    let frame = tokio::time::timeout(Duration::from_secs(5), frame_stream.next_frame())
        .await
        .expect("timeout waiting for frame")
        .expect("frame error")
        .expect("stream ended without a frame");
    let cam = camera.clone();
    tokio::task::spawn_blocking(move || cam.lock().unwrap().acquisition_stop().unwrap())
        .await
        .unwrap();

    let host = frame
        .ts_host
        .expect("a calibrated stream maps the frame's time");
    let skew = match std::time::SystemTime::now().duration_since(host) {
        Ok(behind) => behind,
        Err(ahead) => ahead.duration(),
    };
    assert!(
        skew < Duration::from_secs(5),
        "host time {host:?} is {skew:?} from now"
    );

    drop(frame_stream);
    drop(camera);
    _cam.stop().await;
}

/// EVT data uses an IMAGE leader on the TRT009S-E, but its Size X/Size Y
/// fields do not describe a fixed-size image. Exercise the complete receiver
/// path with a deliberately short payload relative to EVT 3.0's 16-bit unit:
/// the block must be delivered as event data, and the established frame API
/// must continue to expose the same wire bytes for existing callers.
#[tokio::test]
async fn test_evt30_stream_is_classified_without_breaking_next_frame() {
    use viva_genicam::StreamBlock;
    use viva_genicam::pfnc::PixelFormat;

    const WIDTH: u32 = 16;
    const HEIGHT: u32 = 4;
    let _cam = common::TestCamera::start_with(|builder| {
        builder
            .width(WIDTH)
            .height(HEIGHT)
            .pixel_format(PixelFormat::VendorLucidEvsEvt30.code())
    })
    .await;
    let device_info = discover_fake().await;
    let (mut frame_stream, camera) = setup_stream(&device_info).await;

    let cam = camera.clone();
    tokio::task::spawn_blocking(move || {
        cam.lock().unwrap().acquisition_start().expect("start");
    })
    .await
    .unwrap();

    let generic = tokio::time::timeout(Duration::from_secs(5), frame_stream.next_block())
        .await
        .expect("timeout waiting for EVT block")
        .expect("stream error")
        .expect("stream ended without an EVT block");
    assert_eq!(generic.payload().len(), (WIDTH * HEIGHT) as usize);
    assert_eq!(generic.width(), None);
    assert_eq!(generic.height(), None);

    let StreamBlock::Evs(events) = StreamBlock::from(generic) else {
        panic!("EVT 3.0 data must be classified separately from image frames");
    };
    assert_eq!(events.format, viva_genicam::EvsFormat::Evt30);
    assert_eq!(
        (events.leader_size_x, events.leader_size_y),
        (WIDTH, HEIGHT)
    );
    assert_eq!(events.trailer_size_y, HEIGHT);
    assert_eq!(events.payload.len(), (WIDTH * HEIGHT) as usize);
    assert!(events.ts_dev.is_some());

    let legacy = tokio::time::timeout(Duration::from_secs(5), frame_stream.next_frame())
        .await
        .expect("timeout waiting for legacy EVT frame")
        .expect("stream error")
        .expect("stream ended without a legacy EVT frame");
    assert_eq!(legacy.pixel_format, PixelFormat::VendorLucidEvsEvt30);
    assert_eq!((legacy.width, legacy.height), (WIDTH, HEIGHT));
    assert_eq!(legacy.payload.len(), (WIDTH * HEIGHT) as usize);

    let cam = camera.clone();
    tokio::task::spawn_blocking(move || {
        cam.lock().unwrap().acquisition_stop().expect("stop");
    })
    .await
    .unwrap();

    drop(events);
    drop(frame_stream);
    drop(camera);
    _cam.stop().await;
}

/// Chunk features read through GenApi from a streamed frame (GA-12, TC-06):
/// chunk mode turned on through the nodemap, a frame received, and each
/// `Chunk*` feature read from that frame's own chunk — at the offset and in
/// the byte order the fake's XML declares, with nothing read from the device.
///
/// The fake lays chunks out in the GigE Vision layout (data, then a 32-bit
/// big-endian ID and length) with its own encoder; the client finds them by
/// scanning from the end. Each value is checked against something the chunk
/// cannot have copied from the client: the leader's timestamp, the block id,
/// the exposure the test set, the image's own size.
#[tokio::test]
async fn test_chunk_features_read_through_genapi_from_a_streamed_frame() {
    use viva_genicam::ChunkConfig;

    let _cam = common::TestCamera::start().await;
    let device_info = discover_fake().await;

    let (mut frame_stream, camera) = setup_stream(&device_info).await;

    let cam = camera.clone();
    tokio::task::spawn_blocking(move || {
        let mut cam = cam.lock().unwrap();
        cam.set("ExposureTime", "1234.5").expect("set exposure");
        cam.configure_chunks(&ChunkConfig {
            selectors: vec![
                "Timestamp".to_string(),
                "ExposureTime".to_string(),
                "FrameID".to_string(),
                "ImageInfo".to_string(),
            ],
            active: true,
        })
        .expect("configure chunks");
        cam.acquisition_start().expect("start acquisition");
    })
    .await
    .unwrap();

    let frame = tokio::time::timeout(Duration::from_secs(5), frame_stream.next_frame())
        .await
        .expect("timeout waiting for frame")
        .expect("frame error")
        .expect("stream ended without a frame");

    assert_eq!(frame.payload_type, 0x4001, "image with extended chunk data");
    // The image is the first chunk, delivered without the chunks after it.
    assert_eq!(
        frame.payload.len(),
        (frame.width * frame.height) as usize,
        "the frame's payload is the image alone"
    );
    let chunks = frame.chunks.as_ref().expect("the frame carried chunks");
    assert_eq!(
        chunks.ids().collect::<Vec<_>>(),
        vec![
            0x0000_0001,
            0x0000_0002,
            0x0000_0003,
            0x0504_0003,
            0xA5A5_0100
        ],
        "the image chunk, then the four enabled chunks, by their 32-bit IDs"
    );

    let cam = camera.clone();
    let frame_for_read = frame.clone();
    let values = tokio::task::spawn_blocking(move || {
        let mut cam = cam.lock().unwrap();
        let values = cam.chunk_features(&frame_for_read);
        // Detached once read: the value does not outlive the frame.
        let after = cam.get("ChunkFrameID");
        (values, after)
    })
    .await
    .unwrap();
    let (values, after) = values;
    let values: std::collections::BTreeMap<String, String> = values
        .into_iter()
        .map(|(name, value)| (name, value.expect("chunk feature readable")))
        .collect();
    assert_eq!(
        values.get("ChunkTimestamp").map(String::as_str),
        Some(frame.ts_dev.expect("leader timestamp").to_string().as_str()),
        "ChunkTimestamp is the leader's timestamp"
    );
    assert_eq!(
        values.get("ChunkFrameID").map(String::as_str),
        Some(frame.block_id.to_string().as_str()),
        "ChunkFrameID is the block id"
    );
    assert_eq!(
        values.get("ChunkExposureTime").map(String::as_str),
        Some("1234.5")
    );
    assert_eq!(
        values.get("ChunkWidth").map(String::as_str),
        Some(frame.width.to_string().as_str())
    );
    assert_eq!(
        values.get("ChunkHeight").map(String::as_str),
        Some(frame.height.to_string().as_str())
    );
    assert_eq!(
        values.get("ChunkImageLength").map(String::as_str),
        Some(frame.payload.len().to_string().as_str()),
        "ChunkImageLength, at address -4, counts from the end of its chunk"
    );
    assert!(
        after.is_err(),
        "a chunk feature with no frame attached must not read: {after:?}"
    );

    let cam = camera.clone();
    tokio::task::spawn_blocking(move || {
        let mut cam = cam.lock().unwrap();
        cam.acquisition_stop().expect("stop acquisition");
    })
    .await
    .unwrap();

    drop(frame_stream);
    drop(camera);
    _cam.stop().await;
}

/// A camera that sends chunk-mode frames as GigE Vision 1.x's extended chunk
/// data (`0x0005`), as an Allied Vision Manta G-125B does: the receive engine
/// assembled none of them, and a stream with chunk mode on delivered nothing.
/// The frame is the image, with its chunks and the lines the trailer's
/// Size Y reports.
#[tokio::test]
async fn test_gige_vision_1_extended_chunk_data_is_an_image_with_chunks() {
    use viva_genicam::ChunkConfig;

    let _cam = common::TestCamera::start_with(|b| {
        b.chunk_payload_type(viva_fake_gige::PAYLOAD_TYPE_EXTENDED_CHUNK_DATA)
    })
    .await;
    let device_info = discover_fake().await;
    let (mut frame_stream, camera) = setup_stream(&device_info).await;
    let cam = camera.clone();
    tokio::task::spawn_blocking(move || {
        let mut cam = cam.lock().unwrap();
        cam.configure_chunks(&ChunkConfig {
            selectors: vec!["Timestamp".to_string()],
            active: true,
        })
        .expect("configure chunks");
        cam.acquisition_start().expect("start acquisition");
    })
    .await
    .unwrap();
    let frame = next_frame_within(&mut frame_stream, "an 0x0005 frame").await;
    stop_acquisition(&camera).await;

    assert_eq!(frame.payload_type, 0x0005);
    assert_eq!(frame.status, viva_genicam::FrameStatus::Complete);
    assert_eq!(frame.payload.len(), (frame.width * frame.height) as usize);
    assert_eq!(frame.delivered_height, Some(frame.height));
    let chunks = frame.chunks.as_ref().expect("the frame carried chunks");
    assert_eq!(
        chunks.ids().collect::<Vec<_>>(),
        vec![0x0000_0001, 0x0000_0002]
    );

    drop(frame_stream);
    drop(camera);
    _cam.stop().await;
}

/// With chunk mode off, the frame is a plain image (`0x0001`) with no chunks.
///
/// The negative control for the test above: it is what makes a passing
/// `test_chunk_features_read_through_genapi_from_a_streamed_frame` mean chunks
/// were *enabled* rather than always present.
#[tokio::test]
async fn test_no_chunks_when_chunk_mode_is_off() {
    let _cam = common::TestCamera::start().await;
    let device_info = discover_fake().await;

    let (mut frame_stream, camera) = setup_stream(&device_info).await;

    let cam = camera.clone();
    tokio::task::spawn_blocking(move || {
        let mut cam = cam.lock().unwrap();
        cam.acquisition_start().expect("start acquisition");
    })
    .await
    .unwrap();

    let frame = tokio::time::timeout(Duration::from_secs(5), frame_stream.next_frame())
        .await
        .expect("timeout waiting for frame")
        .expect("frame error")
        .expect("stream ended without a frame");

    assert_eq!(frame.payload_type, 0x0001);
    assert!(frame.chunks.is_none(), "chunk mode is off: no chunks");

    let cam = camera.clone();
    tokio::task::spawn_blocking(move || {
        let mut cam = cam.lock().unwrap();
        cam.acquisition_stop().expect("stop acquisition");
    })
    .await
    .unwrap();

    drop(frame_stream);
    drop(camera);
    _cam.stop().await;
}

#[tokio::test]
async fn test_frame_dimensions_match() {
    let _cam = common::TestCamera::start().await;
    let device_info = discover_fake().await;

    let (mut frame_stream, camera) = setup_stream(&device_info).await;

    // Read expected dimensions.
    let expected_w: u32 = blocking_get(&camera, "Width")
        .await
        .expect("Width")
        .parse()
        .unwrap();
    let expected_h: u32 = blocking_get(&camera, "Height")
        .await
        .expect("Height")
        .parse()
        .unwrap();

    let cam = camera.clone();
    tokio::task::spawn_blocking(move || {
        let mut cam = cam.lock().unwrap();
        cam.acquisition_start().expect("start");
    })
    .await
    .unwrap();

    let frame = tokio::time::timeout(Duration::from_secs(5), frame_stream.next_frame())
        .await
        .expect("timeout")
        .expect("frame error")
        .expect("stream ended without a frame");

    assert_eq!(frame.width, expected_w, "frame width mismatch");
    assert_eq!(frame.height, expected_h, "frame height mismatch");
    assert_eq!(
        frame.payload.len(),
        (expected_w * expected_h) as usize,
        "Mono8 payload length must match Width*Height"
    );

    let cam = camera.clone();
    tokio::task::spawn_blocking(move || {
        let mut cam = cam.lock().unwrap();
        cam.acquisition_stop().expect("stop");
    })
    .await
    .unwrap();

    drop(frame_stream);
    drop(camera);
    _cam.stop().await;
}

#[tokio::test]
async fn test_full_lifecycle() {
    let _cam = common::TestCamera::start().await;
    let device_info = discover_fake().await;

    let (mut frame_stream, camera) = setup_stream(&device_info).await;

    let cam = camera.clone();
    tokio::task::spawn_blocking(move || {
        let mut cam = cam.lock().unwrap();
        cam.acquisition_start().expect("start");
    })
    .await
    .unwrap();

    // Receive 5 frames.
    for i in 0..5 {
        let frame = tokio::time::timeout(Duration::from_secs(5), frame_stream.next_frame())
            .await
            .unwrap_or_else(|_| panic!("timeout on frame {i}"))
            .unwrap_or_else(|e| panic!("error on frame {i}: {e}"))
            .unwrap_or_else(|| panic!("stream ended on frame {i}"));
        assert!(frame.width > 0);
        assert!(frame.height > 0);
        assert_eq!(
            frame.payload.len(),
            (frame.width * frame.height) as usize,
            "Mono8 payload length must match width*height on frame {i}"
        );
    }

    let cam = camera.clone();
    tokio::task::spawn_blocking(move || {
        let mut cam = cam.lock().unwrap();
        cam.acquisition_stop().expect("stop");
    })
    .await
    .unwrap();

    drop(frame_stream);
    drop(camera);

    _cam.stop().await;
}

// ---------------------------------------------------------------------------
// Phase 4: IP management
// ---------------------------------------------------------------------------

/// Helper: open a `GigeDevice` control connection to the fake camera.
async fn open_fake_device(device_info: &gige::DeviceInfo) -> gige::GigeDevice {
    use std::net::{IpAddr, SocketAddr};
    let addr = SocketAddr::new(IpAddr::V4(device_info.ip), gige::GVCP_PORT);
    gige::GigeDevice::open(addr).await.expect("open GigeDevice")
}

#[tokio::test]
async fn test_persistent_ip_roundtrip() {
    let _cam = common::TestCamera::start().await;
    let device_info = discover_fake().await;

    let mut device = open_fake_device(&device_info).await;
    device.claim_control().await.expect("claim control");

    let ip: std::net::Ipv4Addr = "192.168.10.50".parse().unwrap();
    let subnet: std::net::Ipv4Addr = "255.255.255.0".parse().unwrap();
    let gateway: std::net::Ipv4Addr = "192.168.10.1".parse().unwrap();

    device
        .write_persistent_ip(ip, subnet, gateway)
        .await
        .expect("write_persistent_ip");

    let (read_ip, read_subnet, read_gateway) = device
        .read_persistent_ip()
        .await
        .expect("read_persistent_ip");

    assert_eq!(read_ip, ip, "persistent IP roundtrip mismatch");
    assert_eq!(read_subnet, subnet, "persistent subnet roundtrip mismatch");
    assert_eq!(
        read_gateway, gateway,
        "persistent gateway roundtrip mismatch"
    );

    device
        .enable_persistent_ip()
        .await
        .expect("enable_persistent_ip");

    device.release_control().await.expect("release control");

    drop(device);
    _cam.stop().await;
}

// NOTE: FORCEIP integration test removed -- UDP broadcast from a loopback-bound
// socket does not reliably reach the fake camera across platforms (fails on macOS
// outright, times out on some Linux CI runners). The FORCEIP payload encoding is
// validated by the unit test `forceip_payload_encoding` in viva-gige/src/gvcp.rs.

// ── Action commands and events (TC-02, TC-03, TC-07) ────────────────────────

/// A matching `ACTION_CMD` is acknowledged; a non-matching one is ignored.
///
/// This is the test that could not exist before: the fake had no action
/// handler at all, so the client's opcode (0x0080 — `READREG`) and its 24-byte
/// payload were never contradicted by anything.
#[tokio::test]
async fn test_action_command_is_acknowledged() {
    let _cam = common::TestCamera::start().await;

    let params = gige::ActionParams {
        device_key: viva_fake_gige::FAKE_DEVICE_KEY,
        group_key: viva_fake_gige::FAKE_GROUP_KEY,
        group_mask: viva_fake_gige::FAKE_GROUP_MASK,
        scheduled_time: None,
    };
    let dest = std::net::SocketAddr::from(([127, 0, 0, 1], gige::GVCP_PORT));
    let summary = gige::send_action(dest, &params, 1000)
        .await
        .expect("send action");
    assert_eq!(summary.sent, 1);
    assert_eq!(
        summary.acks, 1,
        "fake camera did not acknowledge the action"
    );

    // A device the command is not addressed to stays silent.
    let other = gige::ActionParams {
        group_key: viva_fake_gige::FAKE_GROUP_KEY ^ 0xFFFF,
        ..params
    };
    let summary = gige::send_action(dest, &other, 300)
        .await
        .expect("send action");
    assert_eq!(
        summary.acks, 0,
        "camera answered an action addressed to another group"
    );

    _cam.stop().await;
}

/// The fake emits `GEV_EVENT_START_OF_TRANSFER` per frame; the client decodes
/// it off the wire with the right event id and a non-zero device timestamp.
///
/// Exercises the whole path: `EventSelector`/`EventNotification` through
/// GenApi, the message-channel bootstrap registers, `EVENT_CMD` on the wire,
/// and `EventStream`. None of it had a test before, because the fake emitted
/// no events at all.
#[tokio::test(flavor = "multi_thread")]
async fn test_event_stream_receives_start_of_transfer() {
    let _cam = common::TestCamera::start().await;
    let device_info = discover_fake().await;

    let (_frame_stream, mut camera) = setup_stream_owned(&device_info).await;
    let local: std::net::Ipv4Addr = [127, 0, 0, 1].into();
    let port = 10_020u16;

    // Enable two events, and expect the first one to still be enabled.
    // `EventNotification` is selected by `EventSelector`, so this writes the
    // same register twice; a device backing it with one word would answer
    // only for `EndOfTransfer` and this test would time out.
    camera
        .configure_events(local, port, &["StartOfTransfer", "EndOfTransfer"])
        .await
        .expect("configure events");
    let events = camera
        .open_event_stream(local, port)
        .await
        .expect("open event stream");

    let camera = Arc::new(Mutex::new(camera));
    let cam = camera.clone();
    tokio::task::spawn_blocking(move || {
        cam.lock().unwrap().acquisition_start().expect("start");
    })
    .await
    .unwrap();

    let event = tokio::time::timeout(Duration::from_secs(5), events.next())
        .await
        .expect("timed out waiting for an event")
        .expect("event");

    // 0x0005 is GEV_EVENT_START_OF_TRANSFER. A parser reading the id out of
    // the reserved word — as ours did — sees 0 here.
    assert_eq!(event.id, 0x0005, "event identifier");
    assert!(event.ts_dev > 0, "device timestamp should not be zero");
    assert!(event.data.is_empty(), "EVENT_CMD carries no event data");

    let cam = camera.clone();
    tokio::task::spawn_blocking(move || {
        cam.lock().unwrap().acquisition_stop().expect("stop");
    })
    .await
    .unwrap();

    drop(events);
    drop(_frame_stream);
    drop(camera);
    _cam.stop().await;
}

/// TC-42: an application that reads its events late costs the camera no
/// retransmission. The fake resends an unacknowledged event every `GevMCTT`
/// (40 ms) as an Allied Vision Manta G-125B does (100 ms); acknowledged only
/// at the read, a reader a second late made the Manta send one event twelve
/// times. Each event still arrives once.
#[tokio::test(flavor = "multi_thread")]
async fn a_late_event_reader_costs_the_camera_no_retransmission() {
    let cam = common::TestCamera::start().await;
    let device_info = discover_fake().await;

    let (mut frame_stream, mut camera) = setup_stream_owned(&device_info).await;
    let local: std::net::Ipv4Addr = [127, 0, 0, 1].into();
    let port = 10_024u16;
    camera
        .configure_events(local, port, &["ExposureEnd"])
        .await
        .expect("configure events");
    let events = camera
        .open_event_stream(local, port)
        .await
        .expect("open event stream");

    let camera = Arc::new(Mutex::new(camera));
    let cam_start = camera.clone();
    tokio::task::spawn_blocking(move || cam_start.lock().unwrap().acquisition_start())
        .await
        .unwrap()
        .expect("start");
    for _ in 0..3 {
        tokio::time::timeout(Duration::from_secs(5), frame_stream.next_frame())
            .await
            .expect("a frame")
            .expect("frame")
            .expect("stream open");
    }
    let cam_stop = camera.clone();
    tokio::task::spawn_blocking(move || cam_stop.lock().unwrap().acquisition_stop())
        .await
        .unwrap()
        .expect("stop");

    // Nobody reads for a second: 25 of the fake's timeouts.
    tokio::time::sleep(Duration::from_secs(1)).await;
    let mut blocks = Vec::new();
    while let Ok(Ok(event)) = tokio::time::timeout(Duration::from_millis(300), events.next()).await
    {
        blocks.push(event.block_id);
    }
    let sent = cam.fake().message_channel();
    assert!(!blocks.is_empty(), "events arrived");
    let mut distinct = blocks.clone();
    distinct.dedup();
    assert_eq!(distinct, blocks, "each event once");
    assert_eq!(
        sent.events,
        blocks.len() as u64,
        "every event the camera sent"
    );
    assert_eq!(
        sent.transmissions, sent.messages,
        "the camera sent each message once: {sent:?}"
    );
    assert_eq!(sent.acknowledged, sent.messages);
    assert_eq!(events.stats().retransmissions, 0);

    drop(events);
    drop(frame_stream);
    drop(camera);
    cam.stop().await;
}

/// An event feature read from a received event (GA-39): the fake sends an
/// `EVENTDATA` for ExposureEnd, and `EventExposureEndTimestamp` and
/// `EventExposureEndFrameID` read through GenApi from the port whose
/// `<EventID>` matches — the timestamp at 0x8 of the event as sent, header
/// included, the frame id in the event's data.
///
/// The fake timestamps the event like the block's leader and puts the block id
/// in the data, so both values are checked against the frame they belong to.
#[tokio::test(flavor = "multi_thread")]
async fn test_event_features_read_from_a_received_event() {
    let _cam = common::TestCamera::start().await;
    let device_info = discover_fake().await;

    let (mut frame_stream, mut camera) = setup_stream_owned(&device_info).await;
    let local: std::net::Ipv4Addr = [127, 0, 0, 1].into();
    let port = 10_021u16;

    camera
        .configure_events(local, port, &["ExposureEnd"])
        .await
        .expect("configure events");
    let events = camera
        .open_event_stream(local, port)
        .await
        .expect("open event stream");

    let camera = Arc::new(Mutex::new(camera));
    let cam = camera.clone();
    tokio::task::spawn_blocking(move || {
        cam.lock().unwrap().acquisition_start().expect("start");
    })
    .await
    .unwrap();

    let event = tokio::time::timeout(Duration::from_secs(5), events.next())
        .await
        .expect("timed out waiting for an event")
        .expect("event");
    assert_eq!(event.id, 0x9001, "the fake's ExposureEnd event id");
    assert_eq!(event.raw.len(), 16 + 8, "16-byte entry, then the frame id");

    // The frame the event belongs to.
    let frame = loop {
        let frame = tokio::time::timeout(Duration::from_secs(5), frame_stream.next_frame())
            .await
            .expect("timeout waiting for frame")
            .expect("frame error")
            .expect("stream ended");
        if frame.block_id == event.block_id {
            break frame;
        }
    };

    let cam = camera.clone();
    let event_for_read = event.clone();
    let (values, after) = tokio::task::spawn_blocking(move || {
        let mut cam = cam.lock().unwrap();
        let values = cam.event_features(&event_for_read);
        (values, cam.get("EventExposureEndTimestamp"))
    })
    .await
    .unwrap();
    let values: std::collections::BTreeMap<String, String> = values
        .into_iter()
        .map(|(name, value)| (name, value.expect("event feature readable")))
        .collect();
    assert_eq!(
        values.get("EventExposureEnd").map(String::as_str),
        Some("36865"),
        "the event id, 0x9001, read from offset 0x2"
    );
    assert_eq!(
        values.get("EventExposureEndTimestamp").map(String::as_str),
        Some(frame.ts_dev.expect("leader timestamp").to_string().as_str()),
        "the event's timestamp, from offset 0x8"
    );
    assert_eq!(
        values.get("EventExposureEndFrameID").map(String::as_str),
        Some(frame.block_id.to_string().as_str()),
        "the frame id, from the event data at 0x10"
    );
    assert!(after.is_err(), "detached after the read: {after:?}");

    let cam = camera.clone();
    tokio::task::spawn_blocking(move || {
        cam.lock().unwrap().acquisition_stop().expect("stop");
    })
    .await
    .unwrap();

    drop(events);
    drop(frame_stream);
    drop(camera);
    _cam.stop().await;
}

/// A camera with no `EventSelector`/`EventNotification` gets a clear error
/// rather than a write to an invented "notification mask" register.
#[tokio::test(flavor = "multi_thread")]
async fn test_enabling_unknown_event_fails_loudly() {
    let _cam = common::TestCamera::start().await;
    let device = discover_fake().await;

    let (mut camera, _xml) = connect_gige_with_xml(&device).await.expect("connect");
    let err = camera
        .configure_events([127, 0, 0, 1].into(), 10_021, &["NoSuchEvent"])
        .await
        .expect_err("enabling an unknown event should fail");
    let text = err.to_string();
    assert!(
        text.contains("NoSuchEvent"),
        "error should name the event: {text}"
    );

    drop(camera);
    _cam.stop().await;
}

/// Issue #140 / #112: an 8-byte register declared `<Sign>Unsigned</Sign>` whose
/// top bit is set. GenApi integers are `int64`, so there is nowhere else for
/// the value to go — it is reinterpreted as two's complement rather than
/// refused, which is what makes the node readable at all.
///
/// The fake's node is copied in shape from the FLIR BFS-PGE-31S4C-C
/// description in the vendor corpus, which is the model #140 was reported on.
#[tokio::test]
async fn test_full_width_unsigned_register_is_readable() {
    let _cam = common::TestCamera::start().await;
    let camera = connect_fake().await;

    // Asserted against the bytes the fake stores, not against our own encoder:
    // a round trip through the codec under test only proves it agrees with
    // itself.
    let raw = blocking_read_register(&camera, 0x20078, 8).await;
    assert_eq!(
        raw,
        vec![0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xED, 0x29, 0x79],
        "fake register bytes are not the expected two's-complement pattern"
    );

    let value = blocking_get(&camera, "GevIEEE1588OffsetFromMasterLatched_Val")
        .await
        .expect("read latched PTP offset");
    assert_eq!(value, "-1234567");

    drop(camera);
    _cam.stop().await;
}

/// GA-28: a plain `<IntReg>` declaring `<Endianess>LittleEndian</Endianess>`.
/// 311 such declarations across 16 of the 38 corpus documents were decoded
/// big-endian, because `NodeDecl::Integer` had nowhere to record the order and
/// the bitfield that would have carried it does not exist on an unmasked
/// register.
#[tokio::test]
async fn test_little_endian_registers_are_not_byte_swapped() {
    let _cam = common::TestCamera::start().await;
    let camera = connect_fake().await;

    // 0x12345678 little-endian on the wire. Read big-endian it is 0x78563412,
    // which is a plausible number and not an error — which is why this went
    // unnoticed.
    let raw = blocking_read_register(&camera, 0x20118, 4).await;
    assert_eq!(raw, vec![0xA0, 0x05, 0x00, 0x00]);
    let width = blocking_get(&camera, "ChunkWidth_Val")
        .await
        .expect("read chunk width");
    assert_eq!(
        width, "1440",
        "little-endian 4-byte register was byte-swapped"
    );

    let raw = blocking_read_register(&camera, 0x20110, 8).await;
    assert_eq!(raw, vec![0x78, 0x56, 0x34, 0x12, 0x00, 0x00, 0x00, 0x00]);
    let ticks = blocking_get(&camera, "ChunkTimestamp_Val")
        .await
        .expect("read chunk timestamp");
    assert_eq!(
        ticks, "305419896",
        "little-endian 8-byte register was byte-swapped"
    );

    drop(camera);
    _cam.stop().await;
}

// ---------------------------------------------------------------------------
// GVSP receive engine against the fake (ADR-0025)
// ---------------------------------------------------------------------------

/// Start acquisition on a camera shared with a blocking task.
async fn start_acquisition(camera: &Arc<Mutex<Camera<GigeRegisterIo>>>) {
    let cam = camera.clone();
    tokio::task::spawn_blocking(move || cam.lock().unwrap().acquisition_start().expect("start"))
        .await
        .unwrap();
}

/// Stop acquisition on a camera shared with a blocking task.
async fn stop_acquisition(camera: &Arc<Mutex<Camera<GigeRegisterIo>>>) {
    let cam = camera.clone();
    tokio::task::spawn_blocking(move || cam.lock().unwrap().acquisition_stop().expect("stop"))
        .await
        .unwrap();
}

async fn next_frame_within(
    frame_stream: &mut viva_genicam::FrameStream,
    what: &str,
) -> viva_genicam::Frame {
    tokio::time::timeout(Duration::from_secs(5), frame_stream.next_frame())
        .await
        .unwrap_or_else(|_| panic!("timeout waiting for {what}"))
        .expect("stream error")
        .unwrap_or_else(|| panic!("stream ended before {what}"))
}

/// A camera sending 20-byte extended-ID headers: every packet must land at
/// the 12-byte-shorter stride, which the 0.8 receiver got wrong.
#[tokio::test]
async fn test_extended_id_stream_assembles_at_its_own_stride() {
    let _cam = common::TestCamera::start_with(|b| b.extended_ids(true)).await;
    let device_info = discover_fake().await;
    let (mut frame_stream, camera) = setup_stream(&device_info).await;
    start_acquisition(&camera).await;
    let frame = next_frame_within(&mut frame_stream, "an extended-ID frame").await;
    stop_acquisition(&camera).await;
    assert_eq!(frame.status, viva_genicam::FrameStatus::Complete);
    assert_eq!(frame.payload.len(), (frame.width * frame.height) as usize);
    assert!(frame.block_id >= 1);

    drop(frame_stream);
    drop(camera);
    _cam.stop().await;
}

/// `GevSCPD` paces packets in timestamp ticks (1 GHz on the fake, from
/// bootstrap 0x093C/0x0940). 1.5 ms between 211 packets makes each frame take
/// about 320 ms — longer than the 100 ms block timeout, which counts from the
/// last packet and so must not fire.
#[tokio::test]
async fn test_a_paced_frame_longer_than_the_block_timeout_completes() {
    let _cam = common::TestCamera::start().await;
    let device_info = discover_fake().await;
    let (mut frame_stream, camera) = setup_stream_with(&device_info, Some(1500), |b| {
        b.packet_delay(Duration::from_micros(1500))
    })
    .await;
    let camera = Arc::new(Mutex::new(camera));

    // The tick frequency the pacing is converted with, read over the wire.
    let high = blocking_read_register(&camera, 0x093C, 4).await;
    let low = blocking_read_register(&camera, 0x0940, 4).await;
    let word = |b: Vec<u8>| u64::from(u32::from_be_bytes([b[0], b[1], b[2], b[3]]));
    assert_eq!((word(high) << 32) | word(low), 1_000_000_000);

    start_acquisition(&camera).await;
    let started = std::time::Instant::now();
    let frame = next_frame_within(&mut frame_stream, "a paced frame").await;
    let took = started.elapsed();
    stop_acquisition(&camera).await;
    assert_eq!(frame.status, viva_genicam::FrameStatus::Complete);
    assert_eq!(frame.payload.len(), (frame.width * frame.height) as usize);
    assert!(
        took >= Duration::from_millis(200),
        "pacing was not applied: the first frame took {took:?}"
    );

    drop(frame_stream);
    drop(camera);
    _cam.stop().await;
}

/// Every block the fake sends is complete, incomplete, missed or dropped to
/// backpressure on the host — under drops, a dropped block, repeats and
/// reordering scripted by packet id.
#[tokio::test]
async fn test_every_block_the_fake_sends_is_accounted_for() {
    use viva_fake_gige::{PacketScript, ScriptStep};
    let script = PacketScript::new()
        .step(ScriptStep::Drop {
            block: 2,
            packet: 5,
        })
        .step(ScriptStep::DropBlock { block: 4 })
        .step(ScriptStep::Duplicate {
            block: 5,
            packet: 3,
        })
        .step(ScriptStep::Delay {
            block: 6,
            packet: 2,
            by: 10,
        })
        .step(ScriptStep::TrailerBeforeLastPayload { block: 7 })
        .step(ScriptStep::RepeatLeader { block: 8, after: 4 })
        .step(ScriptStep::Interleave { block: 9 });
    // Without resend, so block 2 stays incomplete; the same identity under
    // resend is `test_every_block_is_accounted_for_under_resend`.
    let cam = common::TestCamera::start_with(move |b| {
        b.width(256)
            .height(64)
            .packet_script(script.clone())
            .packet_resend(false)
    })
    .await;
    let device_info = discover_fake().await;
    let (mut frame_stream, camera) = setup_stream(&device_info).await;
    start_acquisition(&camera).await;
    let mut delivered = 0u64;
    while delivered < 12 {
        next_frame_within(&mut frame_stream, "a frame").await;
        delivered += 1;
    }
    stop_acquisition(&camera).await;
    // Let the last block in flight close, then take what is queued.
    tokio::time::sleep(Duration::from_millis(300)).await;
    while let Ok(Some(_)) = frame_stream.next_block_blocking(Duration::from_millis(50)) {}

    let sent = cam.fake().blocks_sent();
    let stats = frame_stream.stats();
    assert_eq!(
        stats.frames_complete
            + stats.frames_incomplete
            + stats.frames_missed
            + stats.frames_backpressure
            + stats.frames_unsupported,
        sent,
        "{stats:?}"
    );
    assert!(
        stats.frames_incomplete >= 1,
        "block 2 lost a packet: {stats:?}"
    );
    assert!(
        stats.frames_missed >= 1,
        "block 4 was dropped whole: {stats:?}"
    );
    assert!(stats.packets_duplicate >= 2, "{stats:?}");

    drop(frame_stream);
    drop(camera);
    cam.stop().await;
}

/// A packed format is sized by bit depth end to end: `Mono12Packed` is 1.5
/// bytes a pixel, which the 0.8 Windows reader truncated to one.
#[tokio::test]
async fn test_a_packed_frame_arrives_whole() {
    let _cam =
        common::TestCamera::start_with(|b| b.pixel_format(viva_fake_gige::MONO12_PACKED)).await;
    let device_info = discover_fake().await;
    let (mut frame_stream, camera) = setup_stream(&device_info).await;
    start_acquisition(&camera).await;
    let frame = next_frame_within(&mut frame_stream, "a Mono12Packed frame").await;
    stop_acquisition(&camera).await;
    assert_eq!(
        frame.payload.len(),
        (frame.width * frame.height * 3 / 2) as usize
    );
    assert_eq!(frame.status, viva_genicam::FrameStatus::Complete);

    drop(frame_stream);
    drop(camera);
    _cam.stop().await;
}

/// TC-05: a camera announcing `0x4001` delivers images whose payload type
/// keeps the chunk bit.
#[tokio::test]
async fn test_an_extended_chunk_payload_type_reaches_the_frame() {
    let _cam = common::TestCamera::start_with(|b| b.payload_type(0x4001)).await;
    let device_info = discover_fake().await;
    let (mut frame_stream, camera) = setup_stream(&device_info).await;
    start_acquisition(&camera).await;
    let frame = next_frame_within(&mut frame_stream, "an 0x4001 frame").await;
    stop_acquisition(&camera).await;
    assert_eq!(frame.payload_type, 0x4001);

    drop(frame_stream);
    drop(camera);
    _cam.stop().await;
}

// ---------------------------------------------------------------------------
// Packet resend and stream-channel setup (milestone S)
// ---------------------------------------------------------------------------

/// Frames until block `last` has been delivered, keyed by block id.
async fn frames_through(
    frame_stream: &mut viva_genicam::FrameStream,
    last: u64,
) -> std::collections::BTreeMap<u64, viva_genicam::Frame> {
    let mut frames = std::collections::BTreeMap::new();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while !frames.contains_key(&last) {
        let frame = tokio::time::timeout_at(deadline, frame_stream.next_frame())
            .await
            .unwrap_or_else(|_| panic!("block {last} never arrived; got {:?}", frames.keys()))
            .expect("stream error")
            .expect("stream ended");
        frames.insert(frame.block_id, frame);
    }
    frames
}

/// SR-04: the fake drops packets in flight — a trailer, a leader, a last data
/// packet, a run of three — and keeps them; the stream asks for each, in the
/// specification's layout, and every frame completes.
#[tokio::test]
async fn test_resend_recovers_every_scripted_drop() {
    use viva_fake_gige::{PacketScript, ScriptStep};
    // 640 × 480 Mono8 at 1500: 210 data packets a frame.
    let script = PacketScript::new()
        .step(ScriptStep::Drop {
            block: 2,
            packet: 5,
        })
        .step(ScriptStep::Drop {
            block: 2,
            packet: 211,
        })
        .step(ScriptStep::Drop {
            block: 3,
            packet: 0,
        })
        .step(ScriptStep::Drop {
            block: 3,
            packet: 210,
        })
        .step(ScriptStep::Drop {
            block: 4,
            packet: 50,
        })
        .step(ScriptStep::Drop {
            block: 4,
            packet: 51,
        })
        .step(ScriptStep::Drop {
            block: 4,
            packet: 52,
        });
    // A lost trailer shows once the next block starts. Slow frames and a long
    // timeout leave a busy machine time to send it again.
    let cam = common::TestCamera::start_with(move |b| b.fps(5).packet_script(script.clone())).await;
    let device_info = discover_fake().await;
    let (mut frame_stream, camera) = setup_stream(&device_info).await;
    assert!(frame_stream.resend_enabled(), "the fake advertises resend");
    frame_stream.set_block_timeout(Duration::from_secs(1));
    start_acquisition(&camera).await;
    let frames = frames_through(&mut frame_stream, 5).await;
    stop_acquisition(&camera).await;

    for block in 1..=5 {
        let frame = frames
            .get(&block)
            .unwrap_or_else(|| panic!("block {block} was not delivered"));
        assert_eq!(frame.status, viva_genicam::FrameStatus::Complete);
        assert_eq!(frame.payload.len(), 640 * 480);
    }
    let stats = frame_stream.stats();
    assert_eq!(stats.frames_incomplete, 0, "{stats:?}");
    assert_eq!(
        (stats.resend_requested, stats.resend_recovered),
        (7, 7),
        "{stats:?}"
    );
    let device = cam.fake().resends();
    // One request per range: block 2's two, block 3's two, block 4's run.
    assert!(device.requests >= 5, "{device:?}");
    assert!(device.packets_resent >= 7, "{device:?}");

    drop(frame_stream);
    drop(camera);
    cam.stop().await;
}

/// Chunks survive a resend: the fake's retention ring holds the packets that
/// carry the chunk tags, the stream asks for them, and the recovered frame
/// splits into its image and chunks like any other (ADR-0026 with SR-04).
///
/// 640 × 480 Mono8 with the image, timestamp, frame id and image-info chunks
/// is 307 264 bytes at a 1 464-byte stride: 210 data packets, the last two
/// holding every chunk tag. Both are dropped in flight.
#[tokio::test]
async fn test_resend_recovers_the_packets_that_carry_chunks() {
    use viva_fake_gige::{PacketScript, ScriptStep};
    use viva_genicam::ChunkConfig;
    let script = PacketScript::new()
        .step(ScriptStep::Drop {
            block: 2,
            packet: 209,
        })
        .step(ScriptStep::Drop {
            block: 2,
            packet: 210,
        });
    let _cam = common::TestCamera::start_with(move |b| b.packet_script(script.clone())).await;
    let device_info = discover_fake().await;
    let (mut frame_stream, camera) = setup_stream(&device_info).await;
    assert!(frame_stream.resend_enabled(), "the fake advertises resend");
    let cam = camera.clone();
    tokio::task::spawn_blocking(move || {
        cam.lock()
            .unwrap()
            .configure_chunks(&ChunkConfig {
                selectors: vec![
                    "Timestamp".to_string(),
                    "FrameID".to_string(),
                    "ImageInfo".to_string(),
                ],
                active: true,
            })
            .expect("configure chunks");
    })
    .await
    .unwrap();
    start_acquisition(&camera).await;
    let frames = frames_through(&mut frame_stream, 2).await;
    stop_acquisition(&camera).await;

    let frame = frames.get(&2).expect("block 2 delivered").clone();
    assert_eq!(frame.status, viva_genicam::FrameStatus::Complete);
    assert_eq!(frame.payload.len(), 640 * 480, "the image alone");
    let stats = frame_stream.stats();
    assert_eq!(stats.resend_recovered, 2, "{stats:?}");

    let cam = camera.clone();
    let values = tokio::task::spawn_blocking(move || cam.lock().unwrap().chunk_features(&frame))
        .await
        .unwrap();
    let values: std::collections::BTreeMap<String, String> = values
        .into_iter()
        .map(|(name, value)| (name, value.expect("chunk feature readable")))
        .collect();
    assert_eq!(values.get("ChunkFrameID").map(String::as_str), Some("2"));
    assert_eq!(
        values.get("ChunkImageLength").map(String::as_str),
        Some("307200")
    );

    drop(frame_stream);
    drop(camera);
    _cam.stop().await;
}

/// A camera whose capability register lacks packet resend is never asked,
/// and a lost packet leaves its frame incomplete.
#[tokio::test]
async fn test_without_the_capability_nothing_is_asked() {
    use viva_fake_gige::{PacketScript, ScriptStep};
    let script = PacketScript::new().step(ScriptStep::Drop {
        block: 2,
        packet: 5,
    });
    let cam = common::TestCamera::start_with(move |b| {
        b.packet_script(script.clone()).packet_resend(false)
    })
    .await;
    let device_info = discover_fake().await;
    let (mut frame_stream, camera) = setup_stream(&device_info).await;
    assert!(!frame_stream.resend_enabled());
    start_acquisition(&camera).await;
    let frames = frames_through(&mut frame_stream, 3).await;
    stop_acquisition(&camera).await;
    assert!(!frames.contains_key(&2), "block 2 lost a packet");
    let stats = frame_stream.stats();
    assert_eq!(stats.frames_incomplete, 1, "{stats:?}");
    assert_eq!(stats.resend_requested, 0, "{stats:?}");
    assert_eq!(cam.fake().resends().requests, 0);

    drop(frame_stream);
    drop(camera);
    cam.stop().await;
}

/// The identity holds with resend at work: every block the fake produced is
/// complete, missed or dropped to backpressure, and the lost packets all came
/// back.
#[tokio::test]
async fn test_every_block_is_accounted_for_under_resend() {
    use viva_fake_gige::{PacketScript, ScriptStep};
    let script = PacketScript::new()
        .step(ScriptStep::Drop {
            block: 2,
            packet: 5,
        })
        .step(ScriptStep::DropBlock { block: 4 })
        .step(ScriptStep::Duplicate {
            block: 5,
            packet: 3,
        })
        .step(ScriptStep::Drop {
            block: 6,
            packet: 1,
        })
        .step(ScriptStep::Delay {
            block: 6,
            packet: 2,
            by: 10,
        })
        .step(ScriptStep::Drop {
            block: 7,
            packet: 0,
        })
        .step(ScriptStep::Interleave { block: 9 })
        .step(ScriptStep::Drop {
            block: 9,
            packet: 4,
        });
    let cam = common::TestCamera::start_with(move |b| {
        b.width(256).height(64).packet_script(script.clone())
    })
    .await;
    let device_info = discover_fake().await;
    let (mut frame_stream, camera) = setup_stream(&device_info).await;
    start_acquisition(&camera).await;
    let mut delivered = 0u64;
    while delivered < 12 {
        next_frame_within(&mut frame_stream, "a frame").await;
        delivered += 1;
    }
    stop_acquisition(&camera).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    while let Ok(Some(_)) = frame_stream.next_block_blocking(Duration::from_millis(50)) {}

    let sent = cam.fake().blocks_sent();
    let stats = frame_stream.stats();
    assert_eq!(
        stats.frames_complete
            + stats.frames_incomplete
            + stats.frames_missed
            + stats.frames_backpressure
            + stats.frames_unsupported,
        sent,
        "{stats:?}"
    );
    assert_eq!(
        stats.frames_incomplete, 0,
        "every lost packet was resent: {stats:?}"
    );
    assert_eq!(
        stats.frames_missed, 1,
        "block 4 was dropped whole: {stats:?}"
    );
    assert_eq!(
        (stats.resend_requested, stats.resend_recovered),
        (4, 4),
        "{stats:?}"
    );

    drop(frame_stream);
    drop(camera);
    cam.stop().await;
}

/// SR-03: two streams on one host each get their own camera's frames. Both
/// used to bind port 0x5FFF with `SO_REUSEPORT` and split the datagrams.
#[tokio::test]
async fn test_two_streams_on_one_host_receive_their_own_frames() {
    let _first = common::TestCamera::start_with(|b| b.width(64).height(32)).await;
    let second = viva_fake_gige::FakeCamera::builder()
        .bind_ip([127, 0, 0, 1].into())
        .port(0)
        .width(128)
        .height(16)
        .fps(30)
        .build()
        .await
        .expect("second fake");
    let first_addr: std::net::SocketAddr = ([127, 0, 0, 1], gige::GVCP_PORT).into();
    let (mut stream_a, camera_a) = try_setup_stream_at(first_addr, Some(1500), |b| b)
        .await
        .expect("first stream");
    let (mut stream_b, camera_b) = try_setup_stream_at(second.local_addr(), Some(1500), |b| b)
        .await
        .expect("second stream");
    assert_ne!(stream_a.params().port, stream_b.params().port);
    let camera_a = Arc::new(Mutex::new(camera_a));
    let camera_b = Arc::new(Mutex::new(camera_b));
    start_acquisition(&camera_a).await;
    start_acquisition(&camera_b).await;
    for _ in 0..3 {
        let a = next_frame_within(&mut stream_a, "the first camera's frame").await;
        let b = next_frame_within(&mut stream_b, "the second camera's frame").await;
        assert_eq!(
            (a.width, a.height),
            (64, 32),
            "stream A got another camera's frame"
        );
        assert_eq!(
            (b.width, b.height),
            (128, 16),
            "stream B got another camera's frame"
        );
    }
    stop_acquisition(&camera_a).await;
    stop_acquisition(&camera_b).await;
    second.stop().await;

    drop(stream_a);
    drop(stream_b);
    drop(camera_a);
    drop(camera_b);
    _first.stop().await;
}

/// SR-03: valid GVSP from an address that is not the camera's is ignored and
/// counted, however well formed.
#[tokio::test]
async fn test_gvsp_from_another_address_is_ignored() {
    let foreign = foreign_ipv4();
    let cam =
        common::TestCamera::start_with(move |b| b.width(256).height(64).spoof_source(foreign))
            .await;
    let device_info = discover_fake().await;
    let (mut frame_stream, camera) = setup_stream(&device_info).await;
    start_acquisition(&camera).await;
    for _ in 0..3 {
        let frame = next_frame_within(&mut frame_stream, "a frame").await;
        assert_eq!(frame.status, viva_genicam::FrameStatus::Complete);
    }
    stop_acquisition(&camera).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    let stats = frame_stream.stats();
    let spoofed = cam.fake().spoofed_packets();
    assert!(spoofed > 0);
    assert_eq!(stats.packets_ignored_foreign, spoofed, "{stats:?}");
    // Assembled, the spoofed copy would complete each block first and make
    // the camera's own packets late.
    assert_eq!(
        stats.packets_duplicate + stats.packets_ignored_late,
        0,
        "{stats:?}"
    );

    drop(frame_stream);
    drop(camera);
    cam.stop().await;
}

/// An address of this host other than 127.0.0.1: 127.0.0.2 where the whole of
/// 127/8 is local (Linux, Windows), otherwise the first non-loopback IPv4
/// address (macOS, whose `lo0` carries only 127.0.0.1).
fn foreign_ipv4() -> std::net::Ipv4Addr {
    let alias = std::net::Ipv4Addr::new(127, 0, 0, 2);
    if std::net::UdpSocket::bind((alias, 0)).is_ok() {
        return alias;
    }
    gige::Iface::list()
        .expect("interfaces")
        .iter()
        .flat_map(|iface| iface.all_ipv4().unwrap_or_default())
        .find(|ip| !ip.is_loopback())
        .expect("an IPv4 address other than loopback, to send from")
}

/// SR-19: `GevSCPD` is the operator's. Opening a stream without asking for a
/// delay leaves it as it was; 0.8 wrote `2000 / 80` over it at every start.
#[tokio::test]
async fn test_gevscpd_is_left_alone_unless_asked() {
    let cam = common::TestCamera::start().await;
    let device_info = discover_fake().await;
    let control: std::net::SocketAddr = (device_info.ip, gige::GVCP_PORT).into();
    let mut device = gige::GigeDevice::open(control).await.expect("open");
    device.claim_control().await.expect("claim");
    device
        .write_register(0x0d08, 777)
        .await
        .expect("operator's GevSCPD");
    // A raw device gives control up only when told to.
    device.release_control().await.expect("release");
    drop(device);

    let (_frame_stream, _camera) = setup_stream(&device_info).await;
    let scpd = cam.fake().peek(0x0d08, 4).await;
    assert_eq!(u32::from_be_bytes(scpd.try_into().unwrap()), 777);

    drop(_frame_stream);
    drop(_camera);
    cam.stop().await;
}

/// SR-19: a delay asked for in time is written in timestamp ticks, at the
/// frequency the camera reports (125 MHz here: 8 ns a tick).
#[tokio::test]
async fn test_a_packet_delay_is_written_in_ticks() {
    let cam = common::TestCamera::start_with(|b| b.tick_frequency(125_000_000)).await;
    let device_info = discover_fake().await;
    let (frame_stream, _camera) = setup_stream_with(&device_info, Some(1500), |b| {
        b.packet_delay(Duration::from_micros(10))
    })
    .await;
    let scpd = cam.fake().peek(0x0d08, 4).await;
    assert_eq!(u32::from_be_bytes(scpd.try_into().unwrap()), 1250);
    assert_eq!(frame_stream.params().packet_delay, Some(1250));

    drop(frame_stream);
    drop(_camera);
    cam.stop().await;
}

/// SR-19: without a tick frequency a delay cannot be converted, and guessing
/// a unit is what 0.8 did; the stream is refused instead.
#[tokio::test]
async fn test_a_packet_delay_without_a_tick_frequency_is_refused() {
    let cam = common::TestCamera::start_with(|b| b.tick_frequency(0)).await;
    let device_info = discover_fake().await;
    let control: std::net::SocketAddr = (device_info.ip, gige::GVCP_PORT).into();
    let result = try_setup_stream_at(control, Some(1500), |b| {
        b.packet_delay(Duration::from_micros(10))
    })
    .await;
    let err = result.err().expect("refused");
    assert!(err.to_string().contains("tick frequency"), "{err}");
    let scpd = cam.fake().peek(0x0d08, 4).await;
    assert_eq!(scpd, vec![0, 0, 0, 0], "nothing written");

    cam.stop().await;
}

/// SR-21: the fake has one stream channel; configuring channel 1 is refused
/// before anything is written to it.
#[tokio::test]
async fn test_a_stream_channel_the_camera_lacks_is_refused() {
    let cam = common::TestCamera::start().await;
    let device_info = discover_fake().await;
    let control: std::net::SocketAddr = (device_info.ip, gige::GVCP_PORT).into();
    let result = try_setup_stream_at(control, Some(1500), |b| b.channel(1)).await;
    let err = result.err().expect("refused");
    assert!(err.to_string().contains("stream channel"), "{err}");
    // Channel 1's host port stays unwritten.
    assert_eq!(cam.fake().peek(0x0d40, 4).await, vec![0, 0, 0, 0]);

    cam.stop().await;
}

// ---------------------------------------------------------------------------
// The PayloadSize bound (SR-30)
// ---------------------------------------------------------------------------

/// Where stream channel 0 sends, read past the protocol: `GevSCPHostPort`'s
/// port and `GevSCDA`. Both stay 0 until a host configures the channel.
async fn stream_destination(fake: &viva_fake_gige::FakeCamera) -> (u32, u32) {
    let word = |b: Vec<u8>| u32::from_be_bytes(b.try_into().expect("four bytes"));
    (
        word(fake.peek(0x0D00, 4).await) & 0xFFFF,
        word(fake.peek(0x0D18, 4).await),
    )
}

/// A camera that stopped sending during the last stream sends in the next one: opening it
/// closes the stream channel first.
#[tokio::test(flavor = "multi_thread")]
async fn a_stopped_stream_channel_sends_again_in_a_new_stream() {
    let cam = common::TestCamera::start_with(|b| b.stream_stopped(true)).await;
    let device = discover_fake().await;
    let mut camera = connect_gige(&device).await.expect("connect");
    let mut frames = camera
        .open_stream(viva_genicam::StreamOptions::new())
        .expect("open the stream");
    camera.acquisition_start().expect("start");
    let frame = tokio::time::timeout(Duration::from_secs(5), frames.next_frame())
        .await
        .expect("the camera sends nothing")
        .expect("frame error")
        .expect("stream ended without a frame");
    assert!(frame.is_complete());
    camera.acquisition_stop().expect("stop");
    drop(frames);
    drop(camera);
    cam.stop().await;
}

/// A camera that declares a `PayloadSize` above the bound is refused before
/// the stream is built: the error names the value and the limit, and the
/// camera's stream channel is never pointed at the host, so nothing is sent
/// and no buffer is sized from it. The limit is a knob, both ways.
#[tokio::test(flavor = "multi_thread")]
async fn a_payload_size_above_the_bound_is_refused_before_the_stream_starts() {
    use viva_genicam::{DEFAULT_MAX_PAYLOAD_SIZE, GenicamError, StreamOptions};

    // 40 000 × 40 000 Mono8: 1.6 GB, which the fake reports as PayloadSize.
    let cam = common::TestCamera::start_with(|b| b.width(40_000).height(40_000)).await;
    let device = discover_fake().await;
    let mut camera = connect_gige(&device).await.expect("connect");
    let declared: u64 = camera
        .get("PayloadSize")
        .expect("PayloadSize")
        .parse()
        .expect("an integer");
    assert_eq!(declared, 1_600_000_000);

    let refused = camera.open_stream(StreamOptions::new());
    match refused {
        Err(GenicamError::PayloadTooLarge { size, limit }) => {
            assert_eq!((size, limit), (declared, DEFAULT_MAX_PAYLOAD_SIZE as u64));
            let message = GenicamError::PayloadTooLarge { size, limit }.to_string();
            assert!(
                message.contains("1600000000") && message.contains(&limit.to_string()),
                "{message}"
            );
        }
        Err(other) => panic!("refused for the wrong reason: {other}"),
        Ok(_) => panic!("a 1.6 GB PayloadSize was accepted"),
    }
    assert_eq!(stream_destination(cam.fake()).await, (0, 0));
    assert_eq!(cam.fake().blocks_sent(), 0);

    // Raised past the declared size, the same camera streams.
    let frames = camera
        .open_stream(StreamOptions::new().max_payload_size(2 << 30))
        .expect("within a raised bound");
    assert_ne!(stream_destination(cam.fake()).await.0, 0);
    drop(frames);
    drop(camera);
    cam.stop().await;
}

/// The bound applies to whatever `PayloadSize` the stream is given: lowered
/// below a 640 × 480 frame, it refuses one.
#[tokio::test(flavor = "multi_thread")]
async fn a_lowered_payload_bound_refuses_an_ordinary_frame() {
    use viva_genicam::{GenicamError, StreamOptions};

    let cam = common::TestCamera::start().await;
    let device = discover_fake().await;
    let mut camera = connect_gige(&device).await.expect("connect");
    let refused = camera.open_stream(StreamOptions::new().max_payload_size(300_000));
    assert!(
        matches!(
            refused,
            Err(GenicamError::PayloadTooLarge {
                size: 307_200,
                limit: 300_000
            })
        ),
        "{:?}",
        refused.err()
    );
    assert_eq!(stream_destination(cam.fake()).await, (0, 0));
    drop(camera);
    cam.stop().await;
}

// ---------------------------------------------------------------------------
// A session right after another one (SR-33)
// ---------------------------------------------------------------------------

/// One session as the Python suite runs it: connect, open a stream with
/// `options`, start, take `frames` frames, stop, and drop the stream and the
/// camera.
fn one_session(options: viva_genicam::StreamOptions, frames: usize) {
    let info = gige::DeviceInfo::from_ip(std::net::Ipv4Addr::LOCALHOST);
    let mut camera = viva_genicam::blocking::connect(&info).expect("connect");
    let mut stream = camera.open_stream(options).expect("open the stream");
    camera.acquisition_start().expect("start");
    for n in 0..frames {
        stream
            .next_frame_blocking(Duration::from_secs(5))
            .unwrap_or_else(|err| {
                panic!(
                    "frame {n}: {err}; at {} bytes a packet: {:?}",
                    stream.params().packet_size,
                    stream.stats()
                )
            })
            .expect("the stream is open");
    }
    camera.acquisition_stop().expect("stop");
    drop(stream);
    drop(camera);
}

/// SR-33: a session that streams with an auto packet size immediately after
/// earlier sessions closed still gets its frames. It did not: the fake had
/// started an acquisition of its own on the previous session's stop
/// (`a_stopped_camera_sends_nothing_until_it_is_started_again`), the probe
/// took that acquisition's 44-byte leader for the 16 384-byte test packet
/// (`only_a_datagram_of_the_requested_size_answers_a_test_packet`), and a
/// path that carries 9 244 bytes lost every data packet. Either fix alone
/// makes this pass.
#[test]
fn a_stream_right_after_another_session_gets_frames() {
    use viva_genicam::StreamOptions;

    let fake_runtime = tokio::runtime::Runtime::new().expect("runtime for the fake");
    let cam = fake_runtime.block_on(common::TestCamera::start());
    let explicit = || {
        StreamOptions::new()
            .iface(loopback_iface())
            .packet_size(1500)
    };
    for _ in 0..3 {
        one_session(explicit(), 1);
        one_session(explicit(), 3);
        let auto = StreamOptions::new()
            .iface(loopback_iface())
            .auto_packet_size();
        one_session(auto, 1);
    }
    fake_runtime.block_on(cam.stop());
}

/// SR-33's cause in the fake: an AcquisitionStart that reached a sender still
/// finishing the previous acquisition left a wake-up behind, and the next
/// AcquisitionStop then started a new acquisition by itself — block 1 again,
/// sent to whichever host configured the channel next. After a stop the
/// camera sends nothing until it is started again.
#[test]
fn a_stopped_camera_sends_nothing_until_it_is_started_again() {
    use viva_genicam::StreamOptions;

    let fake_runtime = tokio::runtime::Runtime::new().expect("runtime for the fake");
    let cam = fake_runtime.block_on(common::TestCamera::start());
    let info = gige::DeviceInfo::from_ip(std::net::Ipv4Addr::LOCALHOST);
    let mut camera = viva_genicam::blocking::connect(&info).expect("connect");
    let mut stream = camera
        .open_stream(
            StreamOptions::new()
                .iface(loopback_iface())
                .packet_size(1500),
        )
        .expect("open the stream");
    for _ in 0..2 {
        camera.acquisition_start().expect("start");
        stream
            .next_frame_blocking(Duration::from_secs(5))
            .expect("a frame")
            .expect("the stream is open");
        // Stopped and started again within one frame interval of the fake's
        // 30 fps: the sender has not yet seen the stop.
        camera.acquisition_stop().expect("stop");
    }
    std::thread::sleep(Duration::from_millis(200));
    let after_stop = cam.fake().blocks_sent();
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(
        cam.fake().blocks_sent(),
        after_stop,
        "the fake kept sending after AcquisitionStop"
    );
    drop(stream);
    drop(camera);
    fake_runtime.block_on(cam.stop());
}
