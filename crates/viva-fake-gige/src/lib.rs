//! In-process fake GigE Vision camera for testing and demos.
//!
//! This crate provides a simulated GigE Vision camera that speaks real GVCP/GVSP
//! protocols over UDP on localhost. It is intended for integration testing and
//! demonstrations without requiring physical camera hardware or external tools
//! like aravis.
//!
//! # Example
//!
//! ```rust,no_run
//! use viva_fake_gige::FakeCamera;
//!
//! # async fn example() {
//! let camera = FakeCamera::builder()
//!     .width(640)
//!     .height(480)
//!     .fps(30)
//!     .bind_ip([127, 0, 0, 1].into())
//!     .build()
//!     .await
//!     .expect("failed to start fake camera");
//!
//! // Camera is now discoverable on the configured port.
//! // Use viva_genicam::gige::discover() to find it.
//!
//! // When done:
//! camera.stop().await;
//! # }
//! ```

mod gvcp_server;

pub use gvcp_server::{
    CommandCounters, DiscoveryRequest, FAKE_DEVICE_KEY, FAKE_GROUP_KEY, FAKE_GROUP_MASK, FAKE_MAC,
    FAKE_MANUFACTURER, FAKE_MODEL, FAKE_SERIAL, FAKE_SUBNET_MASK, FAKE_USER_NAME, FAKE_VERSION,
    GvcpCommand, RegisterCommandRefusal,
};
mod events;
mod gvsp;
mod gvsp_sender;
mod registers;
mod resend;

// The modules are private; what tests and demos use is re-exported here
// (ADR-0030). GigE Vision's own register addresses are `viva_gige::consts`;
// the ones below are this fake camera's feature registers.
pub use gvsp::{
    BlockSpec, Datagram, PAYLOAD_TYPE_EXTENDED_CHUNK_DATA, PAYLOAD_TYPE_IMAGE_EXTENDED_CHUNK,
    PacketKind, block_datagrams, chunk_payload, image_size, interleave,
};
pub use registers::{
    CHUNK_ID_EXPOSURE_TIME, CHUNK_ID_FRAME_ID, CHUNK_ID_IMAGE, CHUNK_ID_IMAGE_INFO,
    CHUNK_ID_TIMESTAMP, CHUNK_SELECTOR_FRAME_ID, DEFAULT_EXPOSURE_US, EVENT_EXPOSURE_END, FAKE_XML,
    REG_ACQ_FRAME_RATE, REG_ACQ_FRAME_RATE_ENABLE, REG_ACQ_MODE, REG_ACQ_START, REG_ACQ_STOP,
    REG_BINNING_HORIZONTAL, REG_BINNING_VERTICAL, REG_BLACK_LEVEL, REG_CHUNK_ENABLE,
    REG_CHUNK_MODE_ACTIVE, REG_CHUNK_SELECTOR, REG_DEVICE_MODEL_NAME, REG_DEVICE_TEMPERATURE,
    REG_DEVICE_USER_BUFFER, REG_DEVICE_USER_ID, REG_EXPOSURE_AUTO, REG_EXPOSURE_TIME, REG_GAIN,
    REG_GAIN_AUTO, REG_GAIN_RAW, REG_HEIGHT, REG_OFFSET_X, REG_OFFSET_Y, REG_PIXEL_FORMAT,
    REG_SENSOR_TYPE, REG_SOFTWARE_SIGNAL_PULSE, REG_TIMESTAMP_VALUE, REG_TRIGGER_MODE,
    REG_TRIGGER_SELECTOR, REG_TRIGGER_SOURCE, REG_USER_SET_DEFAULT, REG_USER_SET_SAVE,
    REG_USER_SET_SELECTOR, REG_WIDTH, TRIGGER_SOURCE_LINE1, TRIGGER_SOURCE_SOFTWARE,
    WRITE_ONLY_REGISTERS,
};

use std::collections::HashMap;
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

pub use events::MessageChannelStats;
pub use gvsp::{PacketScript, ScriptStep};
pub use registers::{DEFAULT_MESSAGE_RETRY_COUNT, DEFAULT_MESSAGE_TIMEOUT_MS, XmlProfile};
pub use resend::ResendStats;

