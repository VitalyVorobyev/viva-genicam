//! Entry point for `cargo fuzz` (CI-09). Compiled only under `--cfg fuzzing`,
//! which cargo-fuzz sets; nothing here is part of the library's API.

use std::time::{Duration, Instant};

use super::assembly::{Assembler, AssemblyConfig, ESTIMATE_CAP, LeaderInfo};
use super::receiver::TICK;
use super::stats::StreamStatsAccumulator;

/// Feed `datagrams` to a fresh assembler that asks for lost packets, one millisecond
/// apart, then let every timeout fire. Before an empty one the camera makes a pause.
/// Panics if an invariant breaks; returns the blocks that left. Once more where the
/// assembler is told that every block holds one line of `payload_size` pixels.
pub fn fuzz_assemble(packet_size: u32, payload_size: Option<usize>, datagrams: &[&[u8]]) -> usize {
    let told = payload_size.map(|size| LeaderInfo {
        timestamp: None,
        pixel_format: viva_pfnc::PixelFormat::Mono8.code(),
        width: size as u32,
        height: 1,
        padding_x: 0,
    });
    let images = [None, told];
    let runs = images.iter().take(1 + usize::from(told.is_some()));
    runs.map(|image| assemble(packet_size, payload_size, *image, datagrams))
        .sum()
}

fn assemble(
    packet_size: u32,
    payload_size: Option<usize>,
    image: Option<LeaderInfo>,
    datagrams: &[&[u8]],
) -> usize {
    let mut config = AssemblyConfig::new(packet_size);
    config.payload_size = payload_size;
    config.image = image;
    config.resend.enabled = true;
    let limit = ESTIMATE_CAP.max(payload_size.unwrap_or(0));
    let stats = StreamStatsAccumulator::new();
    let mut assembler = Assembler::new(config, stats.clone());
    let mut now = Instant::now();
    let mut out = Vec::new();
    let mut requests = Vec::new();
    for datagram in datagrams {
        now += Duration::from_millis(1);
        if datagram.is_empty() {
            now += TICK;
            assembler.settle(now);
        }
        assembler.ingest(datagram, now, &mut out);
        assembler.poll(now, &mut out);
        assembler.resend_due(now, || true, &mut requests);
    }
    // One that the caller set holds, whatever may still be asked for.
    let mut config = assembler.config();
    config.block_timeout_set = true;
    assembler.set_config(config);
    assembler.poll(now + Duration::from_secs(3600), &mut out);
    for block in &out {
        assert!(block.payload.len() <= limit, "a block outgrew its bound");
    }
    let snapshot = stats.snapshot();
    assert!(
        snapshot.frames_unsupported as usize + out.len() <= datagrams.len(),
        "more blocks than datagrams"
    );
    let delivered = out.len();
    // Splitting a block into its image and chunks reads the payload from its
    // end (TC-06); it must not panic on anything a block can hold.
    for block in out {
        let _ = super::classify_completed_block(block);
    }
    delivered
}
