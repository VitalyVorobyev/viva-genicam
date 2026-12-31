//! The control channel survives an idle period (SR-05).
//!
//! A GigE Vision device revokes control privilege if it receives no GVCP command
//! within `GevHeartbeatTimeout`, and GVSP image traffic does not count. Before
//! SR-05 the library did none of this: `connect_gige` claimed privilege and
//! nothing refreshed it, so an idle session — a Python prompt, a stream running
//! with no register access — silently lost control and the next write failed.
//! Three consumers had each grown their own copy of the same loop; the library
//! owns it now.
//!
//! These two tests are a pair. The negative control proves the fake camera
//! really does expire privilege, so the positive test cannot pass by the fake
//! being permissive.
//!
//! ```sh
//! cargo test -p viva-genicam --test heartbeat
//! ```

mod common;

use std::net::{IpAddr, SocketAddr};
use std::time::Duration;

use viva_genicam::gige::consts as gvcp_consts;
use viva_genicam::{connect_gige, gige};

/// Heartbeat window the fake reports for these tests. Short enough that waiting
/// one out does not dominate the suite; long enough that the derived keepalive
/// period (a quarter of it) is comfortably above the library's 100 ms floor.
const HEARTBEAT_TIMEOUT_MS: u32 = 800;

/// How long to stay idle. Well past the window, so a loaded runner cannot make
/// the "privilege expired" case look like the "privilege held" case.
const IDLE: Duration = Duration::from_millis(2_400);

async fn start_camera() -> common::TestCamera {
    common::TestCamera::start_with(|builder| {
        builder
            .enforce_heartbeat(true)
            .heartbeat_timeout_ms(HEARTBEAT_TIMEOUT_MS)
    })
    .await
}

async fn discover_fake() -> gige::DeviceInfo {
    // Unicast to loopback: answered at once, where a broadcast always waits
    // out its whole window, which cost every test here 2 s.
    gige::discover_ip(std::net::Ipv4Addr::LOCALHOST, Duration::from_secs(2))
        .await
        .expect("discovery failed")
        .expect("fake camera not found on loopback")
}

/// Negative control: a raw [`GigeDevice`](gige::GigeDevice) has no keepalive.
///
/// This is the world before SR-05, and it is what makes the next test mean
/// something: without it, a fake that never expired privilege would report
/// success either way.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn without_a_keepalive_the_device_takes_control_privilege_back() {
    let _cam = start_camera().await;
    let info = discover_fake().await;

    let addr = SocketAddr::new(IpAddr::V4(info.ip), gige::GVCP_PORT);
    let mut device = gige::GigeDevice::open(addr).await.expect("open control");
    device.claim_control().await.expect("claim control");
    assert!(
        device.ping_control_channel().await.expect("ping"),
        "privilege should be held immediately after claiming it"
    );

    tokio::time::sleep(IDLE).await;

    assert!(
        !device.ping_control_channel().await.expect("ping"),
        "the device should have revoked privilege after {IDLE:?} of silence"
    );
}

/// A `Camera` built by `connect_gige` keeps its privilege across an idle period.
///
/// The caller does nothing: holding the camera is enough, because the keepalive
/// belongs to `GigeRegisterIo` and lives exactly as long as it does.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_transport_keepalive_holds_control_privilege_through_an_idle_period() {
    let _cam = start_camera().await;
    let info = discover_fake().await;

    let camera = connect_gige(&info).await.expect("connect failed");

    tokio::time::sleep(IDLE).await;

    // This read is itself the probe: the fake applies the heartbeat rule when the
    // command arrives, so if the keepalive had been silent it would revoke
    // privilege now and answer 0. Read through the device rather than the nodemap
    // to keep the assertion about CCP alone.
    let privilege = tokio::task::spawn_blocking(move || {
        let handle = tokio::runtime::Handle::current();
        let mut device = camera.transport().lock_device().expect("lock device");
        handle
            .block_on(device.read_register(gvcp_consts::CONTROL_CHANNEL_PRIVILEGE as u32))
            .expect("read CCP")
    })
    .await
    .expect("join");

    assert_ne!(
        privilege & gvcp_consts::CCP_CONTROLLER_BITS,
        0,
        "control privilege was lost across {IDLE:?} of application inactivity \
         (ccp=0x{privilege:08x}); the transport keepalive is not running"
    );
}

/// A camera that stops answering shows in `keepalive_unanswered` without the
/// caller sending anything of its own, and the next answer clears it. Viva
/// Studio's own probe, queued behind the keepalive's retries, made a pulled
/// cable take up to 11 s to notice.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unanswered_keepalive_is_counted_until_the_camera_answers() {
    let cam = start_camera().await;
    let info = discover_fake().await;
    let camera = connect_gige(&info).await.expect("connect failed");
    let transport = camera.transport();

    tokio::time::sleep(IDLE / 2).await;
    assert_eq!(transport.keepalive_unanswered(), 0, "the fake answers");

    cam.fake().unplug();
    let counted = tokio::time::timeout(Duration::from_secs(10), async {
        while transport.keepalive_unanswered() == 0 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await;
    assert!(counted.is_ok(), "no unanswered keepalive counted in 10 s");
    assert_eq!(transport.control_state(), viva_genicam::ControlState::Held);

    // Silent for longer than its window, the fake has taken privilege back:
    // the next probe is answered, with CCP clear.
    cam.fake().plug_in();
    let answered = tokio::time::timeout(Duration::from_secs(10), async {
        while transport.control_state() == viva_genicam::ControlState::Held {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await;
    assert!(answered.is_ok(), "the keepalive never heard back");
    assert_eq!(transport.control_state(), viva_genicam::ControlState::Lost);
    assert_eq!(
        transport.keepalive_unanswered(),
        0,
        "an answer clears the count"
    );
}

/// A camera whose port is closed is refused by the host's network stack
/// (`ECONNREFUSED`) instead of timing out. That is no answer from the camera
/// either, so it counts, and keeps counting.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refused_keepalive_counts_as_unanswered() {
    let mut cam = start_camera().await;
    let info = discover_fake().await;
    let camera = connect_gige(&info).await.expect("connect failed");
    let transport = camera.transport();

    tokio::time::sleep(IDLE / 2).await;
    assert_eq!(transport.keepalive_unanswered(), 0, "the fake answers");

    cam.power_off().await;
    let counted = tokio::time::timeout(Duration::from_secs(10), async {
        while transport.keepalive_unanswered() < 2 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await;
    assert!(
        counted.is_ok(),
        "{} unanswered keepalives counted in 10 s; expected 2",
        transport.keepalive_unanswered()
    );
}