use socket2::{Domain, Protocol, Socket, Type};
use tokio::net::UdpSocket;
use tokio::sync::{Mutex, Notify};
use tokio::task::JoinHandle;
use tracing::info;
use viva_pfnc::PixelFormat;

/// Builder for configuring and starting a fake GigE Vision camera.
pub struct FakeCameraBuilder {
    width: u32,
    height: u32,
    fps: u32,
    bind_ip: Ipv4Addr,
    port: u16,
    pixel_format: u32,
    zip_xml: bool,
    zip_xml_extra: Vec<u8>,
    enforce_heartbeat: bool,
    heartbeat_timeout_ms: Option<u32>,
    max_packet_size: Option<u32>,
    max_on_wire: Option<u32>,
    refuse_register_commands: Option<RegisterCommandRefusal>,
    identity: gvcp_server::Identity,
    sender: gvsp_sender::SenderOptions,
    packet_resend: bool,
    resend_retention: usize,
    stream_stopped: bool,
    tick_frequency: Option<u64>,
    pending_ack: bool,
    names_primary_application: bool,
    action_commands: bool,
    delayed_acks: HashMap<u64, Duration>,
    profile: registers::XmlProfile,
}

/// PFNC `Mono8`, the fake's default pixel format. PFNC codes are
/// vocabulary, from `viva-pfnc` (ADR-0030).
pub const MONO8: u32 = PixelFormat::Mono8.code();
/// PFNC `Mono16`. Sent as a byte ramp — byte `i` of block `b` is
/// `(i × 7 + b) mod 256` — which a test can recompute exactly.
pub const MONO16: u32 = PixelFormat::Mono16.code();
/// PFNC `RGB8` (`RGB8Packed`).
pub const RGB8: u32 = PixelFormat::RGB8Packed.code();
/// GigE Vision `Mono12Packed`: two 12-bit pixels in three bytes.
pub const MONO12_PACKED: u32 = PixelFormat::Mono12Packed.code();
/// PFNC `Mono12p`: 12-bit pixels packed LSB-first.
pub const MONO12P: u32 = PixelFormat::Mono12p.code();

impl Default for FakeCameraBuilder {
    fn default() -> Self {
        Self {
            width: 640,
            height: 480,
            fps: 30,
            bind_ip: Ipv4Addr::LOCALHOST,
            port: 3956,
            pixel_format: MONO8,
            zip_xml: false,
            zip_xml_extra: Vec::new(),
            enforce_heartbeat: false,
            heartbeat_timeout_ms: None,
            max_packet_size: None,
            max_on_wire: None,
            refuse_register_commands: None,
            identity: gvcp_server::Identity::default(),
            sender: gvsp_sender::SenderOptions::default(),
            packet_resend: true,
            resend_retention: resend::DEFAULT_RETENTION,
            stream_stopped: false,
            tick_frequency: None,
            pending_ack: true,
            names_primary_application: true,
            action_commands: true,
            delayed_acks: HashMap::new(),
            profile: registers::XmlProfile::default(),
        }
    }
}

impl FakeCameraBuilder {
    /// Set the image width in pixels.
    pub fn width(mut self, width: u32) -> Self {
        self.width = width;
        self
    }

    /// Set the image height in pixels.
    pub fn height(mut self, height: u32) -> Self {
        self.height = height;
        self
    }

    /// Set the target frame rate.
    pub fn fps(mut self, fps: u32) -> Self {
        self.fps = fps;
        self
    }

    /// Set the IPv4 address to bind the GVCP socket to.
    pub fn bind_ip(mut self, ip: Ipv4Addr) -> Self {
        self.bind_ip = ip;
        self
    }

    /// Set the GVCP control port (default: 3956).
    pub fn port(mut self, port: u16) -> Self {
        self.port = port;
        self
    }

    /// Set the initial pixel format (PFNC code). Default: Mono8.
    ///
    /// Use [`MONO8`] or [`RGB8`] constants.
    pub fn pixel_format(mut self, code: u32) -> Self {
        self.pixel_format = code;
        self
    }

    /// Serve the GenApi XML as a ZIP archive (default: plain XML).
    ///
    /// Many real cameras (Basler, FLIR, Hikrobot, ...) publish their
    /// register-description XML zipped; enable this to exercise that path.
    pub fn zip_xml(mut self, enable: bool) -> Self {
        self.zip_xml = enable;
        self
    }

    /// Serve the GenApi XML as a ZIP archive whose headers carry `extra` as
    /// their extra field (default: none). Implies [`Self::zip_xml`].
    ///
    /// The bytes are written as given, valid ZIP extra records or not: a
    /// Basler acA2440-20gc serves 20 bytes starting with `GCV0` that are not
    /// (issue #236).
    pub fn zip_xml_extra(mut self, extra: &[u8]) -> Self {
        self.zip_xml = true;
        self.zip_xml_extra = extra.to_vec();
        self
    }

    /// Release control privilege when the controller stops sending GVCP commands
    /// for longer than `GevHeartbeatTimeout` (default: off).
    ///
    /// Every real device behaves this way; it is off by default because it
    /// makes every test that holds control sensitive to a 3 s stall, a flake
    /// on a loaded CI runner. Tests that are about the keepalive turn it on.
    pub fn enforce_heartbeat(mut self, enable: bool) -> Self {
        self.enforce_heartbeat = enable;
        self
    }

    /// Clamp `GevSCPSPacketSize` to `max`, the way a real camera caps it.
    ///
    /// A request above `max` is acknowledged and silently reduced, so the
    /// register reads back lower than what was written. Off by default: the
    /// fake accepts any size, which is what every existing test expects.
    ///
    /// The fake accepted anything until 0.4.1, so it could not express the
    /// camera behind
    /// [#112](https://github.com/VitalyVorobyev/viva-genicam/issues/112) and no
    /// test could have caught that defect — the ADR-0019 failure mode of a fake
    /// that only ever agrees with its client.
    pub fn max_packet_size(mut self, max: u32) -> Self {
        self.max_packet_size = Some(max);
        self
    }

    /// Silently drop any GVSP datagram larger than `max`, as a network path
    /// with a smaller frame ceiling than either endpoint believes does.
    ///
    /// Different from [`FakeCameraBuilder::max_packet_size`], and the
    /// difference is the whole of
    /// [#112](https://github.com/VitalyVorobyev/viva-genicam/issues/112): that
    /// camera accepts and *stores* 16114, then streams nothing, because the
    /// link tops out at a 9216-byte frame. No register read can find that —
    /// only a test packet can.
    pub fn max_on_wire(mut self, max: u32) -> Self {
        self.max_on_wire = Some(max);
        self
    }

    /// Refuse every READREG and WRITEREG, as a device that implements only the
    /// memory commands would (default: serve them).
    ///
    /// The only way to exercise a controller's fallback from register to
    /// memory access without hardware that lacks the register commands. The
    /// refused command changes nothing on the device, so a test can tell a
    /// write that fell back from one that was silently lost.
    pub fn refuse_register_commands(mut self, refusal: RegisterCommandRefusal) -> Self {
        self.refuse_register_commands = Some(refusal);
        self
    }

    /// Send 20-byte extended-ID GVSP headers with 64-bit block ids and 32-bit
    /// packet ids (GigE Vision 2.0), as a LUCID TRT009S-E does (default: off).
    ///
    /// The stride shrinks by the 12 extra header bytes, so a receiver that
    /// assumes the 8-byte header places every packet after the first 12 bytes
    /// too far.
    pub fn extended_ids(mut self, enable: bool) -> Self {
        self.sender.extended_ids = enable;
        self
    }

    /// Send chunk-mode blocks with `payload_type` instead of `0x4001`: an
    /// Allied Vision Manta G-125B sends GigE Vision 1.x's extended chunk data,
    /// [`PAYLOAD_TYPE_EXTENDED_CHUNK_DATA`] (`0x0005`), in the layout that
    /// constant describes.
    pub fn chunk_payload_type(mut self, payload_type: u16) -> Self {
        self.sender.chunk_payload_type = Some(payload_type);
        self
    }

    /// Put `payload_type` in every leader and trailer instead of `0x0001`
    /// (`0x4001` while chunk mode is active).
    pub fn payload_type(mut self, payload_type: u16) -> Self {
        self.sender.payload_type = Some(payload_type);
        self
    }

    /// Send only the first `lines` lines of every image, with `lines` in the
    /// trailer's Size Y, as a variable-height line-scan camera ends a frame
    /// early; the leader keeps `Height`. Ignored in chunk mode.
    pub fn delivered_lines(mut self, lines: u32) -> Self {
        self.sender.delivered_lines = Some(lines);
        self
    }

    /// Damage the stream deterministically: drop, repeat or reorder packets
    /// by block and packet id. Block ids count from 1 at each acquisition
    /// start.
    pub fn packet_script(mut self, script: PacketScript) -> Self {
        self.sender.script = script;
        self
    }

    /// Answer `PACKETRESEND_CMD`, and say so in the GVCP Capability register
    /// (`0x0934`, mask `0x4`) (default: on).
    ///
    /// Off, the capability bit is clear and requests are counted in
    /// [`FakeCamera::resends`] but never answered, as on a device without
    /// resend.
    pub fn packet_resend(mut self, enable: bool) -> Self {
        self.packet_resend = enable;
        self
    }

    /// Keep the packets of the last `frames` blocks for resending (default
    /// 4). A request for an older block is answered with a header-only GVSP
    /// packet carrying `PACKET_UNAVAILABLE` (`0x800C`).
    pub fn resend_retention(mut self, frames: usize) -> Self {
        self.resend_retention = frames;
        self
    }

    /// Start with the stream channel stopped (default: off): nothing is sent, whatever
    /// starts an acquisition, until `GevSCPHostPort` is set to 0. A FLIR Blackfly S does
    /// this once it was asked for the leader of a block that it no longer has
    /// ([#278](https://github.com/VitalyVorobyev/viva-genicam/issues/278)).
    pub fn stream_stopped(mut self, stopped: bool) -> Self {
        self.stream_stopped = stopped;
        self
    }

    /// Report `hz` as the timestamp tick frequency (bootstrap `0x093C` and
    /// `0x0940`; default 1 GHz), the unit `GevSCPD` counts in. `0` is what a
    /// device without a timestamp clock reports.
    pub fn tick_frequency(mut self, hz: u64) -> Self {
        self.tick_frequency = Some(hz);
        self
    }

    /// Also send every block from a second socket bound to `addr`, ahead of
    /// the genuine one and with its image bytes inverted: valid GVSP from an
    /// address that is not the camera's, which a receiver must ignore.
    /// `addr` must be one of this host's addresses other than the camera's.
    pub fn spoof_source(mut self, addr: Ipv4Addr) -> Self {
        self.sender.spoof_source = Some(addr);
        self
    }

    /// Report a different `GevHeartbeatTimeout` than the 3 000 ms default.
    ///
    /// A shorter window keeps a test that has to wait one out from dominating
    /// the suite's runtime.
    pub fn heartbeat_timeout_ms(mut self, timeout_ms: u32) -> Self {
        self.heartbeat_timeout_ms = Some(timeout_ms);
        self
    }

    /// Report `mac` instead of [`FAKE_MAC`], in the Discovery ACK and the
    /// bootstrap MAC registers alike.
    ///
    /// Services key a GigE camera by its MAC, so two fakes that should appear
    /// as two cameras need two MACs, not only two serials.
    pub fn mac(mut self, mac: [u8; 6]) -> Self {
        self.identity.mac = mac;
        self
    }

    /// Report `model` instead of [`FAKE_MODEL`] in the Discovery ACK.
    ///
    /// The field is 32 bytes on the wire; a longer name is truncated.
    pub fn model(mut self, model: impl Into<String>) -> Self {
        self.identity.model = model.into();
        self
    }

    /// Report `serial` instead of [`FAKE_SERIAL`] in the Discovery ACK.
    ///
    /// The field is 16 bytes on the wire; a longer serial is truncated.
    pub fn serial(mut self, serial: impl Into<String>) -> Self {
        self.identity.serial = serial.into();
        self
    }

    /// Report `user_name` instead of [`FAKE_USER_NAME`] in the Discovery ACK.
    /// An empty string reports no user-defined name, as an unnamed camera does.
    ///
    /// The field is 16 bytes on the wire; a longer name is truncated.
    pub fn user_name(mut self, user_name: impl Into<String>) -> Self {
        self.identity.user_name = user_name.into();
        self
    }

    /// Report `ip` as the camera's current IP address in the Discovery ACK
    /// and bootstrap `0x0024`, instead of the address it is bound to.
    ///
    /// A camera configured for another network still answers a broadcast
    /// discovery, with an address the host cannot reach; this is that camera.
    pub fn current_ip(mut self, ip: Ipv4Addr) -> Self {
        self.identity.ip = Some(ip);
        self
    }

    /// Report `mask` as the current subnet mask (default
    /// [`FAKE_SUBNET_MASK`], loopback's `/8`).
    pub fn subnet_mask(mut self, mask: Ipv4Addr) -> Self {
        self.identity.subnet_mask = mask;
        self
    }

    /// Report `gateway` as the current default gateway (default `0.0.0.0`).
    pub fn gateway(mut self, gateway: Ipv4Addr) -> Self {
        self.identity.gateway = gateway;
        self
    }

    /// Say in GVCP Capability (`0x0934`, mask `0x20`) that this device can
    /// answer a slow command with `PENDING_ACK` (default: on).
    ///
    /// It sends one only once the controller sets the enable bit (`0x2`) of
    /// GVCP Configuration (`0x0954`), as the specification has it.
    pub fn pending_ack(mut self, supported: bool) -> Self {
        self.pending_ack = supported;
        self
    }

    /// Say in GVCP Capability (`0x0934`, mask `0x0800_0000`) that this device
    /// names its primary application at `0x0A04` (port) and `0x0A14` (IP)
    /// (default: on).
    ///
    /// Off, the device is an Allied Vision Manta G-125B (firmware
    /// 00.01.44.28514): the capability bit is clear and both registers answer
    /// `INVALID_ADDRESS`, so CCP, which every application reads alike, is all
    /// that says whether anyone holds control.
    pub fn names_primary_application(mut self, names: bool) -> Self {
        self.names_primary_application = names;
        self
    }

    /// Act on `ACTION_CMD`s addressed to this device (default: on).
    ///
    /// Off, the device answers every action command as an Allied Vision
    /// Manta G-125B (firmware 00.01.44.28514, GVCP Capability without the
    /// action bit) did, broadcast or not: with status `NOT_IMPLEMENTED` under
    /// the command's own opcode, `0x0100`, not `ACTION_ACK`.
    pub fn action_commands(mut self, implemented: bool) -> Self {
        self.action_commands = implemented;
        self
    }

    /// Acknowledge every register-access command that starts at `addr` only
    /// after `delay`, as a device busy with a flash write or a mode change
    /// does — first with a `PENDING_ACK` of one and a half times `delay` when
    /// `PENDING_ACK` is enabled. Other commands are served meanwhile, and a
    /// retry of the delayed one is not executed again.
    pub fn delay_ack(mut self, addr: u64, delay: Duration) -> Self {
        self.delayed_acks.insert(addr, delay);
        self
    }

    /// Serve this GenApi XML profile (default [`XmlProfile::Sfnc`]).
    pub fn profile(mut self, profile: registers::XmlProfile) -> Self {
        self.profile = profile;
        self
    }

    /// Start the fake camera and return a handle.
    pub async fn build(self) -> Result<FakeCamera, std::io::Error> {
        let mut register_map = registers::RegisterMap::new(
            self.width,
            self.height,
            self.pixel_format,
            self.zip_xml.then_some(self.zip_xml_extra.as_slice()),
            self.profile,
        );
        if let Some(timeout_ms) = self.heartbeat_timeout_ms {
            register_map.set_heartbeat_timeout_ms(timeout_ms);
        }
        if let Some(max) = self.max_packet_size {
            register_map.set_max_packet_size(max);
        }
        if let Some(max) = self.max_on_wire {
            register_map.set_max_on_wire(max);
        }
        if self.stream_stopped {
            register_map.stop_stream();
        }
        register_map.enforce_heartbeat(self.enforce_heartbeat);
        register_map.set_mac(self.identity.mac);
        register_map.set_packet_resend(self.packet_resend);
        register_map.set_pending_ack_supported(self.pending_ack);
        register_map.set_names_primary_application(self.names_primary_application);
        register_map.set_network(
            self.identity.ip.unwrap_or(self.bind_ip),
            self.identity.subnet_mask,
            self.identity.gateway,
        );
        if let Some(hz) = self.tick_frequency {
            register_map.set_tick_frequency(hz);
        }
        let regs = Arc::new(Mutex::new(register_map));

        let acq_start = Arc::new(Notify::new());
        // Stopped until AcquisitionStart.
        let acq_stop_flag = Arc::new(AtomicBool::new(true));
        let counters = Arc::new(CommandCounters::default());
        let discoveries = Arc::new(std::sync::Mutex::new(Vec::new()));
        let expiries = Arc::new(AtomicU64::new(0));
        let actions = Arc::new(AtomicU64::new(0));
        let blocks_sent = Arc::new(AtomicU64::new(0));
        let spoofed = Arc::new(AtomicU64::new(0));
        let resends = Arc::new(resend::ResendCounters::default());
        let link_down = Arc::new(AtomicBool::new(false));
        let retention = Arc::new(std::sync::Mutex::new(resend::Retention::new(
            self.resend_retention,
        )));

        // Bind GVCP control socket. On macOS `SO_REUSEADDR` is a no-op for UDP,
        // so also set `SO_REUSEPORT` to let a fresh socket rebind the port while
        // the previous camera's tokio task is still shutting down (matters for
        // back-to-back module-scoped pytest fixtures).
        let bind_addr: std::net::SocketAddr =
            format!("{}:{}", self.bind_ip, self.port).parse().unwrap();
        let sock = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
        sock.set_reuse_address(true)?;
        #[cfg(unix)]
        sock.set_reuse_port(true)?;
        sock.set_nonblocking(true)?;
        sock.bind(&bind_addr.into())?;
        let std_sock: std::net::UdpSocket = sock.into();
        let socket = Arc::new(UdpSocket::from_std(std_sock)?);
        let local_addr = socket.local_addr()?;
        info!(%local_addr, "fake camera GVCP listening");

        // Spawn GVCP server task.
        let (gvcp_shutdown, stopped) = tokio::sync::oneshot::channel();
        let gvcp_handle = {
            let socket = socket.clone();
            let regs = regs.clone();
            let acq_start = acq_start.clone();
            let acq_stop = acq_stop_flag.clone();
            let bind_ip = self.bind_ip;
            let options = gvcp_server::ServerOptions {
                shutdown: stopped,
                counters: counters.clone(),
                refuse_register_commands: self.refuse_register_commands,
                retention: retention.clone(),
                resend: resends.clone(),
                discoveries: discoveries.clone(),
                delayed_acks: Arc::new(self.delayed_acks),
                expiries: expiries.clone(),
                actions: actions.clone(),
                action_commands: self.action_commands,
                link_down: link_down.clone(),
            };
            let identity = self.identity;
            tokio::spawn(async move {
                gvcp_server::run(
                    socket, regs, acq_start, acq_stop, bind_ip, options, identity,
                )
                .await;
            })
        };

        // The message channel: events leave from a socket of their own on the
        // camera's address, as the Manta's left from port 10020.
        let events = Arc::new(events::Counters::default());
        let (occurred, occurred_rx) = tokio::sync::mpsc::unbounded_channel();
        let events_handle = {
            let socket = UdpSocket::bind((self.bind_ip, 0)).await?;
            let regs = regs.clone();
            let events = events.clone();
            let link_down = link_down.clone();
            tokio::spawn(async move {
                events::run(socket, occurred_rx, regs, events, link_down).await;
            })
        };

        // Spawn GVSP streaming task.
        let gvsp_handle = {
            let regs = regs.clone();
            let acq_start = acq_start.clone();
            let acq_stop = acq_stop_flag.clone();
            let fps = self.fps;
            let options = self.sender;
            let shared = gvsp_sender::SenderShared {
                blocks_sent: blocks_sent.clone(),
                spoofed: spoofed.clone(),
                retention,
                source_ip: self.bind_ip,
                events: occurred,
                link_down: link_down.clone(),
            };
            tokio::spawn(async move {
                gvsp_sender::run(regs, acq_start, acq_stop, fps, options, shared).await;
            })
        };

        Ok(FakeCamera {
            gvcp_shutdown: Some(gvcp_shutdown),
            gvcp_handle: Some(gvcp_handle),
            gvsp_handle: Some(gvsp_handle),
            events_handle: Some(events_handle),
            events,
            regs,
            counters,
            blocks_sent,
            spoofed,
            resends,
            discoveries,
            expiries,
            actions,
            link_down,
            local_addr,
        })
    }
}

/// Handle to a running fake GigE Vision camera.
///
/// The camera runs as background tokio tasks. Call [`stop`](FakeCamera::stop) or
/// drop the handle to shut down the camera.
pub struct FakeCamera {
    gvcp_shutdown: Option<tokio::sync::oneshot::Sender<()>>,
    gvcp_handle: Option<JoinHandle<()>>,
    gvsp_handle: Option<JoinHandle<()>>,
    events_handle: Option<JoinHandle<()>>,
    events: Arc<events::Counters>,
    regs: Arc<Mutex<registers::RegisterMap>>,
    counters: Arc<CommandCounters>,
    blocks_sent: Arc<AtomicU64>,
    spoofed: Arc<AtomicU64>,
    resends: Arc<resend::ResendCounters>,
    discoveries: Arc<std::sync::Mutex<Vec<DiscoveryRequest>>>,
    expiries: Arc<AtomicU64>,
    actions: Arc<AtomicU64>,
    link_down: Arc<AtomicBool>,
    local_addr: std::net::SocketAddr,
}

impl FakeCamera {
    /// Create a new builder.
    pub fn builder() -> FakeCameraBuilder {
        FakeCameraBuilder::default()
    }

    /// Start a fake camera with default settings on 127.0.0.1:3956.
    pub async fn start() -> Result<Self, std::io::Error> {
        Self::builder().build().await
    }

    /// The local address the GVCP socket is bound to.
    pub fn local_addr(&self) -> std::net::SocketAddr {
        self.local_addr
    }

    /// The port the GVCP socket is listening on.
    pub fn port(&self) -> u16 {
        self.local_addr.port()
    }

    /// Which register-access commands this camera has received, and where.
    ///
    /// For tests that must assert *how* a value reached the device: READREG
    /// and READMEM return identical bytes, so a test that checks only the
    /// value cannot tell them apart.
    pub fn commands(&self) -> &CommandCounters {
        &self.counters
    }

    /// GVSP blocks this camera has produced, including any its packet script
    /// then dropped whole.
    ///
    /// The left-hand side of a receiver's accounting identity: every block is
    /// complete, incomplete, missed or dropped to backpressure on the host.
    pub fn blocks_sent(&self) -> u64 {
        self.blocks_sent.load(Ordering::Relaxed)
    }

    /// What this camera's message channel did: messages sent, how often,
    /// acknowledged or abandoned, and events lost to a full queue
    /// (`events` module: one message outstanding, sent again every `GevMCTT`
    /// until acknowledged, as an Allied Vision Manta G-125B does).
    pub fn message_channel(&self) -> MessageChannelStats {
        self.events.snapshot()
    }

    /// What this camera did with `PACKETRESEND_CMD`s: requests received,
    /// packets sent again, packets it no longer held.
    pub fn resends(&self) -> ResendStats {
        self.resends.snapshot()
    }

    /// Datagrams sent from the [`spoof_source`](FakeCameraBuilder::spoof_source)
    /// address.
    pub fn spoofed_packets(&self) -> u64 {
        self.spoofed.load(Ordering::Relaxed)
    }

    /// The application holding control privilege — the address and port its
    /// commands come from — or `None`.
    pub async fn controller(&self) -> Option<SocketAddr> {
        self.regs.lock().await.controller()
    }

    /// Give control privilege up on the device side, as a device does when
    /// the controller's heartbeat expires: CCP reads 0 from then on.
    pub async fn revoke_control(&self) {
        self.regs.lock().await.revoke_control();
    }

    /// Take the camera's link down, as a pulled cable does: from now on
    /// every datagram to it is lost unanswered, and every one it sends —
    /// stream, events — is lost on the way. The camera itself runs on: it
    /// keeps acquiring, and its heartbeat timer keeps counting.
    /// [`plug_in`](Self::plug_in) brings the link back.
    pub fn unplug(&self) {
        info!("fake camera unplugged");
        self.link_down.store(true, Ordering::Relaxed);
    }

    /// Bring the link [`unplug`](Self::unplug) took down back up.
    pub fn plug_in(&self) {
        info!("fake camera plugged in");
        self.link_down.store(false, Ordering::Relaxed);
    }

    /// How often the heartbeat rule has revoked control privilege.
    pub fn heartbeat_expiries(&self) -> u64 {
        self.expiries.load(Ordering::Relaxed)
    }

    /// Action commands this camera acted on: its device key, group key and a
    /// group mask that shares a bit with its own ([`FAKE_DEVICE_KEY`],
    /// [`FAKE_GROUP_KEY`], [`FAKE_GROUP_MASK`]). One addressed elsewhere, or
    /// malformed, is not counted.
    pub fn actions(&self) -> u64 {
        self.actions.load(Ordering::Relaxed)
    }

    /// Every `DISCOVERY_CMD` this camera received, in arrival order.
    pub fn discovery_requests(&self) -> Vec<DiscoveryRequest> {
        self.discoveries
            .lock()
            .map(|seen| seen.clone())
            .unwrap_or_default()
    }

    /// Read `len` bytes of device state directly, bypassing GVCP.
    ///
    /// Not subject to access modes and not counted, so a test can check what a
    /// write actually stored without trusting the client's own read-back.
    pub async fn peek(&self, addr: u64, len: usize) -> Vec<u8> {
        self.regs.lock().await.read(addr, len)
    }

    /// Whether `EventNotification` is `On` for `event_id`, as the device
    /// keeps it per event, whatever `EventSelector` currently selects. Read
    /// past the protocol, like [`FakeCamera::peek`].
    pub async fn event_notification_on(&self, event_id: u16) -> bool {
        self.regs.lock().await.event_notification_on(event_id)
    }

    /// How many times `TriggerSoftware` was executed, counted by the device.
    pub async fn software_triggers(&self) -> u64 {
        self.regs.lock().await.software_triggers()
    }

    /// The exposure saved in user set `set` by `UserSetSave`, or `None` if
    /// nothing has been saved there. Read past the protocol, like
    /// [`FakeCamera::peek`].
    pub async fn saved_exposure(&self, set: u32) -> Option<f64> {
        self.regs.lock().await.saved_exposure(set)
    }

    /// Stop the fake camera and wait for its background tasks to exit.
    ///
    /// The GVCP server cancels and drains its delayed acknowledgements, then
    /// the other tasks are aborted and joined. No delayed task retains the
    /// listening socket when this returns: a later fixture must not compete
    /// with an obsolete socket for datagrams on the same port.
    pub async fn stop(mut self) {
        if let Some(shutdown) = self.gvcp_shutdown.take() {
            let _ = shutdown.send(());
        }
        if let Some(h) = self.gvcp_handle.take() {
            let _ = h.await;
        }
        if let Some(h) = self.gvsp_handle.take() {
            h.abort();
            let _ = h.await;
        }
        if let Some(h) = self.events_handle.take() {
            h.abort();
            let _ = h.await;
        }
    }
}

impl Drop for FakeCamera {
    /// Best-effort cleanup when the handle is dropped without calling `stop`.
    /// Does not wait for tasks to exit — use `stop().await` for that.
    fn drop(&mut self) {
        if let Some(shutdown) = self.gvcp_shutdown.take() {
            let _ = shutdown.send(());
        }
        if let Some(h) = self.gvcp_handle.take() {
            h.abort();
        }
        if let Some(h) = self.gvsp_handle.take() {
            h.abort();
        }
        if let Some(h) = self.events_handle.take() {
            h.abort();
        }
    }
}
