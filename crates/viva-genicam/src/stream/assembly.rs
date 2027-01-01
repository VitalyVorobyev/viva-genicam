//! Socket-free GVSP block assembly (ADR-0025).
//!
//! [`Assembler`] turns datagrams into blocks. It owns no socket and no clock:
//! the receive thread hands it each datagram with the instant it arrived, and
//! calls [`Assembler::poll`] to let timeouts fire. That is what lets every rule
//! below be tested with scripted packets and invented instants.
//!
//! - **Frames in flight.** Up to [`MAX_IN_FLIGHT`] blocks assemble at once,
//!   keyed by block id, so interleaved and reordered blocks both complete. A
//!   new block beyond that closes the oldest.
//! - **In order.** Blocks leave in the order they started, so a block that
//!   completes while an older one still waits is held until that one closes.
//! - **Completion** needs the leader, the trailer and every data packet the
//!   trailer accounts for, in any order. A trailer that arrives early only
//!   records how many packets there are. A plain image whose pixels need more
//!   packets than the trailer counts needs those too
//!   ([`BlockInFlight::last_data_packet`]). A data packet that carries no data
//!   is not an arrival, and a block lacks it unless its size shows that the data
//!   ended before it ([`BlockInFlight::last_needed`]).
//! - **Without a leader.** Where the application has said which image every block holds
//!   ([`AssemblyConfig::image`]), a block that holds just that is complete without its
//!   leader, which is not asked for. Once a leader says something else, every block needs
//!   its own again.
//! - **Inactivity timeout.** A block closes incomplete when nothing has arrived
//!   for it for the block timeout (default [`DEFAULT_BLOCK_TIMEOUT`]), counted
//!   from its **last** packet — a slow transfer with small gaps completes. A
//!   camera's final refusal to send a packet again does not count as one.
//! - **Stride.** A data packet carries `packet_size − 20 − 8 − header` bytes,
//!   with the header length (8, or 20 with extended ids) read from each packet.
//! - **Buffer.** Allocated once, at `PayloadSize` when the stream knows it,
//!   else from the leader's geometry (capped at [`ESTIMATE_CAP`]); each packet
//!   is written in place at `(packet id − 1) × stride`. `PayloadSize` sizes the
//!   buffer but does not bound it: one read before a ROI change grows rather
//!   than failing every frame.
//! - **Block ids** are compared wrap-aware. A forward jump counts the skipped
//!   ids as missed frames; a block a little behind the newest is late; a long
//!   way behind, or back to 1, is a restart.
//! - **Resend.** With resend on, each block tracks its gaps
//!   ([`ResendState`]); [`Assembler::resend_due`] says which ranges to ask
//!   for, and a camera's "no longer available" answer closes a range. Where it
//!   may ask for longer than the default block timeout, the block waits for the
//!   last request. A timeout that the application set holds, and so does the
//!   limit on blocks in flight.
//! - **Sent again.** Right before the end of a block a FLIR Blackfly S sends some packets
//!   again with wrong bytes, and most of them look like good ones (SR-37). So while a block
//!   is being sent, a data packet that is marked as sent again is held back until more of
//!   that block has come. If the block ends instead, the packet is dropped and asked for
//!   once more ([`Assembler::hold_back`]). Between two blocks it is used at once.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use super::resend::{Answer, ResendConfig, ResendRequest, ResendState, STATUS_RESENT, Unanswered};
use super::stats::{IgnoredPacket, StreamStatsAccumulator};
use bytes::Bytes;
use tracing::{debug, warn};
use viva_gige::GigeStatus;
use viva_gige::{
    GVSP_EXTENDED_HEADER_SIZE, GVSP_HEADER_SIZE, GvspContent, GvspHeader, GvspLeader, GvspTrailer,
    PacketBitmap, has_extended_chunks, is_chunk_data_payload, is_image_payload, parse_header,
    parse_packet_ref,
};
use viva_pfnc::PixelFormat;

use crate::frame::FrameStatus;

/// IPv4 header counted by `GevSCPSPacketSize`.
const IPV4_HEADER_LEN: usize = 20;
/// UDP header counted by `GevSCPSPacketSize`.
const UDP_HEADER_LEN: usize = 8;

/// Blocks assembled at once. A fourth closes the oldest.
pub(crate) const MAX_IN_FLIGHT: usize = 3;

/// Inactivity after which an unfinished block closes. aravis's
/// `frame-retention` default is 100 ms too, also measured from the last
/// packet (`arvgvstream.c`, `_check_frame_completion`) — corroboration only.
pub(crate) const DEFAULT_BLOCK_TIMEOUT: Duration = Duration::from_millis(100);

/// A camera from which nothing comes for this long has stopped sending. With many
/// packets lost, a shorter silence says little.
const PAUSE: Duration = Duration::from_millis(5);

/// How long before the end of its block a leader is last asked for. With up to
/// [`LEADER_QUEUE`] packets waiting, two BFS-PGE-31S4M that were sending at 45 MB/s answered
/// 99% of the requests within 5 ms; the slowest of 247,000 answers took 11.
const LEADER_ANSWER: Duration = Duration::from_millis(10);
/// With more packets than this asked for and still to come, the answer can take longer:
/// the camera answers one request after the other.
const LEADER_QUEUE: u64 = 4;

/// How long after the last packet of a block its leader is asked for. A BFS-PGE-31S4M
/// has room for 16 blocks and a BFS-PGE-120S4M for 4, those still to be sent included.
const LEADER_KEPT: Duration = Duration::from_millis(100);

/// How far behind the newest block id a block may be and still count as late
/// rather than as the camera restarting its count. aravis uses the same 100
/// (`ARV_GV_STREAM_DISCARD_LATE_FRAME_THRESHOLD`).
const LATE_WINDOW: u64 = 100;

/// Largest buffer sized from a leader's geometry when `PayloadSize` is not
/// known. A leader is remote input; it does not get to allocate gigabytes.
pub(crate) const ESTIMATE_CAP: usize = 256 << 20;

/// Bit 15 of a GVSP status: an error.
const STATUS_ERROR: u16 = 0x8000;

/// How many packets that are sent again in a row are held back, counted from the last new
/// one. In 24 recordings with 10% of the packets dropped, the first that a Blackfly S sent
/// again between the last data packet of a block and its trailer was wrong 1,394 of 1,415
/// times, the second 12 of 405, the third 1 of 346 and a later one never (518). A few more are
/// held back because the count starts too early where a new packet is lost.
const DOUBTFUL: u32 = 8;

/// Image bytes one data packet carries at `packet_size` with a `header_len`
/// GVSP header.
pub(crate) fn payload_stride(packet_size: u32, header_len: usize) -> usize {
    (packet_size as usize).saturating_sub(IPV4_HEADER_LEN + UDP_HEADER_LEN + header_len)
}

/// Bytes an image occupies, from the leader: `size_y` lines of
/// `ceil(size_x × bits / 8) + padding_x` bytes, plus `padding_y`. Bits 23–16
/// of the PFNC code are the pixel depth, which is what makes packed formats
/// (12 bits a pixel) come out right.
fn geometry_size(image: &LeaderInfo, padding_y: u16) -> usize {
    let line = (u64::from(image.width) * pixel_bits(image)).div_ceil(8);
    let line = line + u64::from(image.padding_x);
    let total = line
        .saturating_mul(u64::from(image.height))
        .saturating_add(u64::from(padding_y));
    usize::try_from(total).unwrap_or(usize::MAX)
}

fn pixel_bits(image: &LeaderInfo) -> u64 {
    match (image.pixel_format >> 16) & 0xFF {
        0 => 8,
        bits => u64::from(bits),
    }
}

/// The bytes that an image can take, without padding. They differ where a line of packed
/// pixels ends inside a byte: some cameras round every line up, others only the whole
/// image, to a byte or to a group of pixels (see [`image_packets`]).
fn image_sizes(image: &LeaderInfo) -> [usize; 3] {
    let by_lines = geometry_size(image, 0);
    let pixels = u64::from(image.width) * u64::from(image.height);
    let whole = pixels.saturating_mul(pixel_bits(image)).div_ceil(8);
    let whole = usize::try_from(whole).unwrap_or(usize::MAX);
    let format = PixelFormat::from_code(image.pixel_format);
    let groups = format
        .image_bytes(image.width, image.height)
        .unwrap_or(whole);
    [by_lines, whole, groups]
}

/// Data packets of `stride` bytes that an image of `lines` lines needs, by its
/// pixels alone; `None` where they do not say.
///
/// A block is refused on this number, so it never asks for a byte a camera may
/// leave out. Declared padding is not counted, nor the rest of a packing group
/// the image ends inside: an Allied Vision Manta G-125B sends
/// ⌈pixels × 12 / 8⌉ bytes. A format without a name here may be compressed,
/// and event data has no geometry ([`PixelFormat::image_bytes`]).
fn image_packets(
    leader: &LeaderInfo,
    lines: u32,
    stride: usize,
    config: &AssemblyConfig,
) -> Option<u32> {
    let format = PixelFormat::from_code(leader.pixel_format);
    if matches!(format, PixelFormat::Unknown(_)) {
        return None;
    }
    format.image_bytes(leader.width, lines)?;
    let bits = u128::from(leader.width) * u128::from(lines) * u128::from(format.bits_per_pixel()?);
    let bytes = usize::try_from(bits.div_ceil(8)).ok()?;
    // A block larger than `PayloadSize` is not what the camera says it sends,
    // and one larger than the buffer may grow to cannot be assembled.
    if bytes > config.payload_size.unwrap_or(ESTIMATE_CAP) {
        return None;
    }
    u32::try_from(bytes.div_ceil(stride.max(1))).ok()
}

/// Where frame buffers come from.
///
/// The default allocates. The seam is where frames could be assembled straight
/// into a GenTL consumer's announced buffers (backlog GT-05); `viva-gentl`
/// copies each block once instead, because a `Vec` cannot soundly wrap memory
/// the consumer owns (ADR-0031).
pub(crate) trait BufferSource: Send {
    /// A zeroed buffer of exactly `len` bytes.
    fn acquire(&mut self, len: usize) -> Vec<u8>;
}

/// The default [`BufferSource`]: a fresh zeroed allocation per frame.
#[derive(Debug, Default)]
pub(crate) struct Allocate;

impl BufferSource for Allocate {
    fn acquire(&mut self, len: usize) -> Vec<u8> {
        vec![0; len]
    }
}

/// What the assembler needs to know about the stream.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct AssemblyConfig {
    /// `GevSCPSPacketSize` in force.
    pub packet_size: u32,
    /// `PayloadSize`, when known: the exact buffer size.
    pub payload_size: Option<usize>,
    /// The image that every block holds, without chunks, if the application has said it.
    pub image: Option<LeaderInfo>,
    /// Inactivity after which an unfinished block closes.
    pub block_timeout: Duration,
    /// Whether the application set that. If not, a block waits longer where
    /// [`Self::resend`] allows requests for longer.
    pub block_timeout_set: bool,
    /// Whether and how to ask for lost packets.
    pub resend: ResendConfig,
}

impl AssemblyConfig {
    /// A stream at `packet_size` with nothing else known.
    pub(crate) fn new(packet_size: u32) -> Self {
        Self {
            packet_size,
            payload_size: None,
            image: None,
            block_timeout: DEFAULT_BLOCK_TIMEOUT,
            block_timeout_set: false,
            resend: ResendConfig::default(),
        }
    }
}

/// The leader fields a frame keeps.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct LeaderInfo {
    /// `None` in [`AssemblyConfig::image`].
    pub timestamp: Option<u64>,
    pub pixel_format: u32,
    pub width: u32,
    pub height: u32,
    /// Bytes after every line of the image.
    pub padding_x: u16,
}

impl LeaderInfo {
    /// Whether a leader says this, and that nothing comes after the image.
    fn is_said_by(&self, leader: &GvspLeader) -> bool {
        !has_extended_chunks(leader.payload_type)
            && leader.image.as_ref().is_some_and(|image| {
                let geometry = (image.width, image.height, image.pixel_format);
                geometry == (self.width, self.height, self.pixel_format)
                    && (image.padding_x, image.padding_y) == (self.padding_x, 0)
            })
    }
}

/// A block the assembler is finished with.
#[derive(Debug)]
pub(crate) struct AssembledBlock {
    pub block_id: u64,
    pub status: FrameStatus,
    /// `None` when the leader was lost and the block is not known to hold
    /// [`AssemblyConfig::image`].
    pub leader: Option<LeaderInfo>,
    /// From the leader, else the trailer, else 0.
    pub payload_type: u16,
    /// Bytes up to the end of the furthest packet received; lost packets'
    /// bytes are zero.
    pub payload: Bytes,
    /// Size Y from the trailer; `None` without one.
    pub trailer_size_y: Option<u32>,
    /// Bytes the block was meant to carry, lost ones included: exact once the
    /// trailer and the last data packet arrived, else `PayloadSize` or the
    /// leader's geometry (bounded by the trailer's packet count); `None`
    /// when nothing said.
    pub expected_size: Option<usize>,
    /// When its last packet arrived: when the camera finished sending it,
    /// as near as the host can tell.
    pub last_packet: Instant,
}

#[derive(Debug)]
struct TrailerInfo {
    /// Packet id of the last data packet: the trailer's id minus one.
    last_payload_id: u32,
    size_y: u32,
    payload_type: u16,
}

/// How a block in flight was resolved.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Resolution {
    Frame(FrameStatus),
    /// A payload type the engine does not assemble.
    Unsupported,
}

#[derive(Debug)]
struct BlockInFlight {
    block_id: u64,
    /// Whether the block's packets carry extended ids.
    extended_ids: bool,
    /// Gaps to ask for, when resend is on and the block is assembled.
    resend: Option<ResendState>,
    first_packet: Instant,
    /// The last data packet that came for the first time and was not asked for, and when.
    streamed: (u32, Instant),
    /// The first of these since the block started, or since the camera last made a pause.
    resumed: (u32, Instant),
    /// The camera made a pause before this block, so it had nothing left to send.
    after_pause: bool,
    last_packet: Instant,
    leader: Option<LeaderInfo>,
    leader_payload_type: Option<u16>,
    /// What the leader should say, by [`AssemblyConfig::image`].
    told: Option<LeaderInfo>,
    /// Set when the leader names a payload type that is not assembled.
    unsupported: bool,
    trailer: Option<TrailerInfo>,
    /// Data packets the pixels of a plain image need, from the leader's
    /// geometry and the trailer's Size Y; 0 until both are in, and where they
    /// do not give the size.
    image_packets: u32,
    /// Data packets that [`Self::announced`] takes; 0 until the leader and the
    /// trailer are in, and where it is not known.
    announced_packets: u32,
    /// Whether the trailer gave the height behind [`Self::image_packets`].
    /// Otherwise it is the leader's, which a frame may fall short of.
    height_known: bool,
    /// The highest id of an empty data packet, none beyond the trailer's
    /// count: a block ends with one at most. It never counts as arrived;
    /// [`Self::last_needed`] says whether the block can do without it.
    empty: Option<u32>,
    buffer: Vec<u8>,
    /// The size the buffer was given before any packet arrived: `PayloadSize`
    /// or the leader's geometry, whichever is larger; 0 when neither is known.
    planned: usize,
    /// How many bytes the block carries, by the geometry of a plain image that its leader
    /// or [`Self::told`] gives, else by `PayloadSize`; 0 when none is known.
    announced: usize,
    /// The camera has restarted its acquisition since, so this block may never
    /// have been sent whole.
    before_restart: bool,
    /// End of the furthest byte written.
    extent: usize,
    /// Data packets received, indexed by packet id − 1.
    bitmap: PacketBitmap,
    highest_payload_id: u32,
    any_payload: bool,
    /// A data packet shorter than the stride whose place as the last packet
    /// is not yet disproved: `(packet id, length, stride)`.
    short_packet: Option<(u32, usize, usize)>,
    resolved: Option<Resolution>,
}

impl BlockInFlight {
    /// Id of the block's last data packet; `None` before the trailer.
    ///
    /// It is the one the trailer counts, or the last one a plain image's
    /// pixels need if that is later: the trailer's packet id is then too low
    /// (SR-36). A short packet ends the data, though, wherever it is, so an
    /// image that stops with one has no packets missing after it.
    fn last_data_packet(&self) -> Option<u32> {
        let counted = self.trailer.as_ref()?.last_payload_id;
        let last = match self.short_packet {
            _ if !self.height_known => 0,
            Some((id, ..)) if id < self.image_packets => id,
            _ => self.image_packets,
        };
        Some(counted.max(last))
    }

    /// Id of the last data packet the block must have to be whole; `None`
    /// before the trailer.
    ///
    /// It is [`Self::last_data_packet`], or the one before it where that one
    /// came empty and the block's size shows that the data ended before it, with
    /// a full packet (SR-35). Without that proof the empty packet is a missing
    /// one: a Blackfly S sends it in place of data (#255).
    fn last_needed(&self) -> Option<u32> {
        let last = self.last_data_packet()?;
        let size = match self.image_packets {
            0 => self.announced_packets,
            pixels => pixels,
        };
        let ends_empty = self.empty == Some(last) && (1..last).contains(&size);
        Some(last - u32::from(ends_empty))
    }

    /// The image the block holds: by its leader, or if that is lost by
    /// [`AssemblyConfig::image`], where the trailer and the amount of data fit.
    fn image(&self) -> Option<LeaderInfo> {
        self.leader.or_else(|| {
            let (told, trailer) = (self.told?, self.trailer.as_ref()?);
            let payload_type = trailer.payload_type;
            let plain = is_image_payload(payload_type) && !has_extended_chunks(payload_type);
            // As in [`Self::size_image`], 0 is a height that the trailer does not say.
            let all_lines = [0, told.height].contains(&trailer.size_y);
            (plain && all_lines && image_sizes(&told).contains(&self.extent)).then_some(told)
        })
    }

    /// Whether the block lacks a leader that it cannot do without.
    fn needs_leader(&self) -> bool {
        self.leader_payload_type.is_none() && self.told.is_none()
    }

    /// Whether every data packet the block needs is in.
    fn is_whole(&self) -> bool {
        self.last_needed()
            .is_some_and(|last| self.bitmap.first_n_complete(last as usize))
    }

    /// Work out [`Self::image_packets`] and [`Self::announced_packets`] once the
    /// leader and the trailer are in.
    ///
    /// The trailer's Size Y is the height the block delivered. At 0 (a camera
    /// that does not fill it, or a trailer too short to hold it) or above the
    /// leader's, the height is not known. The trailer's count then stands, but
    /// an empty packet is still held against the leader's height.
    fn size_image(&mut self, config: &AssemblyConfig) {
        let Some(trailer) = &self.trailer else {
            return;
        };
        let (leader, payload_type) = match (&self.leader, self.leader_payload_type, &self.told) {
            (Some(leader), Some(payload_type), _) => (leader, payload_type),
            (None, None, Some(told)) => (told, trailer.payload_type),
            _ => return,
        };
        let header_len = if self.extended_ids {
            GVSP_EXTENDED_HEADER_SIZE
        } else {
            GVSP_HEADER_SIZE
        };
        let stride = payload_stride(config.packet_size, header_len);
        self.announced_packets =
            u32::try_from(self.announced.div_ceil(stride.max(1))).unwrap_or(u32::MAX);
        if !is_image_payload(payload_type) || has_extended_chunks(payload_type) {
            return;
        }
        self.height_known = (1..=leader.height).contains(&trailer.size_y);
        let lines = if self.height_known {
            trailer.size_y
        } else {
            leader.height
        };
        // The application has said that every block has this height.
        self.height_known |= self.leader.is_none() && trailer.size_y == 0;
        self.image_packets = image_packets(leader, lines, stride, config).unwrap_or(0);
    }

    /// Whether the camera should still have this block, whose leader is missing, when it
    /// gets to a request for that: it is sending the first half of the block, and will be
    /// for a while, or has made pauses before the block and after its end.
    fn is_kept(&self, now: Instant, stride: usize, waiting: u64) -> bool {
        let Some(last) = self.last_data_packet().or_else(|| self.data_end(stride)) else {
            return false;
        };
        // A block that goes on after its announced end is not over.
        if self.trailer.is_some() || self.highest_payload_id == last {
            // Where the camera sends without pauses, a silence means lost packets.
            let silent = now.saturating_duration_since(self.last_packet);
            return self.after_pause && silent >= PAUSE;
        }
        // The rest of the block follows at the pace of its last data packets.
        let ((id, at), (from_id, from)) = (self.streamed, self.resumed);
        let took = at.saturating_duration_since(from);
        let steps = id.saturating_sub(from_id).max(1);
        let rest = took.saturating_mul(last.saturating_sub(id)) / steps;
        let since = now.saturating_duration_since(at);
        let in_time = waiting <= LEADER_QUEUE && rest >= since + LEADER_ANSWER;
        self.highest_payload_id <= last / 2 && in_time
    }

    /// The last data packet by what is known before the trailer: a short one ends the data
    /// (SR-36), else the announced size tells. `None` if neither does.
    fn data_end(&self, stride: usize) -> Option<u32> {
        match self.short_packet {
            Some((id, ..)) => Some(id),
            None if self.announced == 0 => None,
            None => u32::try_from(self.announced.div_ceil(stride)).ok(),
        }
    }

    /// The trailer's packet id, once the block seems to have been sent whole
    /// and its trailer has not come, and since when it does: its last data packet
    /// is in, a newer block has started (`newest` is its id and start), or the
    /// camera has stopped sending.
    fn lost_trailer(
        &self,
        newest: (u64, Instant),
        now: Instant,
        stride: usize,
        config: &AssemblyConfig,
    ) -> Option<(u32, Instant)> {
        if self.trailer.is_some() || self.before_restart {
            return None;
        }
        // The announced size tells nothing once more than that has come.
        let data_packets = self.data_end(stride)?;
        if self.highest_payload_id > data_packets {
            return None;
        }
        let delay = config.resend.delay;
        // `None` where the caller set more than can be added: then never.
        let quiet_for = |wait| self.last_packet.checked_add(wait);
        let since = if self.highest_payload_id == data_packets {
            quiet_for(delay)?
        } else if self.block_id != newest.0 {
            // Blocks may arrive interleaved, so an older one must be quiet too.
            newest.1.max(quiet_for(delay)?)
        } else if self.any_payload {
            // Half the timeout leaves time to ask again.
            quiet_for(delay.max(config.block_timeout / 2))?
        } else {
            // After a leader alone the data may still be far off (see `poll`).
            return None;
        };
        if now < since {
            return None;
        }
        let next = data_packets.checked_add(1)?;
        // The data may end with an empty packet, and the trailer then follows
        // that one (SR-35).
        let trailer = next.checked_add(u32::from(self.empty == Some(next)))?;
        Some((trailer, since))
    }
}

/// Where a packet's block stands relative to the blocks already seen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Order {
    /// The first block of the stream, or id 0 (outside the sequence).
    Unordered,
    /// Newer than any so far; `missed` ids were skipped.
    Next { missed: u64 },
    /// Older than the newest, within [`LATE_WINDOW`]: closed or never seen.
    Late,
    /// The camera started counting again.
    Restart,
}

/// Signed distance from `last` to `next` in the 16-bit id cycle 1..=65535,
/// which skips 0. Positive is newer; the cycle is split at its midpoint.
fn distance16(last: u64, next: u64) -> i64 {
    const CYCLE: i64 = 65535;
    let pos = |id: u64| (id as i64 - 1).rem_euclid(CYCLE);
    let d = (pos(next) - pos(last)).rem_euclid(CYCLE);
    if d > CYCLE / 2 { d - CYCLE } else { d }
}

/// Classify `next` against the newest block id so far.
fn classify(last: Option<u64>, next: u64, extended_ids: bool, leader: bool) -> Order {
    let Some(last) = last else {
        return Order::Unordered;
    };
    if next == 0 && !extended_ids {
        return Order::Unordered;
    }
    let d = if extended_ids {
        next.wrapping_sub(last) as i64
    } else {
        distance16(last, next)
    };
    // Block ids start at 1. A *leader* of block 1 from anything but its
    // predecessor is a camera that restarted acquisition and its count;
    // without this a restart after fewer than LATE_WINDOW blocks would discard
    // the new blocks as late, and in 16-bit mode a restart past id 32 768
    // would read as a huge gap. Only a leader starts a block: a stray data
    // packet or duplicate of an old block 1 is late, not a new acquisition.
    if next == 1 && leader && d != 1 && d != 0 {
        return Order::Restart;
    }
    if d > 0 {
        Order::Next {
            missed: d as u64 - 1,
        }
    } else if d.unsigned_abs() <= LATE_WINDOW {
        Order::Late
    } else {
        Order::Restart
    }
}

/// A packet's content, once the formats the engine does not assemble are out.
enum Content<'a> {
    Leader(GvspLeader),
    Payload(&'a [u8]),
    Trailer(GvspTrailer),
}

/// Warnings worth saying once per stream rather than once per packet.
#[derive(Debug, Default)]
struct Warned {
    size_mismatch: bool,
    out_of_range: bool,
    unsupported: bool,
    short_image: bool,
    /// A leader said something else than [`AssemblyConfig::image`], which no longer counts.
    other_image: bool,
}

/// How a GVSP status that answers a resend request is acted on, or `None`
/// for any other status. The names are Wireshark's `GEV_STATUS_*`. Gone and
/// gone-with-previous close only the named ids; "not yet available" and "temporarily
/// unavailable" leave it to its retries.
fn resend_answer(status: u16) -> Option<Option<Answer>> {
    match GigeStatus::from_raw(status) {
        GigeStatus::PacketUnavailable | GigeStatus::PacketRemovedFromMemory => {
            Some(Some(Answer::Gone))
        }
        GigeStatus::PacketAndPreviousRemovedFromMemory => Some(Some(Answer::GoneWithPrevious)),
        GigeStatus::PacketNotYetAvailable | GigeStatus::PacketTemporarilyUnavailable => Some(None),
        _ => None,
    }
}

/// A packet that is held back, see [`Assembler::hold_back`].
struct HeldBack {
    arrived: Instant,
    block_id: u64,
    packet_id: u32,
    datagram: Vec<u8>,
}

/// Assembles GVSP blocks from datagrams. See the module documentation.
pub(crate) struct Assembler {
    config: AssemblyConfig,
    stats: StreamStatsAccumulator,
    buffers: Box<dyn BufferSource>,
    in_flight: VecDeque<BlockInFlight>,
    last_block_id: Option<u64>,
    /// Whether the trailer of that block has come.
    ended: bool,
    /// When the last packet of any kind came.
    last_packet: Option<Instant>,
    /// Nothing has come for [`PAUSE`], and since then neither new data of that block nor
    /// another block: it is over, whether its trailer came or not.
    paused: bool,
    unanswered: Unanswered,
    /// Packets sent again since the last new one.
    sent_again: u32,
    /// The first [`DOUBTFUL`] of them, in the order they arrived.
    held_back: Vec<HeldBack>,
    spare_bitmaps: Vec<PacketBitmap>,
    largest_estimate: usize,
    warned: Warned,
}

impl Assembler {
    pub(crate) fn new(config: AssemblyConfig, stats: StreamStatsAccumulator) -> Self {
        Self::with_buffers(config, stats, Box::new(Allocate))
    }

    pub(crate) fn with_buffers(
        config: AssemblyConfig,
        stats: StreamStatsAccumulator,
        buffers: Box<dyn BufferSource>,
    ) -> Self {
        Self {
            config,
            stats,
            buffers,
            in_flight: VecDeque::with_capacity(MAX_IN_FLIGHT + 1),
            last_block_id: None,
            ended: false,
            last_packet: None,
            paused: false,
            unanswered: Unanswered::default(),
            sent_again: 0,
            held_back: Vec::new(),
            spare_bitmaps: Vec::new(),
            largest_estimate: 0,
            warned: Warned::default(),
        }
    }

    pub(crate) fn config(&self) -> AssemblyConfig {
        self.config
    }

    /// Change the configuration. Blocks already in flight keep their buffers.
    pub(crate) fn set_config(&mut self, config: AssemblyConfig) {
        self.config = config;
    }

    /// The largest frame the stream has announced: `PayloadSize`, or the
    /// biggest leader geometry seen. For sizing the socket's receive buffer.
    pub(crate) fn frame_size_hint(&self) -> Option<usize> {
        match self.config.payload_size {
            Some(size) => Some(size.max(self.largest_estimate)),
            None if self.largest_estimate > 0 => Some(self.largest_estimate),
            None => None,
        }
    }

    /// Blocks currently assembling or waiting to leave in order.
    #[cfg(test)]
    pub(crate) fn in_flight(&self) -> usize {
        self.in_flight.len()
    }

    /// Take one datagram that arrived at `now`. Blocks that finish are
    /// appended to `out` in the order they started.
    pub(crate) fn ingest(&mut self, datagram: &[u8], now: Instant, out: &mut Vec<AssembledBlock>) {
        let last_packet = self.last_packet.replace(now);
        let header = parse_header(datagram).ok();
        if let Some(header) = &header {
            let (block_id, id) = (header.block_id, header.packet_id);
            self.unanswered.came(block_id, id, header.status, now);
        }
        let resent = header.is_some_and(|header| header.status == STATUS_RESENT);
        if resent && self.hold_back(datagram, now) {
            return;
        }
        let before = self.progress();
        // This one first: it may be another copy of one that is held back, and a better one.
        self.assemble(datagram, last_packet, now, out);
        if self.progress() == before {
            return;
        }
        self.sent_again = 0;
        if self.ended {
            // Not at once: the next block may start now, and some cameras do not take a
            // request well then.
            self.drop_held_back(now.checked_add(self.config.resend.delay));
            return;
        }
        // The camera has sent more of the block, so what is held back is good.
        self.paused = false;
        for good in std::mem::take(&mut self.held_back) {
            self.assemble(&good.datagram, last_packet, good.arrived, out);
        }
    }

    /// How far the camera is: the newest block, the last of its packets that came for the
    /// first time, and whether its trailer has come.
    fn progress(&self) -> (Option<u64>, Option<u32>, bool) {
        let newest = self.last_block_id;
        let mut blocks = self.in_flight.iter().rev();
        let block = blocks.find(|block| Some(block.block_id) == newest);
        (newest, block.map(|block| block.streamed.0), self.ended)
    }

    /// Hold back `datagram`, which is marked as sent again, if its block lacks the data and
    /// the newest block is not over yet. Returns whether it is held back.
    ///
    /// Of the packets that a FLIR Blackfly S sent again right before the trailer or the next
    /// block, 555 of 1,292 had wrong bytes. With more data of the block after them it was none
    /// of 163,427. After the trailer it was none of 25,179, and six in about a day of other
    /// recordings (ADR-0025, 2026-12-30 amendment).
    fn hold_back(&mut self, datagram: &[u8], now: Instant) -> bool {
        self.sent_again = self.sent_again.saturating_add(1);
        if self.ended || self.paused || self.sent_again > DOUBTFUL {
            return false;
        }
        // One that is dropped could not be asked for once more.
        if !self.config.resend.enabled {
            return false;
        }
        let Ok(packet) = parse_packet_ref(datagram) else {
            return false;
        };
        // An empty one is not an arrival: it is still missing.
        if !matches!(packet.content, GvspContent::Payload(data) if !data.is_empty()) {
            return false;
        }
        let (block_id, packet_id) = (packet.header.block_id, packet.header.packet_id);
        let block = self.in_flight.iter_mut().find(|b| b.block_id == block_id);
        let Some(block) = block else {
            return false;
        };
        let resend = block.resend.as_mut();
        if !resend.is_some_and(|resend| resend.held_back(packet_id)) {
            return false;
        }
        block.last_packet = now;
        let same = |held: &HeldBack| (held.block_id, held.packet_id) == (block_id, packet_id);
        if self.held_back.iter().any(same) {
            self.stats.record_duplicate_packet();
            return true;
        }
        self.held_back.push(HeldBack {
            arrived: now,
            block_id,
            packet_id,
            datagram: datagram.to_vec(),
        });
        true
    }

    /// The newest block is over, and what is held back came right before its end. Drop it,
    /// and ask for it once more from `due` on; never if that is `None`.
    fn drop_held_back(&mut self, due: Option<Instant>) {
        let max_requests = self.config.resend.max_requests;
        for dropped in std::mem::take(&mut self.held_back) {
            let (block_id, packet_id) = (dropped.block_id, dropped.packet_id);
            debug!(
                block_id,
                packet_id, "dropping a packet sent again that may have wrong bytes"
            );
            self.stats.record_ignored_packet(IgnoredPacket::Untrusted);
            let block = self.in_flight.iter_mut().find(|b| b.block_id == block_id);
            if let Some(resend) = block.and_then(|block| block.resend.as_mut()) {
                resend.dropped(packet_id, due, max_requests);
            }
        }
    }

    /// Nothing waits in the socket at `now`. After a pause the newest block is over, also if
    /// its trailer is lost.
    pub(crate) fn settle(&mut self, now: Instant) {
        if self.last_packet.is_some_and(|at| at + PAUSE <= now) {
            self.paused = true;
            self.drop_held_back(Some(now));
        }
    }

    /// Place one datagram that arrived at `now`, after another at `last_packet`.
    fn assemble(
        &mut self,
        datagram: &[u8],
        last_packet: Option<Instant>,
        now: Instant,
        out: &mut Vec<AssembledBlock>,
    ) {
        // A camera that cannot resend a packet answers with a bare header, so
        // the status is read before anything else is parsed.
        if let Ok(header) = parse_header(datagram)
            && let Some(answer) = resend_answer(header.status)
        {
            // A final refusal brings nothing, so it does not keep the block open:
            // complete frames behind it would wait.
            if answer.is_none() {
                self.touch(header.block_id, now);
            }
            self.stats.record_ignored_packet(IgnoredPacket::ErrorStatus);
            self.on_resend_answer(&header, answer);
            return;
        }
        let packet = match parse_packet_ref(datagram) {
            Ok(packet) => packet,
            Err(err) => {
                debug!(error = %err, len = datagram.len(), "ignoring a datagram that is not GVSP");
                self.stats.record_ignored_packet(IgnoredPacket::Malformed);
                return;
            }
        };
        let header = packet.header;
        let content = match packet.content {
            GvspContent::Leader(leader) => Content::Leader(leader),
            GvspContent::Payload(data) => Content::Payload(data),
            GvspContent::Trailer(trailer) => Content::Trailer(trailer),
            other => {
                let format = match other {
                    GvspContent::Unsupported { packet_format } => packet_format,
                    _ => 0,
                };
                self.touch(header.block_id, now);
                self.ignore_unsupported(format_args!(
                    "GVSP packet format {format:#04x} (block {}) is not assembled",
                    header.block_id
                ));
                return;
            }
        };

        let is_trailer = matches!(content, Content::Trailer(_));
        if !is_trailer && header.status & STATUS_ERROR != 0 {
            self.touch(header.block_id, now);
            debug!(
                block_id = header.block_id,
                packet_id = header.packet_id,
                status = format_args!("{:#06x}", header.status),
                "ignoring a GVSP packet whose status reports an error"
            );
            self.stats.record_ignored_packet(IgnoredPacket::ErrorStatus);
            return;
        }

        // A leader that comes late says as much about the blocks after it.
        if let (Content::Leader(leader), Some(told)) = (&content, self.told_image())
            && !told.is_said_by(leader)
        {
            self.forget_told_image(leader);
        }
        let is_leader = matches!(content, Content::Leader(_));
        let Some(index) = self.admit(&header, is_leader, last_packet, now, out) else {
            self.stats.record_ignored_packet(IgnoredPacket::Late);
            return;
        };
        self.ended |= is_trailer && self.last_block_id == Some(header.block_id);
        let block = &mut self.in_flight[index];
        // One that was held back is older than the packet that showed it to be good.
        block.last_packet = block.last_packet.max(now);
        match block.resolved {
            // Every packet of a complete block is in; this one is a repeat.
            Some(Resolution::Frame(FrameStatus::Complete)) => {
                self.stats.record_duplicate_packet();
                return;
            }
            // Closed and waiting for an older block to leave first.
            Some(_) => {
                self.stats.record_ignored_packet(IgnoredPacket::Late);
                return;
            }
            None => {}
        }

        let arrived = match content {
            Content::Leader(leader) => {
                self.on_leader(index, leader);
                true
            }
            Content::Payload(data) => self.on_payload(index, &header, data),
            Content::Trailer(trailer) => self.on_trailer(index, &header, trailer),
        };
        if arrived {
            self.track_arrival(index, header.packet_id, is_trailer, now);
        }
        self.try_complete(index, now);
        self.emit(out);
    }

    /// Tell the block's resend state that packet `id` arrived.
    fn track_arrival(&mut self, index: usize, id: u32, is_trailer: bool, now: Instant) {
        let delay = self.config.resend.delay;
        let block = &mut self.in_flight[index];
        let Some(resend) = block.resend.as_mut() else {
            return;
        };
        // Neither an answer nor a duplicate shows how fast the camera sends.
        if id >= resend.frontier() && !is_trailer {
            if now.saturating_duration_since(block.streamed.1) >= PAUSE {
                block.resumed = (id, now);
            }
            block.streamed = (id, now);
        }
        if resend.arrived(id, now, delay) {
            self.stats.record_resend_recovered();
        }
        if is_trailer {
            resend.trailer(id);
        }
    }

    /// A camera's answer to a resend request it could not serve.
    fn on_resend_answer(&mut self, header: &GvspHeader, answer: Option<Answer>) {
        let block = self
            .in_flight
            .iter_mut()
            .find(|b| b.block_id == header.block_id && b.resolved.is_none());
        let (Some(block), Some(answer)) = (block, answer) else {
            debug!(
                block_id = header.block_id,
                packet_id = header.packet_id,
                status = format_args!("{:#06x}", header.status),
                "resend answer for a block not in flight, or one to retry"
            );
            return;
        };
        let Some(resend) = block.resend.as_mut() else {
            return;
        };
        let gone = resend.unavailable(header.packet_id, answer);
        debug!(
            block_id = header.block_id,
            packet_id = header.packet_id,
            status = format_args!("{:#06x}", header.status),
            gone,
            "the camera cannot resend these packets"
        );
        if gone > 0 {
            self.stats.record_resend_unavailable(gone);
        }
    }

    /// Whether the newest block has only just begun, so that a request for an
    /// older one waits.
    ///
    /// One that reached a BFS-PGE-120S4M within half a millisecond of a leader
    /// made it leave out that block's first packet, and at times send the wrong
    /// pixels for the rest of the block. The wait is as long as a gap's, but no
    /// more than half the time between the last two blocks: at a high frame
    /// rate a block is never old, and nothing would be asked for. Nor does
    /// anything wait once the block's trailer is in: the thread only looks when a
    /// packet arrives or after [`TICK`](super::receiver::TICK), and in the pause
    /// after a short block it would be too late.
    fn newest_is_starting(&self, now: Instant) -> bool {
        if self.in_flight.back().is_some_and(|b| b.trailer.is_some()) {
            return false;
        }
        let mut newest_first = self.in_flight.iter().rev().map(|block| block.first_packet);
        let (Some(newest), Some(before)) = (newest_first.next(), newest_first.next()) else {
            return false;
        };
        let apart = newest.saturating_duration_since(before);
        now.saturating_duration_since(newest) < self.config.resend.delay.min(apart / 2)
    }

    /// Append the resend requests due at `now`, in block order. A leader is only asked for
    /// if `up_to_date`: whether everything that has arrived was read.
    pub(crate) fn resend_due(
        &mut self,
        now: Instant,
        up_to_date: impl Fn() -> bool,
        out: &mut Vec<ResendRequest>,
    ) {
        let config = self.config.resend;
        if !config.enabled {
            return;
        }
        let packet_size = self.config.packet_size;
        let Some(newest) = self.in_flight.back().map(|b| (b.block_id, b.first_packet)) else {
            return;
        };
        let starting = self.newest_is_starting(now);
        let states = self.in_flight.iter().filter_map(|b| b.resend.as_ref());
        let mut waiting = states.map(ResendState::waiting).sum();
        for block in self.in_flight.iter_mut() {
            if block.resolved.is_some() || (starting && block.block_id != newest.0) {
                continue;
            }
            let last_data_packet = block.last_data_packet();
            let header_len = if block.extended_ids {
                GVSP_EXTENDED_HEADER_SIZE
            } else {
                GVSP_HEADER_SIZE
            };
            let stride = payload_stride(packet_size, header_len).max(1);
            let lost_trailer = block.lost_trailer(newest, now, stride, &self.config);
            // A Blackfly S that is asked for the leader of a block that it no longer has
            // stops sending until its stream channel is closed.
            let kept =
                block.leader.is_none() && block.is_kept(now, stride, waiting) && up_to_date();
            let silent = now.saturating_duration_since(block.last_packet);
            let gone = block.block_id != newest.0 || (silent >= LEADER_KEPT && up_to_date());
            let Some(resend) = block.resend.as_mut() else {
                continue;
            };
            resend.hold_leader(!kept);
            if gone {
                resend.give_up_leader();
            }
            // Leader, data packets and trailer: from the trailer once it has
            // come, else from the buffer, else from what has been seen.
            let mut packets = match last_data_packet {
                Some(last) => u64::from(last) + 2,
                None if !block.buffer.is_empty() => block.buffer.len().div_ceil(stride) as u64 + 2,
                None => u64::from(resend.frontier()) + 1,
            };
            if let Some((trailer, since)) = lost_trailer {
                // Ids 0 to the trailer's: a stale `PayloadSize` can make the buffer
                // larger than the block.
                packets = packets.min(u64::from(trailer)) + 1;
                resend.sent_through(trailer, since, now, config.allowed(packets));
            }
            let done = resend.due(
                now,
                &config,
                packets,
                (block.block_id, block.extended_ids),
                &mut self.unanswered,
                out,
            );
            waiting += done.newly_requested;
            if done.newly_requested > 0 {
                self.stats.record_resend_requested(done.newly_requested);
            }
            if done.budget_spent {
                self.stats.record_resend_budget_spent();
                debug!(
                    block_id = block.block_id,
                    packets,
                    budget = config.budget,
                    "resend budget spent: no more requests for this block"
                );
            }
        }
    }

    /// Close every block that has been silent for the block timeout.
    pub(crate) fn poll(&mut self, now: Instant, out: &mut Vec<AssembledBlock>) {
        let timeout = self.config.block_timeout;
        let newest = self.in_flight.len().saturating_sub(1);
        for index in 0..self.in_flight.len() {
            let block = &self.in_flight[index];
            if block.resolved.is_some()
                || now.saturating_duration_since(block.last_packet) < timeout
            {
                continue;
            }
            // aravis does not time out the newest block while its leader is
            // the only packet received: some devices send the leader early, at
            // acquisition start (`_check_frame_completion`). A newer block, or
            // the in-flight limit, still closes it.
            if index == newest
                && block.leader.is_some()
                && !block.any_payload
                && block.trailer.is_none()
            {
                continue;
            }
            // The resend limits may allow requests for longer than the default.
            let asking = |state: &ResendState| state.may_bring_more(now);
            if !self.config.block_timeout_set
                && self.config.resend.enabled
                && block.resend.as_ref().is_some_and(asking)
            {
                continue;
            }
            self.close(index);
        }
        self.emit(out);
    }

    fn touch(&mut self, block_id: u64, now: Instant) {
        if let Some(block) = self.in_flight.iter_mut().find(|b| b.block_id == block_id) {
            block.last_packet = now;
        }
    }

    fn ignore_unsupported(&mut self, what: std::fmt::Arguments<'_>) {
        if !self.warned.unsupported {
            self.warned.unsupported = true;
            warn!(
                "{what}; the receive engine assembles images (0x0001, 0x4001, 0x0005) and chunk \
                 data (0x0004, 0x4004). Such packets are counted in packets_ignored_unsupported"
            );
        }
        self.stats.record_ignored_packet(IgnoredPacket::Unsupported);
    }

    /// The index of the packet's block, starting it if it is new; `None` for
    /// a late packet.
    fn admit(
        &mut self,
        header: &GvspHeader,
        leader: bool,
        last_packet: Option<Instant>,
        now: Instant,
        out: &mut Vec<AssembledBlock>,
    ) -> Option<usize> {
        if let Some(index) = self
            .in_flight
            .iter()
            .position(|b| b.block_id == header.block_id)
        {
            return Some(index);
        }
        // The end of the last block, silence, the start of this one. Where one of the
        // three is missing, packets may be lost, and the camera made no pause. The first
        // block of a stream needs only its start: a stream that is opened on a camera
        // that already runs mostly begins in the middle of a block.
        let mut after_pause = header.packet_id <= 1
            && last_packet
                .is_none_or(|last| self.ended && now.saturating_duration_since(last) >= PAUSE);
        match classify(
            self.last_block_id,
            header.block_id,
            header.extended_ids,
            leader,
        ) {
            Order::Late => return None,
            Order::Next { missed } => {
                if missed > 0 {
                    debug!(
                        missed,
                        before = header.block_id,
                        "block ids skipped: blocks the camera sent that never arrived"
                    );
                    self.stats.record_missed_frames(missed);
                    after_pause = false;
                }
                self.last_block_id = Some(header.block_id);
            }
            Order::Restart => {
                debug!(
                    previous = self.last_block_id,
                    block_id = header.block_id,
                    "block ids restarted"
                );
                self.last_block_id = Some(header.block_id);
                for block in &mut self.in_flight {
                    block.before_restart = true;
                }
            }
            Order::Unordered => {
                if header.block_id != 0 || header.extended_ids {
                    self.last_block_id = Some(header.block_id);
                }
            }
        }

        self.ended = false;
        // The one before is over, trailer or not.
        self.drop_held_back(Some(now));

        // The in-flight limit: the oldest block gives way, closed with
        // whatever it has.
        while self.in_flight.len() >= MAX_IN_FLIGHT {
            if self.in_flight[0].resolved.is_none() {
                self.close(0);
            }
            self.emit(out);
        }

        let stride = payload_stride(self.config.packet_size, header.header_len).max(1);
        let told = self.told_image();
        let told_size = told.map(|image| geometry_size(&image, 0));
        let estimate = told_size.map(|size| size.min(ESTIMATE_CAP));
        let (buffer, packets) = match self.config.payload_size.or(estimate) {
            Some(size) => (self.buffers.acquire(size), size.div_ceil(stride)),
            None => (Vec::new(), 0),
        };
        let resend = match told {
            Some(_) => ResendState::without_leader(),
            None => ResendState::default(),
        };
        let mut bitmap = self.spare_bitmaps.pop().unwrap_or_default();
        bitmap.reset(packets);
        self.in_flight.push_back(BlockInFlight {
            block_id: header.block_id,
            extended_ids: header.extended_ids,
            resend: self.config.resend.enabled.then_some(resend),
            first_packet: now,
            streamed: (header.packet_id, now),
            resumed: (header.packet_id, now),
            after_pause,
            last_packet: now,
            leader: None,
            leader_payload_type: None,
            told,
            unsupported: false,
            trailer: None,
            image_packets: 0,
            announced_packets: 0,
            height_known: false,
            empty: None,
            planned: buffer.len(),
            announced: told_size.or(self.config.payload_size).unwrap_or(0),
            before_restart: false,
            buffer,
            extent: 0,
            bitmap,
            highest_payload_id: 0,
            any_payload: false,
            short_packet: None,
            resolved: None,
        });
        Some(self.in_flight.len() - 1)
    }

    fn on_leader(&mut self, index: usize, leader: GvspLeader) {
        let block = &mut self.in_flight[index];
        if block.leader_payload_type.is_some() {
            // A repeated leader for a block in flight changes nothing.
            self.stats.record_duplicate_packet();
            return;
        }
        block.leader_payload_type = Some(leader.payload_type);
        if is_chunk_data_payload(leader.payload_type) {
            // Chunk data (`0x0004`) has no geometry to size the buffer from:
            // it is `PayloadSize` when the stream knows it, and otherwise
            // grows with the packets, as any block's does past an estimate.
            block.leader = Some(LeaderInfo {
                timestamp: Some(leader.timestamp),
                pixel_format: 0,
                width: 0,
                height: 0,
                padding_x: 0,
            });
            block.size_image(&self.config);
            return;
        }
        let Some(image) = leader
            .image
            .filter(|_| is_image_payload(leader.payload_type))
        else {
            block.unsupported = true;
            block.resend = None;
            block.buffer = Vec::new();
            let payload_type = leader.payload_type;
            let block_id = block.block_id;
            self.ignore_unsupported(format_args!(
                "GVSP payload type {payload_type:#06x} (block {block_id}) is not assembled"
            ));
            return;
        };
        let info = LeaderInfo {
            timestamp: Some(leader.timestamp),
            pixel_format: image.pixel_format,
            width: image.width,
            height: image.height,
            padding_x: image.padding_x,
        };
        block.leader = Some(info);
        // `PayloadSize` normally covers the geometry; a stale one read before
        // a ROI or format change does not, and the leader wins.
        let size = geometry_size(&info, image.padding_y);
        // Chunks come on top of the geometry, and only `PayloadSize` counts them.
        if !has_extended_chunks(leader.payload_type) {
            block.announced = size;
        } else if block.announced < size {
            // A stale one, read before the image grew.
            block.announced = 0;
        }
        let estimate = size.min(ESTIMATE_CAP);
        self.largest_estimate = self.largest_estimate.max(estimate);
        block.planned = block.planned.max(estimate);
        if block.buffer.len() < estimate {
            if block.buffer.is_empty() {
                block.buffer = self.buffers.acquire(estimate);
            } else {
                block.buffer.resize(estimate, 0);
            }
        }
        block.size_image(&self.config);
    }

    /// [`AssemblyConfig::image`], unless a leader has said something else.
    fn told_image(&self) -> Option<LeaderInfo> {
        self.config.image.filter(|_| !self.warned.other_image)
    }

    /// A leader says something else than [`AssemblyConfig::image`], which counts for no
    /// block any more. Those without a leader, the one of this leader too, are measured
    /// without it from now on. Their leaders are still not asked for.
    fn forget_told_image(&mut self, leader: &GvspLeader) {
        self.warned.other_image = true;
        let says = |width, height, code| (width, height, PixelFormat::from_code(code));
        let image = leader.image.as_ref();
        warn!(
            payload_type = format_args!("{:#06x}", leader.payload_type),
            sent = ?image.map(|image| says(image.width, image.height, image.pixel_format)),
            told = ?self.config.image.map(|told| says(told.width, told.height, told.pixel_format)),
            "the camera does not send the image that the stream was told, or sends chunks or \
             padding with it: from now on a frame needs its leader"
        );
        for block in &mut self.in_flight {
            if block.told.take().is_none() || block.leader_payload_type.is_some() {
                continue;
            }
            block.planned = self.config.payload_size.unwrap_or(0);
            block.announced = block.planned;
            block.announced_packets = 0;
            block.image_packets = 0;
            // Packets beyond the trailer were only missing by that image.
            if let (Some(resend), Some(trailer)) = (block.resend.as_mut(), &block.trailer) {
                resend.trailer(trailer.last_payload_id.saturating_add(1));
            }
            // It may have been complete, and wait for an older one to leave.
            if let Some(Resolution::Frame(FrameStatus::Complete)) = block.resolved {
                block.resolved = None;
            }
        }
    }

    /// Bytes a block's buffer may grow to: [`ESTIMATE_CAP`], or `PayloadSize`
    /// if the camera declares more.
    fn buffer_limit(&self) -> usize {
        ESTIMATE_CAP.max(self.config.payload_size.unwrap_or(0))
    }

    /// Place a data packet. Returns whether it counts as having arrived for
    /// resend: a packet beyond the frame does not, a refused one does — the
    /// camera would only send the same bytes again.
    fn on_payload(&mut self, index: usize, header: &GvspHeader, data: &[u8]) -> bool {
        let packet_size = self.config.packet_size;
        let limit = self.buffer_limit() as u64;
        let block = &mut self.in_flight[index];
        if block.unsupported {
            self.stats.record_ignored_packet(IgnoredPacket::Unsupported);
            return false;
        }
        let packet_id = header.packet_id;
        let stride = payload_stride(packet_size, header.header_len);
        if packet_id == 0 || stride == 0 {
            self.stats.record_ignored_packet(IgnoredPacket::Malformed);
            return false;
        }
        // A data packet that carries no data is not an arrival. Taken for one,
        // it would pass as the block's short last packet and complete the block
        // without that packet's data. Its gap stays open, so resend asks for
        // the packet again. It still shows that the camera has started sending
        // the block, which `poll` needs. Whether the data ended before it is
        // decided when all else is in, so the order of arrival does not matter.
        if data.is_empty() {
            block.any_payload = true;
            // Beyond the trailer's count it cannot be the block's last.
            let beyond = block
                .trailer
                .as_ref()
                .is_some_and(|t| packet_id > t.last_payload_id);
            // One is kept, and counted when the block leaves.
            if beyond || block.empty.is_some() {
                self.stats.record_ignored_packet(IgnoredPacket::Malformed);
            }
            if !beyond {
                block.empty = block.empty.max(Some(packet_id));
            }
            debug!(
                block_id = block.block_id,
                packet_id, "a GVSP data packet carries no data"
            );
            return false;
        }
        // Before the leader, what an image needs beyond a trailer whose id is
        // too low is not known: such a packet is kept, as one that came before
        // the trailer is.
        if block.leader_payload_type.is_some()
            && block
                .last_data_packet()
                .is_some_and(|last| packet_id > last)
        {
            self.out_of_range(index, packet_id, data.len());
            return false;
        }
        let slot = (packet_id - 1) as usize;
        if block.bitmap.contains(slot) {
            self.stats.record_duplicate_packet();
            return true;
        }
        if data.len() > stride {
            // Written at our stride it would overlap the next packet: the two
            // ends disagree about the packet size (SR-02). Refusing it leaves
            // the frame incomplete, which is visible, rather than complete and
            // scrambled, which is not.
            let block_id = block.block_id;
            self.size_mismatch(block_id, packet_id, data.len(), stride);
            return true;
        }
        let offset = slot as u64 * stride as u64;
        let end = offset + data.len() as u64;
        if end > limit {
            self.out_of_range(index, packet_id, data.len());
            return false;
        }
        let (offset, end) = (offset as usize, end as usize);
        if end > block.buffer.len() {
            block.buffer.resize(end, 0);
        }
        block.buffer[offset..end].copy_from_slice(data);
        block.extent = block.extent.max(end);
        block.bitmap.grow(slot + 1);
        block.bitmap.set(slot);
        block.any_payload = true;
        block.highest_payload_id = block.highest_payload_id.max(packet_id);

        // A short packet is legitimate only as the block's last. Of two short
        // packets the lower cannot be last; the higher stays pending until a
        // packet beyond it, or the trailer, shows it is not last either.
        let known_last = block.trailer.as_ref().map(|t| t.last_payload_id);
        let mut mismatches: Vec<(u32, usize, usize)> = Vec::new();
        if data.len() < stride {
            let this = (packet_id, data.len(), stride);
            match block.short_packet {
                Some(pending) if pending.0 < packet_id => {
                    mismatches.push(pending);
                    block.short_packet = Some(this);
                }
                Some(_) => mismatches.push(this),
                None => block.short_packet = Some(this),
            }
        }
        if let Some(pending) = block.short_packet
            && (pending.0 < block.highest_payload_id
                || known_last.is_some_and(|last| pending.0 < last))
        {
            block.short_packet = None;
            mismatches.push(pending);
        }
        for (id, len, stride) in mismatches {
            self.refuse_short(index, id, len, stride);
        }
        true
    }

    /// A data packet shorter than the stride turned out not to be the last:
    /// the camera's stride is not ours, so its bytes sit in the wrong place.
    /// It is taken back out — bit cleared, bytes zeroed — so the frame closes
    /// incomplete instead of completing with shifted data (Codex review of
    /// #194). The camera would send the same bytes again, so it is not asked
    /// for.
    fn refuse_short(&mut self, index: usize, packet_id: u32, len: usize, stride: usize) {
        let block = &mut self.in_flight[index];
        let slot = (packet_id - 1) as usize;
        if block.bitmap.clear(slot) {
            let offset = slot * stride;
            let end = (offset + len).min(block.buffer.len());
            block.buffer[offset.min(end)..end].fill(0);
        }
        let block_id = block.block_id;
        self.size_mismatch(block_id, packet_id, len, stride);
    }

    /// Take the trailer. Returns whether it is the block's first: a repeat is
    /// not an arrival, since its packet id can be that of a missing data
    /// packet.
    fn on_trailer(&mut self, index: usize, header: &GvspHeader, trailer: GvspTrailer) -> bool {
        let limit = self.buffer_limit();
        let block = &mut self.in_flight[index];
        if block.trailer.is_some() {
            self.stats.record_duplicate_packet();
            return false;
        }
        let last_payload_id = header.packet_id.saturating_sub(1);
        block.trailer = Some(TrailerInfo {
            last_payload_id,
            size_y: trailer.size_y,
            payload_type: trailer.payload_type,
        });
        if block.empty.take_if(|id| *id > last_payload_id).is_some() {
            self.stats.record_ignored_packet(IgnoredPacket::Malformed);
        }
        block.size_image(&self.config);
        if block.unsupported {
            block.resolved = Some(Resolution::Unsupported);
            return true;
        }
        if header.status & STATUS_ERROR != 0 {
            block.resolved = Some(Resolution::Frame(FrameStatus::DeviceStatus(
                GigeStatus::from_raw(header.status),
            )));
            self.stats
                .record_missing_packets(missing_with_trailer(block) as u64);
            return true;
        }
        // The trailer is remote input: track no more packets than the buffer
        // could hold, however many it claims. A claim beyond that can never
        // complete, and closes on the timeout like any other gap.
        let stride = payload_stride(self.config.packet_size, header.header_len).max(1);
        block
            .bitmap
            .grow((last_payload_id as usize).min(limit.div_ceil(stride)));
        if let Some(short) = block.short_packet
            && short.0 < last_payload_id
        {
            block.short_packet = None;
            self.refuse_short(index, short.0, short.1, short.2);
        }
        true
    }

    fn try_complete(&mut self, index: usize, now: Instant) {
        let delay = self.config.resend.delay;
        let block = &mut self.in_flight[index];
        let unknown = block.leader.is_none() && block.told.is_none();
        if block.resolved.is_some() || block.unsupported || unknown {
            return;
        }
        let (Some(trailer), Some(last)) = (&block.trailer, block.last_data_packet()) else {
            return;
        };
        let counted = trailer.last_payload_id;
        if block.is_whole() {
            if block.image().is_some() {
                block.resolved = Some(Resolution::Frame(FrameStatus::Complete));
            }
        } else if block.bitmap.first_n_complete(counted as usize)
            && let Some(resend) = block.resend.as_mut()
        {
            // Everything the trailer counts is in and the image goes on: no
            // later packet shows these gaps, so they are opened here.
            let bitmap = &block.bitmap;
            let missing = (counted + 1..=last).filter(|id| !bitmap.contains(*id as usize - 1));
            resend.beyond_trailer(counted + 1, missing, now + delay);
        }
    }

    /// Resolve an unfinished block with what it has.
    fn close(&mut self, index: usize) {
        let block = &mut self.in_flight[index];
        if block.unsupported {
            block.resolved = Some(Resolution::Unsupported);
            return;
        }
        let status = if let Some(trailer) = &block.trailer {
            let counted = trailer.last_payload_id;
            if block.height_known
                && block.image_packets > counted
                && block.bitmap.first_n_complete(counted as usize)
                && !self.warned.short_image
            {
                self.warned.short_image = true;
                warn!(
                    block_id = block.block_id,
                    counted,
                    needed = block.image_packets,
                    "every data packet the GVSP trailer counts arrived, and the image needs more: \
                     the frame is incomplete. If this camera's images are smaller than their \
                     leader says, please report it"
                );
            }
            let missing = missing_with_trailer(block);
            self.stats.record_missing_packets(missing as u64);
            FrameStatus::Incomplete {
                missing_packets: missing,
            }
        } else {
            // Without a trailer the count is a lower bound: the holes below the
            // highest packet seen, the trailer itself and a lost leader.
            let holes = (0..block.highest_payload_id as usize)
                .filter(|slot| !block.bitmap.contains(*slot))
                .count() as u64;
            let leader = u64::from(block.needs_leader());
            self.stats.record_missing_packets(holes + 1 + leader);
            if block
                .resend
                .as_ref()
                .is_some_and(ResendState::lost_to_the_budget)
            {
                self.stats.record_resend_budget_spent();
            }
            FrameStatus::TrailerMissing
        };
        debug!(
            block_id = block.block_id,
            ?status,
            "closing an unfinished block"
        );
        block.resolved = Some(Resolution::Frame(status));
    }

    /// Hand out resolved blocks from the front, in the order they started.
    fn emit(&mut self, out: &mut Vec<AssembledBlock>) {
        while self.in_flight.front().is_some_and(|b| b.resolved.is_some()) {
            let Some(mut block) = self.in_flight.pop_front() else {
                break;
            };
            let resolution = block.resolved.expect("checked above");
            // An empty packet right after the last of the data leaves nothing
            // out. Any other is counted.
            if block.empty.is_some()
                && !(block.is_whole() && block.last_needed() < block.last_data_packet())
            {
                self.stats.record_ignored_packet(IgnoredPacket::Malformed);
            }
            self.spare_bitmaps.push(std::mem::take(&mut block.bitmap));
            let status = match resolution {
                Resolution::Unsupported => {
                    self.stats.record_unsupported_block();
                    continue;
                }
                Resolution::Frame(status) => status,
            };
            let expected_size = expected_size(&block, status, self.config.packet_size);
            let leader = block.image();
            let mut buffer = std::mem::take(&mut block.buffer);
            buffer.truncate(block.extent);
            let (trailer_size_y, trailer_type) = match block.trailer.take() {
                Some(t) => (Some(t.size_y), Some(t.payload_type)),
                None => (None, None),
            };
            out.push(AssembledBlock {
                block_id: block.block_id,
                status,
                leader,
                payload_type: block.leader_payload_type.or(trailer_type).unwrap_or(0),
                payload: Bytes::from(buffer),
                trailer_size_y,
                expected_size,
                last_packet: block.last_packet,
            });
        }
    }

    fn out_of_range(&mut self, index: usize, packet_id: u32, len: usize) {
        if !self.warned.out_of_range {
            self.warned.out_of_range = true;
            let block = &self.in_flight[index];
            warn!(
                block_id = block.block_id,
                packet_id,
                len,
                buffer = block.buffer.len(),
                payload_size = self.config.payload_size,
                "a GVSP data packet lies beyond the frame: either past the packet count the \
                 trailer gave and the image's pixels, or past PayloadSize. If PayloadSize was \
                 read before a format or chunk change, read it again"
            );
        }
        self.stats.record_ignored_packet(IgnoredPacket::OutOfRange);
    }

    fn size_mismatch(&mut self, block_id: u64, packet_id: u32, len: usize, stride: usize) {
        if !self.warned.size_mismatch {
            self.warned.size_mismatch = true;
            warn!(
                block_id,
                packet_id,
                observed = len,
                expected = stride,
                packet_size = self.config.packet_size,
                "a GVSP data packet that is not the block's last carries {len} bytes where the \
                 packet size implies {stride}. The camera and the host disagree about \
                 GevSCPSPacketSize (SR-02); retry with an explicit packet size of 1500"
            );
        }
        self.stats.record_size_mismatch();
    }
}

/// The size a block was meant to have (GenTL's `BUFFER_INFO_DATA_SIZE`): its
/// length when complete; exact too when the trailer and the last data packet
/// arrived, since the last packet ends the payload; otherwise the planned size,
/// no larger than the packets the block needs ([`BlockInFlight::last_needed`])
/// allow and no smaller than what arrived.
fn expected_size(block: &BlockInFlight, status: FrameStatus, packet_size: u32) -> Option<usize> {
    if status.is_complete() {
        return Some(block.extent);
    }
    let header_len = if block.extended_ids {
        GVSP_EXTENDED_HEADER_SIZE
    } else {
        GVSP_HEADER_SIZE
    };
    let stride = payload_stride(packet_size, header_len).max(1);
    let trailer_bound = block.last_needed().map(|last| {
        let last = last as usize;
        (last, last.saturating_mul(stride))
    });
    if let Some((last, _)) = trailer_bound
        && last > 0
        && block.bitmap.contains(last - 1)
    {
        return Some(block.extent);
    }
    if block.planned == 0 {
        return None;
    }
    let planned = match trailer_bound {
        Some((_, bound)) if bound > 0 => block.planned.min(bound),
        _ => block.planned,
    };
    Some(planned.max(block.extent))
}

/// Packets missing from a block whose trailer arrived: data packets not
/// received, those the image needs beyond the trailer's count included, plus
/// the leader if it was lost. Bounded by the bitmap, not by the count the
/// trailer claims.
fn missing_with_trailer(block: &BlockInFlight) -> u32 {
    let last = block.last_needed().unwrap_or(0) as usize;
    let tracked = last.min(block.bitmap.len());
    let holes = (0..tracked)
        .filter(|slot| !block.bitmap.contains(*slot))
        .count()
        + (last - tracked);
    // Where all data are in and they are not [`AssemblyConfig::image`], nobody knows
    // what they are: the leader is missing after all.
    let other = block.leader_payload_type.is_none() && holes == 0 && block.image().is_none();
    let missing = holes + usize::from(block.needs_leader() || other);
    u32::try_from(missing).unwrap_or(u32::MAX)
}

#[cfg(test)]
mod tests {
    //! Datagrams come from `viva_fake_gige::gvsp`, written from the GigE Vision
    //! field tables with the fake's own constants (ADR-0019); instants are
    //! invented, so nothing here sleeps.

    use super::*;
    use crate::stream::resend::{MAX_UNANSWERED, ResendRequest};
    use viva_fake_gige::{BlockSpec, Datagram, PacketKind, block_datagrams, image_size};
    use viva_fake_gige::{MONO8, MONO12_PACKED, PacketScript, ScriptStep};

    const PACKET_SIZE: u32 = 576;
    const MS: Duration = Duration::from_millis(1);

    fn image(len: usize, seed: u32) -> Vec<u8> {
        (0..len as u32)
            .map(|i| {
                i.wrapping_mul(2_654_435_761)
                    .wrapping_add(seed)
                    .rotate_right(13) as u8
            })
            .collect()
    }

    fn spec(block_id: u64, width: u32, height: u32) -> BlockSpec {
        BlockSpec::image(block_id, width, height, MONO8, PACKET_SIZE)
    }

    fn assembler() -> (Assembler, StreamStatsAccumulator) {
        let stats = StreamStatsAccumulator::new();
        (
            Assembler::new(AssemblyConfig::new(PACKET_SIZE), stats.clone()),
            stats,
        )
    }

    /// Feed every datagram at `at`, collecting what finishes.
    fn feed(asm: &mut Assembler, datagrams: &[Datagram], at: Instant) -> Vec<AssembledBlock> {
        let mut out = Vec::new();
        for d in datagrams {
            asm.ingest(&d.bytes, at, &mut out);
        }
        out
    }

    fn poll(asm: &mut Assembler, at: Instant) -> Vec<AssembledBlock> {
        let mut out = Vec::new();
        asm.settle(at);
        asm.poll(at, &mut out);
        out
    }

    #[test]
    fn an_ordered_block_completes_with_its_leader_fields() {
        let (mut asm, stats) = assembler();
        let img = image(64 * 32, 1);
        let mut s = spec(7, 64, 32);
        s.timestamp = 0xABCD;
        s.payload_type = 0x4001;
        let out = feed(&mut asm, &block_datagrams(&s, &img), Instant::now());
        assert_eq!(out.len(), 1);
        let block = &out[0];
        assert_eq!(block.status, FrameStatus::Complete);
        assert_eq!(block.block_id, 7);
        assert_eq!(block.payload.as_ref(), img.as_slice());
        assert_eq!(block.payload_type, 0x4001, "TC-05: the chunk bit survives");
        let leader = block.leader.expect("leader kept");
        assert_eq!(
            (leader.width, leader.height, leader.timestamp),
            (64, 32, Some(0xABCD))
        );
        assert_eq!(block.trailer_size_y, Some(32));
        assert_eq!(asm.in_flight(), 0);
        let snap = stats.snapshot();
        assert_eq!(
            snap.packets_ignored() + snap.packets_duplicate,
            0,
            "{snap:?}"
        );
    }

    /// The stride is `packet size − 28 − header`, with the header length read
    /// from each packet: 540 bytes at 576 with standard ids, 528 with extended.
    #[test]
    fn extended_ids_use_the_20_byte_header_stride() {
        let (mut asm, _) = assembler();
        let img = image(64 * 32, 2);
        let mut s = spec(0x0001_0000_0000_0001, 64, 32);
        s.extended_ids = true;
        let datagrams = block_datagrams(&s, &img);
        assert_eq!(datagrams[1].bytes.len(), 20 + 528);
        let out = feed(&mut asm, &datagrams, Instant::now());
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].block_id, 0x0001_0000_0000_0001);
        assert_eq!(out[0].payload.as_ref(), img.as_slice());
    }

    #[test]
    fn an_early_trailer_only_records_the_packet_count() {
        let (mut asm, _) = assembler();
        let img = image(64 * 32, 3);
        let script = PacketScript::new().step(ScriptStep::TrailerBeforeLastPayload { block: 1 });
        let datagrams = script.apply(block_datagrams(&spec(1, 64, 32), &img));
        let (head, last) = datagrams.split_at(datagrams.len() - 1);
        let t0 = Instant::now();
        assert!(
            feed(&mut asm, head, t0).is_empty(),
            "the trailer alone must not close it"
        );
        let out = feed(&mut asm, last, t0);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].status, FrameStatus::Complete);
        assert_eq!(out[0].payload.as_ref(), img.as_slice());
    }

    #[test]
    fn a_repeated_leader_is_a_duplicate_not_a_reset() {
        let (mut asm, stats) = assembler();
        let img = image(64 * 32, 4);
        let script = PacketScript::new().step(ScriptStep::RepeatLeader { block: 1, after: 2 });
        let out = feed(
            &mut asm,
            &script.apply(block_datagrams(&spec(1, 64, 32), &img)),
            Instant::now(),
        );
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].payload.as_ref(), img.as_slice());
        assert_eq!(stats.snapshot().packets_duplicate, 1);
    }

    /// Inactivity, not age: a block whose packets keep coming completes however
    /// long it takes; one that falls silent closes one timeout after its last
    /// packet.
    #[test]
    fn the_timeout_counts_from_the_last_packet() {
        let (mut asm, stats) = assembler();
        let img = image(216 * 100, 5);
        let datagrams = block_datagrams(&spec(1, 216, 100), &img);
        assert_eq!(datagrams.len(), 42);
        let t0 = Instant::now();
        let mut out = Vec::new();
        for (i, d) in datagrams.iter().enumerate() {
            // 60 ms apart: 2.5 s from leader to trailer.
            let at = t0 + 60 * MS * i as u32;
            out.extend(poll(&mut asm, at));
            asm.ingest(&d.bytes, at, &mut out);
        }
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].status, FrameStatus::Complete);

        // Silence after packet 5 of the next block closes it 100 ms later.
        let next = block_datagrams(&spec(2, 216, 100), &img);
        let t1 = t0 + Duration::from_secs(10);
        assert!(feed(&mut asm, &next[..6], t1).is_empty());
        assert!(poll(&mut asm, t1 + 99 * MS).is_empty());
        let closed = poll(&mut asm, t1 + 100 * MS);
        assert_eq!(closed.len(), 1);
        assert_eq!(closed[0].status, FrameStatus::TrailerMissing);
        // Five data packets arrived (1..=5): no holes below them, the trailer
        // is the only packet known to be missing.
        assert_eq!(stats.snapshot().packets_missing, 1);
    }

    #[test]
    fn a_shorter_timeout_applies_to_blocks_in_flight() {
        let (mut asm, _) = assembler();
        let datagrams = block_datagrams(&spec(1, 64, 32), &image(64 * 32, 6));
        let t0 = Instant::now();
        feed(&mut asm, &datagrams[..2], t0);
        asm.set_config(AssemblyConfig {
            block_timeout: 10 * MS,
            ..asm.config()
        });
        assert_eq!(poll(&mut asm, t0 + 10 * MS).len(), 1);
    }

    /// aravis does not time out the newest block while its leader is all it
    /// has: some devices send the leader early.
    #[test]
    fn a_leader_alone_does_not_time_out_while_it_is_the_newest() {
        let (mut asm, _) = assembler();
        let first = block_datagrams(&spec(1, 64, 32), &image(64 * 32, 7));
        let t0 = Instant::now();
        feed(&mut asm, &first[..1], t0);
        assert!(poll(&mut asm, t0 + Duration::from_secs(5)).is_empty());
        // A newer block makes it an ordinary block, which then times out.
        let second = block_datagrams(&spec(2, 64, 32), &image(64 * 32, 8));
        let t1 = t0 + Duration::from_secs(6);
        feed(&mut asm, &second[..1], t1);
        let closed = poll(&mut asm, t1);
        assert_eq!(closed.len(), 1);
        assert_eq!(closed[0].block_id, 1);
        assert_eq!(closed[0].status, FrameStatus::TrailerMissing);
    }

    #[test]
    fn interleaved_blocks_complete_and_leave_in_order() {
        let (mut asm, _) = assembler();
        let a = image(64 * 32, 9);
        let b = image(64 * 32, 10);
        let merged = viva_fake_gige::interleave(
            block_datagrams(&spec(1, 64, 32), &a),
            block_datagrams(&spec(2, 64, 32), &b),
        );
        let out = feed(&mut asm, &merged, Instant::now());
        let ids: Vec<u64> = out.iter().map(|b| b.block_id).collect();
        assert_eq!(ids, vec![1, 2]);
        assert_eq!(out[0].payload.as_ref(), a.as_slice());
        assert_eq!(out[1].payload.as_ref(), b.as_slice());
    }

    /// A block that completes while an older one is still open waits for it:
    /// frames leave in the order they started.
    #[test]
    fn a_complete_block_waits_for_an_older_open_one() {
        let (mut asm, _) = assembler();
        let older = block_datagrams(&spec(1, 64, 32), &image(64 * 32, 11));
        let newer = block_datagrams(&spec(2, 64, 32), &image(64 * 32, 12));
        let t0 = Instant::now();
        // Block 1 loses its trailer; block 2 arrives whole.
        assert!(feed(&mut asm, &older[..older.len() - 1], t0).is_empty());
        assert!(feed(&mut asm, &newer, t0).is_empty(), "held behind block 1");
        let out = poll(&mut asm, t0 + 100 * MS);
        let order: Vec<(u64, FrameStatus)> = out.iter().map(|b| (b.block_id, b.status)).collect();
        assert_eq!(
            order,
            vec![(1, FrameStatus::TrailerMissing), (2, FrameStatus::Complete)]
        );
    }

    #[test]
    fn a_fourth_block_closes_the_oldest() {
        let (mut asm, _) = assembler();
        let t0 = Instant::now();
        for id in 1..=3 {
            let d = block_datagrams(&spec(id, 64, 32), &image(64 * 32, id as u32));
            assert!(feed(&mut asm, &d[..2], t0).is_empty());
        }
        assert_eq!(asm.in_flight(), MAX_IN_FLIGHT);
        let d = block_datagrams(&spec(4, 64, 32), &image(64 * 32, 4));
        let out = feed(&mut asm, &d[..1], t0);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].block_id, 1);
        assert_eq!(out[0].status, FrameStatus::TrailerMissing);
        assert_eq!(asm.in_flight(), MAX_IN_FLIGHT);
    }

    #[test]
    fn sixteen_bit_ids_wrap_past_zero() {
        assert_eq!(distance16(65535, 1), 1);
        assert_eq!(distance16(65534, 1), 2);
        assert_eq!(distance16(1, 65535), -1);
        assert_eq!(distance16(10, 7), -3);
        assert_eq!(distance16(100, 200), 100);
        assert_eq!(
            classify(Some(65535), 1, false, true),
            Order::Next { missed: 0 }
        );
        assert_eq!(
            classify(Some(65534), 2, false, true),
            Order::Next { missed: 2 }
        );
        assert_eq!(classify(Some(500), 450, false, true), Order::Late);
        assert_eq!(classify(Some(500), 300, false, true), Order::Restart);
        // Back to 1 is a restart, however near or far.
        assert_eq!(classify(Some(50), 1, false, true), Order::Restart);
        assert_eq!(classify(Some(40_000), 1, false, true), Order::Restart);
        assert_eq!(classify(None, 9, false, true), Order::Unordered);
        assert_eq!(classify(Some(9), 0, false, true), Order::Unordered);
        // A data packet, or a repeat, of an old block 1 is late, not a restart.
        assert_eq!(classify(Some(50), 1, false, false), Order::Late);
        assert_eq!(classify(Some(1), 1, false, true), Order::Late);
    }

    #[test]
    fn sixty_four_bit_ids_count_gaps_without_wrapping() {
        assert_eq!(
            classify(Some(1 << 40), (1 << 40) + 3, true, true),
            Order::Next { missed: 2 }
        );
        assert_eq!(
            classify(Some(1 << 40), (1 << 40) - 5, true, true),
            Order::Late
        );
        assert_eq!(classify(Some(1 << 40), 1, true, true), Order::Restart);
    }

    #[test]
    fn skipped_block_ids_count_as_missed_and_old_ones_as_late() {
        let (mut asm, stats) = assembler();
        let t0 = Instant::now();
        let mut out = Vec::new();
        for id in [65533u64, 65534, 65535, 1, 3, 7] {
            out.extend(feed(
                &mut asm,
                &block_datagrams(&spec(id, 32, 32), &image(1024, 1)),
                t0,
            ));
        }
        assert_eq!(out.len(), 6);
        assert_eq!(stats.snapshot().frames_missed, 1 + 3);
        // Block 2 turns up after 7: late, not a new block.
        feed(
            &mut asm,
            &block_datagrams(&spec(2, 32, 32), &image(1024, 1)),
            t0,
        );
        let snap = stats.snapshot();
        assert_eq!(snap.packets_ignored_late, 4, "{snap:?}");
        assert_eq!(asm.in_flight(), 0);
    }

    /// `PayloadSize` sizes the buffer; a stale one smaller than the frame —
    /// read before Width grew — does not fail the frame.
    #[test]
    fn a_stale_payload_size_grows_rather_than_fails() {
        let stats = StreamStatsAccumulator::new();
        let mut config = AssemblyConfig::new(PACKET_SIZE);
        config.payload_size = Some(1000);
        let mut asm = Assembler::new(config, stats.clone());
        let img = image(2048, 13);
        let out = feed(
            &mut asm,
            &block_datagrams(&spec(1, 64, 32), &img),
            Instant::now(),
        );
        assert_eq!(out[0].status, FrameStatus::Complete);
        assert_eq!(out[0].payload.as_ref(), img.as_slice());
        assert_eq!(stats.snapshot().packets_ignored_out_of_range, 0);
    }

    /// A data packet beyond the count the trailer gave is out of range.
    #[test]
    fn a_packet_beyond_the_trailer_count_is_out_of_range() {
        let (mut asm, stats) = assembler();
        let datagrams = block_datagrams(&spec(1, 64, 32), &image(2048, 22));
        let mut extra = datagrams[1].clone();
        // Packet id 9 in a block whose trailer says 4 data packets.
        extra.bytes[7] = 9;
        let t0 = Instant::now();
        let mut order = datagrams.clone();
        order.push(extra);
        let out = feed(&mut asm, &order, t0);
        assert_eq!(out.len(), 1);
        assert_eq!(
            stats.snapshot().packets_ignored_late,
            1,
            "after the block left"
        );

        let (mut asm, stats) = assembler();
        let mut early = datagrams[..datagrams.len() - 1].to_vec();
        let trailer = datagrams.last().unwrap().clone();
        early.retain(|d| d.packet_id != 2);
        early.push(trailer);
        let mut extra = datagrams[1].clone();
        extra.bytes[7] = 9;
        early.push(extra);
        assert!(feed(&mut asm, &early, t0).is_empty());
        assert_eq!(stats.snapshot().packets_ignored_out_of_range, 1);
    }

    /// `PayloadSize` is a ceiling, not a promise: an EVT block or a shorter
    /// frame delivers what was sent, not the whole buffer.
    #[test]
    fn a_block_smaller_than_payload_size_is_delivered_at_its_own_length() {
        let stats = StreamStatsAccumulator::new();
        let mut config = AssemblyConfig::new(PACKET_SIZE);
        config.payload_size = Some(1 << 20);
        let mut asm = Assembler::new(config, stats);
        let img = image(824, 14);
        let out = feed(
            &mut asm,
            &block_datagrams(&spec(1, 1, 824), &img),
            Instant::now(),
        );
        assert_eq!(out[0].payload.as_ref(), img.as_slice());
    }

    /// The buffer is handed in once, at `PayloadSize`, and written in place.
    #[test]
    fn the_buffer_is_acquired_once_per_block_at_payload_size() {
        #[derive(Clone, Default)]
        struct Recording(std::sync::Arc<std::sync::Mutex<Vec<usize>>>);
        impl BufferSource for Recording {
            fn acquire(&mut self, len: usize) -> Vec<u8> {
                self.0.lock().unwrap().push(len);
                vec![0; len]
            }
        }
        let source = Recording::default();
        let mut config = AssemblyConfig::new(PACKET_SIZE);
        config.payload_size = Some(64 * 32);
        let mut asm = Assembler::with_buffers(
            config,
            StreamStatsAccumulator::new(),
            Box::new(source.clone()),
        );
        let t0 = Instant::now();
        for id in 1..=3 {
            feed(
                &mut asm,
                &block_datagrams(&spec(id, 64, 32), &image(2048, 1)),
                t0,
            );
        }
        assert_eq!(*source.0.lock().unwrap(), vec![2048, 2048, 2048]);
    }

    /// Without `PayloadSize`, a packed format is sized from its bit depth, not
    /// a whole number of bytes a pixel.
    #[test]
    fn a_packed_leader_sizes_the_buffer_by_bit_depth() {
        let (mut asm, _) = assembler();
        let size = image_size(MONO12_PACKED, 64, 32);
        let img = image(size, 15);
        let s = BlockSpec::image(1, 64, 32, MONO12_PACKED, PACKET_SIZE);
        let out = feed(&mut asm, &block_datagrams(&s, &img), Instant::now());
        assert_eq!(out[0].payload.len(), 3072);
        assert_eq!(out[0].payload.as_ref(), img.as_slice());
        assert_eq!(asm.frame_size_hint(), Some(3072));
    }

    #[test]
    fn a_leader_cannot_allocate_more_than_the_cap() {
        let (mut asm, _) = assembler();
        let s = spec(1, u32::MAX, u32::MAX);
        feed(&mut asm, &block_datagrams(&s, &[])[..1], Instant::now());
        assert_eq!(asm.frame_size_hint(), Some(ESTIMATE_CAP));
    }

    /// A data packet longer than the stride would overlap its neighbour; it is
    /// refused and counted, so the frame is visibly incomplete instead of
    /// silently scrambled. A short packet is legitimate only as the last.
    #[test]
    fn packets_off_the_stride_are_counted() {
        let (mut asm, stats) = assembler();
        // The camera believes 600, we believe 576: every full packet is long.
        let mut s = spec(1, 64, 32);
        s.packet_size = 600;
        let out = feed(
            &mut asm,
            &block_datagrams(&s, &image(2048, 16)),
            Instant::now(),
        );
        assert!(out.is_empty());
        assert_eq!(stats.snapshot().packets_size_mismatch, 3);

        // The camera believes 500: full packets are short, and packet 1 is
        // shown not to be the last once packet 2 arrives.
        let (mut asm, stats) = assembler();
        let mut s = spec(1, 64, 32);
        s.packet_size = 500;
        feed(
            &mut asm,
            &block_datagrams(&s, &image(2048, 17)),
            Instant::now(),
        );
        // Packets 1..=4 are short, 5 is the last: four mismatches.
        assert_eq!(stats.snapshot().packets_size_mismatch, 4);
    }

    /// A short packet that is not the last is taken back out: the frame closes
    /// incomplete, with zeros where it was, instead of completing with shifted
    /// data (Codex review of #194).
    #[test]
    fn a_frame_of_short_packets_is_not_complete() {
        let (mut asm, stats) = assembler();
        let mut s = spec(1, 64, 32);
        s.packet_size = 500;
        let t0 = Instant::now();
        let mut out = feed(&mut asm, &block_datagrams(&s, &image(2048, 17)), t0);
        out.extend(poll(&mut asm, t0 + Duration::from_secs(1)));
        assert_eq!(out.len(), 1);
        assert_eq!(
            out[0].status,
            FrameStatus::Incomplete { missing_packets: 4 },
            "packets 1..=4 are short and not the last"
        );
        assert!(out[0].payload[..540 * 4].iter().all(|b| *b == 0));
        assert_eq!(stats.snapshot().packets_size_mismatch, 4);
    }

    /// A data packet that carries no data is not an arrival. Taken for one,
    /// it passed as the block's short last packet and the block completed
    /// without that packet's data, also when it came after the trailer, as an
    /// answer to a resend request does (status `0x0100`). A FLIR Blackfly S
    /// once gave a frame that was reported complete with 609 552 of its
    /// 614 400 bytes: its 68 full packets, without the last one. An empty
    /// packet would explain it.
    #[test]
    fn an_empty_last_data_packet_does_not_complete_the_block() {
        for (extended_ids, resent) in [(false, false), (false, true), (true, true)] {
            let (mut asm, stats) = assembler();
            let block = BlockSpec {
                extended_ids,
                ..spec(3, 64, 32)
            };
            let mut datagrams = block_datagrams(&block, &image(2048, 41));
            let last = datagrams.len() - 2;
            assert_eq!(datagrams[last].kind, PacketKind::Payload);
            datagrams[last].bytes.truncate(if extended_ids {
                GVSP_EXTENDED_HEADER_SIZE
            } else {
                GVSP_HEADER_SIZE
            });
            if resent {
                datagrams[last].bytes[..2].copy_from_slice(&[0x01, 0x00]);
                datagrams.swap(last, last + 1);
            }
            let t0 = Instant::now();
            assert!(feed(&mut asm, &datagrams, t0).is_empty());
            let out = poll(&mut asm, t0 + Duration::from_secs(1));
            assert_eq!(
                out[0].status,
                FrameStatus::Incomplete { missing_packets: 1 }
            );
            let snap = stats.snapshot();
            assert_eq!(
                (snap.packets_ignored_malformed, snap.packets_size_mismatch),
                (1, 0)
            );
        }
    }

    /// `datagram` as data packet `id` without data.
    fn emptied(datagram: &Datagram, id: u32) -> Datagram {
        let mut empty = datagram.clone();
        empty.packet_id = id;
        if empty.bytes[4] & 0x80 != 0 {
            empty.bytes[16..20].copy_from_slice(&id.to_be_bytes());
            empty.bytes.truncate(GVSP_EXTENDED_HEADER_SIZE);
        } else {
            empty.bytes[5..8].copy_from_slice(&id.to_be_bytes()[1..]);
            empty.bytes.truncate(GVSP_HEADER_SIZE);
        }
        empty
    }

    /// An image can end exactly with a full packet. An empty one after it then
    /// leaves nothing out, and does not cost the frame, also where `PayloadSize`
    /// is larger than the image.
    #[test]
    fn an_empty_data_packet_after_the_last_of_the_data_is_accepted() {
        for payload_size in [None, Some(1 << 20)] {
            let (mut asm, stats) = assembler();
            let mut config = asm.config();
            config.payload_size = payload_size;
            asm.set_config(config);
            let stride = payload_stride(PACKET_SIZE, GVSP_HEADER_SIZE);
            let img = image(4 * stride, 45);
            let mut datagrams = block_datagrams(&spec(3, stride as u32, 4), &img);
            let mut trailer = datagrams.pop().expect("the trailer");
            trailer.packet_id = 6;
            trailer.bytes[7] = 6;
            datagrams.push(emptied(&datagrams[4], 5));
            datagrams.push(trailer);
            let out = feed(&mut asm, &datagrams, Instant::now());
            assert_eq!(out[0].status, FrameStatus::Complete);
            assert_eq!(out[0].payload.as_ref(), img.as_slice());
            assert_eq!(stats.snapshot().packets_ignored_malformed, 0);
        }
    }

    /// An empty data packet beyond the data does not turn the block's short
    /// last packet into one in the middle, which would be refused.
    #[test]
    fn an_empty_data_packet_beyond_the_data_does_not_cost_the_last_one() {
        let (mut asm, stats) = assembler();
        let img = image(2048, 46);
        let mut datagrams = block_datagrams(&spec(3, 64, 32), &img);
        let at = datagrams.len() - 1;
        let beyond = emptied(&datagrams[1], datagrams[at].packet_id);
        datagrams.insert(at, beyond);
        let out = feed(&mut asm, &datagrams, Instant::now());
        assert_eq!(out[0].status, FrameStatus::Complete);
        assert_eq!(out[0].payload.as_ref(), img.as_slice());
        assert_eq!(stats.snapshot().packets_size_mismatch, 0);
    }

    /// An empty data packet is not an arrival, but it shows that the camera
    /// has started sending the block. The newest block then times out without
    /// its trailer, instead of waiting as a leader sent early.
    #[test]
    fn an_empty_data_packet_ends_the_wait_for_an_early_leader() {
        let (mut asm, _) = assembler();
        let mut datagrams = block_datagrams(&spec(1, 64, 32), &image(64 * 32, 44));
        datagrams[1].bytes.truncate(GVSP_HEADER_SIZE);
        let t0 = Instant::now();
        assert!(feed(&mut asm, &datagrams[..2], t0).is_empty());
        let out = poll(&mut asm, t0 + Duration::from_secs(1));
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].status, FrameStatus::TrailerMissing);
    }

    fn resend_assembler() -> (Assembler, StreamStatsAccumulator) {
        let stats = StreamStatsAccumulator::new();
        let mut config = AssemblyConfig::new(PACKET_SIZE);
        config.resend.enabled = true;
        (Assembler::new(config, stats.clone()), stats)
    }

    fn due(asm: &mut Assembler, at: Instant) -> Vec<ResendRequest> {
        let mut out = Vec::new();
        asm.resend_due(at, || true, &mut out);
        out
    }

    /// What the receive thread does while nothing arrives, every millisecond
    /// after `t0` until a block leaves: poll, then ask.
    fn idle(
        asm: &mut Assembler,
        t0: Instant,
        mut ms: std::ops::RangeInclusive<u32>,
    ) -> Vec<AssembledBlock> {
        ms.find_map(|ms| {
            let out = poll(asm, t0 + ms * MS);
            due(asm, t0 + ms * MS);
            (!out.is_empty()).then_some(out)
        })
        .unwrap_or_default()
    }

    /// `datagrams` in every order.
    fn every_order(datagrams: &[Datagram]) -> Vec<Vec<Datagram>> {
        if datagrams.len() <= 1 {
            return vec![datagrams.to_vec()];
        }
        let mut orders = Vec::new();
        for first in 0..datagrams.len() {
            let mut rest = datagrams.to_vec();
            let head = rest.remove(first);
            for mut tail in every_order(&rest) {
                tail.insert(0, head.clone());
                orders.push(tail);
            }
        }
        orders
    }

    /// Give the block's trailer, the last of `datagrams`, packet id `id`.
    fn renumber_trailer(datagrams: &mut [Datagram], id: u32) {
        let trailer = datagrams.last_mut().expect("a trailer");
        assert_eq!(trailer.kind, PacketKind::Trailer);
        trailer.packet_id = id;
        if trailer.bytes[4] & 0x80 != 0 {
            trailer.bytes[16..20].copy_from_slice(&id.to_be_bytes());
        } else {
            trailer.bytes[5..8].copy_from_slice(&id.to_be_bytes()[1..]);
        }
    }

    /// SR-36: a trailer whose packet id is too low says the block ends before
    /// the image does. The packets the image still needs are missing like any
    /// others, whatever the order the rest came in. (Reported with the fake
    /// camera on #255; no camera has been seen to send such a trailer.)
    #[test]
    fn a_trailer_id_too_low_does_not_complete_an_image_without_its_tail() {
        for extended_ids in [false, true] {
            for low_by in [1, 2, 4] {
                let block = BlockSpec {
                    extended_ids,
                    ..spec(3, 64, 32)
                };
                let mut datagrams = block_datagrams(&block, &image(2048, 51));
                assert_eq!(datagrams.len(), 6, "four data packets");
                renumber_trailer(&mut datagrams, 5 - low_by);
                datagrams.retain(|d| d.kind != PacketKind::Payload || d.packet_id <= 4 - low_by);
                for order in every_order(&datagrams) {
                    let case = format!(
                        "extended {extended_ids}, low by {low_by}, order {:?}",
                        order.iter().map(|d| d.kind).collect::<Vec<_>>()
                    );
                    let (mut asm, stats) = assembler();
                    let t0 = Instant::now();
                    assert!(feed(&mut asm, &order, t0).is_empty(), "{case}");
                    let out = poll(&mut asm, t0 + 100 * MS);
                    assert_eq!(
                        out[0].status,
                        FrameStatus::Incomplete {
                            missing_packets: low_by
                        },
                        "{case}"
                    );
                    assert!(out[0].expected_size >= Some(2048), "{case}");
                    assert_eq!(stats.snapshot().packets_missing, u64::from(low_by));
                }
            }
        }
    }

    /// Data the trailer's packet id puts out of range is used where the image
    /// needs it, so that the block completes whole in any order of arrival.
    #[test]
    fn an_image_packet_beyond_a_low_trailer_is_used_in_any_order() {
        for low_by in [1, 2] {
            let img = image(2048, 52);
            let mut datagrams = block_datagrams(&spec(3, 64, 32), &img);
            renumber_trailer(&mut datagrams, 5 - low_by);
            for order in every_order(&datagrams) {
                let case = format!(
                    "low by {low_by}, order {:?}",
                    order
                        .iter()
                        .map(|d| (d.kind, d.packet_id))
                        .collect::<Vec<_>>()
                );
                let (mut asm, stats) = assembler();
                let out = feed(&mut asm, &order, Instant::now());
                assert_eq!(out.len(), 1, "{case}");
                assert_eq!(out[0].status, FrameStatus::Complete, "{case}");
                assert!(out[0].payload.as_ref() == img.as_slice(), "{case}");
                let snap = stats.snapshot();
                assert_eq!(
                    snap.packets_ignored() + snap.packets_duplicate + snap.packets_size_mismatch,
                    0,
                    "{case}"
                );
            }
        }
    }

    /// A packet beyond both the trailer and the image stays out of range.
    #[test]
    fn a_packet_beyond_the_image_and_a_low_trailer_is_out_of_range() {
        let (mut asm, stats) = assembler();
        let mut datagrams = block_datagrams(&spec(3, 64, 32), &image(2048, 53));
        renumber_trailer(&mut datagrams, 4);
        let last = datagrams.remove(4);
        let mut beyond = datagrams[1].clone();
        beyond.bytes[7] = 5;
        datagrams.push(beyond);
        datagrams.push(last);
        let out = feed(&mut asm, &datagrams, Instant::now());
        assert_eq!(out[0].status, FrameStatus::Complete);
        assert_eq!(out[0].payload.len(), 2048);
        assert_eq!(stats.snapshot().packets_ignored_out_of_range, 1);
    }

    /// Resend asks for the tail a low trailer left out, once the packets the
    /// trailer counts are in and the gap is old enough. A repeat of the
    /// trailer, whose id is that of a missing packet, does not close the gap.
    #[test]
    fn the_tail_beyond_a_low_trailer_is_asked_for() {
        for extended_ids in [false, true] {
            let (mut asm, stats) = resend_assembler();
            let img = image(8 * 540, 54);
            let block = BlockSpec {
                extended_ids,
                ..spec(3, 540, 8)
            };
            let mut datagrams = block_datagrams(&block, &img);
            let count = datagrams.len() as u32 - 2;
            renumber_trailer(&mut datagrams, count - 1);
            let tail: Vec<Datagram> = datagrams
                .iter()
                .filter(|d| d.kind == PacketKind::Payload && d.packet_id >= count - 1)
                .cloned()
                .collect();
            datagrams.retain(|d| d.kind != PacketKind::Payload || d.packet_id < count - 1);
            let trailer = datagrams.last().expect("the trailer").clone();
            let t0 = Instant::now();
            assert!(feed(&mut asm, &datagrams, t0).is_empty());
            assert!(due(&mut asm, t0 + MS).is_empty(), "younger than the delay");
            assert!(feed(&mut asm, &[trailer], t0 + MS).is_empty());
            assert_eq!(
                due(&mut asm, t0 + 2 * MS),
                vec![ResendRequest {
                    block_id: 3,
                    first: count - 1,
                    last: count,
                    extended_ids
                }]
            );
            let out = feed(&mut asm, &tail, t0 + 3 * MS);
            assert_eq!(out[0].status, FrameStatus::Complete);
            assert_eq!(out[0].payload.as_ref(), img.as_slice());
            let snap = stats.snapshot();
            assert_eq!((snap.resend_requested, snap.resend_recovered), (2, 2));
        }
    }

    /// The tail counts against the same budget, and the block still closes.
    #[test]
    fn a_tail_beyond_the_resend_budget_is_not_asked_for() {
        let (mut asm, stats) = resend_assembler();
        let mut datagrams = block_datagrams(&spec(3, 64, 32), &image(2048, 55));
        renumber_trailer(&mut datagrams, 1);
        datagrams.retain(|d| d.kind != PacketKind::Payload);
        let t0 = Instant::now();
        assert!(feed(&mut asm, &datagrams, t0).is_empty());
        assert!(due(&mut asm, t0 + 2 * MS).is_empty(), "4 packets of 6");
        assert_eq!(stats.snapshot().resend_budget_spent, 1);
        let out = poll(&mut asm, t0 + 100 * MS);
        assert_eq!(
            out[0].status,
            FrameStatus::Incomplete { missing_packets: 4 }
        );
    }

    /// Feed `block` carrying `data`, with `PayloadSize` `payload_size`, in
    /// order, with the trailer early, and with the leader last; it must
    /// complete with exactly `data` each time.
    fn completes_as_sent(
        case: &str,
        block: &BlockSpec,
        data: &[u8],
        payload_size: Option<usize>,
        edit: impl Fn(&mut Vec<Datagram>),
    ) {
        let mut in_order = block_datagrams(block, data);
        edit(&mut in_order);
        let packet_size = block.packet_size;
        let mut early_trailer = in_order.clone();
        let trailer = early_trailer.pop().expect("the trailer");
        early_trailer.insert(1, trailer);
        let mut leader_last = in_order.clone();
        leader_last.rotate_left(1);
        for order in [in_order, early_trailer, leader_last] {
            let stats = StreamStatsAccumulator::new();
            let mut config = AssemblyConfig::new(packet_size);
            config.payload_size = payload_size;
            let mut asm = Assembler::new(config, stats.clone());
            let out = feed(&mut asm, &order, Instant::now());
            assert_eq!(out.len(), 1, "{case}");
            assert_eq!(out[0].status, FrameStatus::Complete, "{case}");
            assert!(out[0].payload.as_ref() == data, "{case}");
            assert_eq!(stats.snapshot().packets_ignored(), 0, "{case}");
        }
    }

    /// The lenient side of SR-36: blocks that carry less than the leader's
    /// geometry, or whose size it does not give, complete as sent. The data
    /// ends with a full packet, so nothing but the rule named lets them.
    #[test]
    fn a_block_whose_size_the_geometry_does_not_give_completes_as_sent() {
        const EVT30: u32 = 0x8110_0E30;
        let stride = payload_stride(PACKET_SIZE, GVSP_HEADER_SIZE);
        let data = image(2 * stride, 56);
        let none = |_: &mut Vec<Datagram>| {};
        // Four lines of `stride` Mono8 pixels in the leader, two sent.
        let half = spec(3, stride as u32, 4);
        let with = |edit: &dyn Fn(&mut BlockSpec)| {
            let mut s = half.clone();
            edit(&mut s);
            s
        };

        let s = with(&|s| s.size_y = 2);
        completes_as_sent("a variable-height frame", &s, &data, None, none);
        let s = with(&|s| s.size_y = 0);
        completes_as_sent("Size Y 0", &s, &data, None, none);
        completes_as_sent("a trailer without Size Y", &half, &data, None, |d| {
            let trailer = d.last_mut().expect("the trailer");
            trailer.bytes.truncate(GVSP_HEADER_SIZE + 4);
        });
        let s = with(&|s| s.size_y = 5);
        completes_as_sent("Size Y above the leader's", &s, &data, None, none);
        let s = with(&|s| (s.width, s.height, s.size_y, s.pixel_format) = (1, 64_000, 2160, EVT30));
        completes_as_sent("event data", &s, &data, None, none);
        let s = with(&|s| s.pixel_format = 0x8108_0001);
        completes_as_sent("a vendor format", &s, &data, None, none);
        let s = with(&|s| s.pixel_format = 0x0108_FFFF);
        completes_as_sent("an unknown format", &s, &data, None, none);
        let s = with(&|s| s.payload_type = 0x4001);
        completes_as_sent("an image with chunks", &s, &data, None, none);
        let s = with(&|s| s.payload_type = 0x0005);
        completes_as_sent("GigE Vision 1.x chunks", &s, &data, None, none);
        completes_as_sent(
            "a smaller PayloadSize",
            &half,
            &data,
            Some(2 * stride),
            none,
        );
    }

    /// An image larger than `PayloadSize`, or than the buffer may grow to, is
    /// not asked for; no geometry a leader can claim overflows.
    #[test]
    fn an_image_above_the_buffer_limit_is_not_sized() {
        let sized = |width, lines, pixel_format, payload_size| {
            let leader = LeaderInfo {
                timestamp: Some(0),
                pixel_format,
                width,
                height: lines,
                padding_x: 0,
            };
            let mut config = AssemblyConfig::new(PACKET_SIZE);
            config.payload_size = payload_size;
            image_packets(&leader, lines, 540, &config)
        };
        let cap = (ESTIMATE_CAP as u32).div_ceil(540);
        assert_eq!(sized(1 << 14, 1 << 14, MONO8, None), Some(cap));
        assert_eq!(sized(1 << 14, (1 << 14) + 1, MONO8, None), None);
        assert_eq!(sized(540, 4, MONO8, Some(2160)), Some(4));
        assert_eq!(sized(540, 4, MONO8, Some(2159)), None);
        const ABC32F: u32 = 0x0260_00C0;
        assert_eq!(sized(u32::MAX, u32::MAX, ABC32F, None), None);
        assert_eq!(sized(u32::MAX, u32::MAX, ABC32F, Some(usize::MAX)), None);
    }

    /// A short packet ends the data, so nothing after it can be missing: a
    /// block that says plain image and carries less (compressed, say, or the
    /// lines of a frame that ended early under an unchanged Size Y) completes
    /// as sent. The first is the size a LUCID TRT009S-E sent.
    #[test]
    fn a_short_last_packet_ends_the_block_whatever_the_geometry_says() {
        let mut evt = spec(1, 1, 64_000);
        (evt.extended_ids, evt.size_y, evt.pixel_format) = (true, 824, 0x8110_0E30);
        completes_as_sent("the LUCID block", &evt, &image(824, 57), None, |_| {});
        completes_as_sent("less", &spec(3, 64, 32), &image(1300, 58), None, |_| {});
        completes_as_sent(
            "the last packet cut",
            &spec(3, 64, 32),
            &image(2000, 59),
            None,
            |_| {},
        );
    }

    /// Only the pixels are asked for: declared padding a camera leaves out,
    /// after the last line or anywhere, does not cost the frame, nor does a
    /// packing group the image ends inside. The Manta G-125B sends
    /// ⌈pixels × 12 / 8⌉ bytes at 1291 × 963 in `Mono12Packed` (PX-05).
    #[test]
    fn padding_and_unfinished_packing_groups_are_not_asked_for() {
        const MONO10P: u32 = 0x010A_0046;
        let stride = payload_stride(PACKET_SIZE, GVSP_HEADER_SIZE);
        let mut padded = spec(3, stride as u32, 4);
        padded.padding_x = stride as u16;
        completes_as_sent(
            "no padding sent",
            &padded,
            &image(4 * stride, 60),
            None,
            |d| {
                // Padding Y, the leader's last field.
                let leader = &mut d[0].bytes;
                let at = leader.len() - 2;
                leader[at..].copy_from_slice(&(stride as u16).to_be_bytes());
            },
        );
        let after_the_last = 4 * stride + 3 * stride;
        completes_as_sent(
            "the last line without padding",
            &padded,
            &image(after_the_last, 61),
            None,
            |_| {},
        );
        // An odd pixel count whose ⌈bits / 8⌉ fills two packets exactly:
        // completing the packing group would ask for a third.
        for (format, width, completed) in [(MONO12_PACKED, 721, 1083), (MONO10P, 865, 1085)] {
            let s = BlockSpec::image(3, width, 1, format, 577);
            let size = image_size(format, width, 1);
            assert_eq!(size, 2 * s.payload_stride());
            let group = PixelFormat::from_code(format).image_bytes(width, 1);
            assert_eq!(group, Some(completed));
            completes_as_sent("an odd width", &s, &image(size, 62), None, |_| {});
        }
        let manta = BlockSpec::image(1, 1291, 963, MONO12_PACKED, PACKET_SIZE);
        let data = image(1_864_850, 63);
        completes_as_sent("the Manta", &manta, &data, Some(1_864_850), |_| {});
    }

    /// The empty packet after an image that ends with a full one is accepted
    /// wherever it arrives, the leader's place included: before the leader it
    /// cannot be told from one that leaves data out, so it waits.
    #[test]
    fn an_empty_data_packet_at_the_end_is_accepted_in_any_order() {
        let stride = payload_stride(PACKET_SIZE, GVSP_HEADER_SIZE);
        let img = image(3 * stride, 47);
        let mut datagrams = block_datagrams(&spec(3, stride as u32, 3), &img);
        renumber_trailer(&mut datagrams, 5);
        datagrams.insert(4, emptied(&datagrams[3], 4));
        for payload_size in [None, Some(3 * stride), Some(4 * stride), Some(1 << 20)] {
            for order in every_order(&datagrams) {
                let case = format!(
                    "PayloadSize {payload_size:?}, order {:?}",
                    order.iter().map(|d| d.packet_id).collect::<Vec<_>>()
                );
                let (mut asm, stats) = resend_assembler();
                let mut config = asm.config();
                config.payload_size = payload_size;
                asm.set_config(config);
                let t0 = Instant::now();
                let out = feed(&mut asm, &order, t0);
                assert_eq!(out.len(), 1, "{case}");
                assert_eq!(out[0].status, FrameStatus::Complete, "{case}");
                assert!(out[0].payload.as_ref() == img.as_slice(), "{case}");
                let snap = stats.snapshot();
                assert_eq!(snap.packets_ignored() + snap.packets_duplicate, 0, "{case}");
            }
        }
    }

    /// An empty packet that leaves data out is ignored and counted once, also
    /// when it came before the leader, and when the leader never comes. The
    /// one here lies where a stale `PayloadSize` says the data ends.
    #[test]
    fn an_empty_data_packet_before_the_leader_is_counted_once() {
        let stride = payload_stride(PACKET_SIZE, GVSP_HEADER_SIZE);
        let img = image(2048, 48);
        let mut datagrams = block_datagrams(&spec(3, 64, 32), &img);
        datagrams.insert(1, emptied(&datagrams[1], 5));
        for lost_leader in [false, true] {
            let mut order = datagrams.clone();
            order.rotate_left(1);
            if lost_leader {
                order.pop();
            }
            let (mut asm, stats) = assembler();
            let mut config = asm.config();
            config.payload_size = Some(4 * stride);
            asm.set_config(config);
            let t0 = Instant::now();
            let mut out = feed(&mut asm, &order, t0);
            out.extend(poll(&mut asm, t0 + 100 * MS));
            let expected = if lost_leader {
                FrameStatus::Incomplete { missing_packets: 1 }
            } else {
                FrameStatus::Complete
            };
            assert_eq!(out[0].status, expected);
            assert_eq!(out[0].payload.as_ref(), img.as_slice());
            let snap = stats.snapshot();
            assert_eq!(
                (snap.packets_ignored_malformed, snap.packets_size_mismatch),
                (1, 0)
            );
        }
    }

    /// `data` as `block` sends it, then an empty data packet that the trailer
    /// counts.
    fn with_empty_end(block: &BlockSpec, data: &[u8]) -> Vec<Datagram> {
        let mut datagrams = block_datagrams(block, data);
        let end = datagrams.len() - 1;
        datagrams.insert(end, emptied(&datagrams[1], end as u32));
        renumber_trailer(&mut datagrams, end as u32 + 1);
        datagrams
    }

    fn for_block(
        block: &BlockSpec,
        payload_size: Option<usize>,
        resend: bool,
    ) -> (Assembler, StreamStatsAccumulator) {
        let stats = StreamStatsAccumulator::new();
        let mut config = AssemblyConfig::new(block.packet_size);
        config.payload_size = payload_size;
        config.resend.enabled = resend;
        (Assembler::new(config, stats.clone()), stats)
    }

    fn asks_for(block: &BlockSpec, id: u32) -> Vec<ResendRequest> {
        vec![ResendRequest {
            block_id: block.block_id,
            first: id,
            last: id,
            extended_ids: block.extended_ids,
        }]
    }

    fn ids(order: &[Datagram]) -> Vec<u32> {
        order.iter().map(|d| d.packet_id).collect()
    }

    /// SR-35: an empty data packet is judged by the lines the trailer says the
    /// block delivered, not by the leader's height. Two lines of four fill two
    /// packets, so the empty third leaves nothing out: there is nothing to ask
    /// for, in any order of arrival (Codex review of #268).
    #[test]
    fn an_empty_packet_after_a_frame_of_fewer_lines_is_accepted_in_any_order() {
        for (extended_ids, stride) in [(false, 540), (true, 528)] {
            let mut block = spec(3, stride, 4);
            (block.extended_ids, block.size_y) = (extended_ids, 2);
            let data = image(2 * stride as usize, 70);
            let datagrams = with_empty_end(&block, &data);
            assert_eq!(ids(&datagrams), [0, 1, 2, 3, 4]);
            for (payload_size, resend) in [
                (None, false),
                (None, true),
                (Some(4 * stride as usize), false),
                (Some(4 * stride as usize), true),
            ] {
                for order in every_order(&datagrams) {
                    let case = format!(
                        "extended {extended_ids}, PayloadSize {payload_size:?}, resend {resend}, \
                         order {:?}",
                        ids(&order)
                    );
                    let (mut asm, stats) = for_block(&block, payload_size, resend);
                    let out = feed(&mut asm, &order, Instant::now());
                    assert_eq!(out.len(), 1, "{case}");
                    assert_eq!(out[0].status, FrameStatus::Complete, "{case}");
                    assert!(out[0].payload.as_ref() == data, "{case}");
                    assert_eq!(stats.snapshot().packets_ignored(), 0, "{case}");
                }
            }
        }
    }

    /// Blocks whose size nothing gives, each of 1080 bytes in two full packets.
    fn blocks_of_unknown_size() -> Vec<(&'static str, BlockSpec, Option<usize>)> {
        let with = |edit: &dyn Fn(&mut BlockSpec)| {
            let mut s = spec(3, 540, 4);
            edit(&mut s);
            s
        };
        let evt30 = 0x8110_0E30;
        vec![
            (
                "event data",
                with(&|s| {
                    (s.width, s.height, s.size_y, s.pixel_format) = (1, 64_000, 1080, evt30);
                }),
                Some(64_000),
            ),
            (
                "an image with chunks",
                with(&|s| s.payload_type = 0x4001),
                Some(4 * 540),
            ),
            (
                "GigE Vision 1.x chunks",
                with(&|s| s.payload_type = 0x0005),
                None,
            ),
            (
                "a vendor format",
                with(&|s| s.pixel_format = 0x8108_0001),
                None,
            ),
            (
                "an image above PayloadSize",
                with(&|_| {}),
                Some(2 * 540 + 1),
            ),
        ]
    }

    /// Blocks with chunks whose two full packets hold all of `PayloadSize`, 1080
    /// bytes: a line of 540 pixels, and as many bytes of chunks.
    fn blocks_that_fill_payload_size() -> Vec<(&'static str, BlockSpec, Option<usize>)> {
        [
            ("an image with chunks", 0x4001),
            ("GigE Vision 1.x chunks", 0x0005),
            ("chunk data", 0x0004),
        ]
        .into_iter()
        .map(|(name, payload_type)| {
            let mut s = spec(3, 540, 1);
            s.payload_type = payload_type;
            (name, s, Some(1080))
        })
        .collect()
    }

    /// Blocks of 1080 bytes whose size shows that an empty third packet leaves
    /// nothing out.
    fn blocks_that_end_empty() -> Vec<(&'static str, BlockSpec, Option<usize>)> {
        let mut fewer_lines = spec(3, 540, 4);
        fewer_lines.size_y = 2;
        let mut blocks = blocks_that_fill_payload_size();
        blocks.push(("fewer lines", fewer_lines, None));
        blocks
    }

    /// Where the data already fills `PayloadSize`, an empty packet after it
    /// leaves nothing out: there is nothing to ask for, in any order of arrival.
    #[test]
    fn an_empty_packet_after_all_of_payload_size_is_accepted_in_any_order() {
        let data = image(1080, 82);
        for (name, block, payload_size) in blocks_that_fill_payload_size() {
            for resend in [false, true] {
                for order in every_order(&with_empty_end(&block, &data)) {
                    let case = format!("{name}, resend {resend}, order {:?}", ids(&order));
                    let (mut asm, stats) = for_block(&block, payload_size, resend);
                    let out = feed(&mut asm, &order, Instant::now());
                    assert_eq!(out.len(), 1, "{case}");
                    assert_eq!(out[0].status, FrameStatus::Complete, "{case}");
                    assert!(out[0].payload.as_ref() == data, "{case}");
                    assert_eq!(stats.snapshot().packets_ignored(), 0, "{case}");
                }
            }
        }
    }

    /// A `PayloadSize` below the leader's own image is stale, and says nothing
    /// about where the data ends.
    #[test]
    fn a_stale_payload_size_does_not_make_an_empty_packet_the_end() {
        let data = image(1080, 83);
        for (name, mut block, payload_size) in blocks_that_fill_payload_size() {
            if block.payload_type == 0x0004 {
                continue; // Its leader has no geometry to compare with.
            }
            (block.height, block.size_y) = (4, 4);
            let (mut asm, _) = for_block(&block, payload_size, false);
            let t0 = Instant::now();
            assert!(feed(&mut asm, &with_empty_end(&block, &data), t0).is_empty());
            let out = poll(&mut asm, t0 + 100 * MS);
            let missing = FrameStatus::Incomplete { missing_packets: 1 };
            assert_eq!(out[0].status, missing, "{name}");
        }
    }

    /// Where nothing shows that an empty packet at the end leaves nothing out,
    /// it is a missing one: a Blackfly S sends it in place of data (#255).
    #[test]
    fn an_empty_packet_after_a_block_of_unknown_size_is_missing_in_any_order() {
        let data = image(1080, 71);
        for (name, block, payload_size) in blocks_of_unknown_size() {
            for order in every_order(&with_empty_end(&block, &data)) {
                let case = format!("{name}, order {:?}", ids(&order));
                let (mut asm, stats) = for_block(&block, payload_size, false);
                let t0 = Instant::now();
                assert!(feed(&mut asm, &order, t0).is_empty(), "{case}");
                let out = poll(&mut asm, t0 + 100 * MS);
                let missing = FrameStatus::Incomplete { missing_packets: 1 };
                assert_eq!(out[0].status, missing, "{case}");
                assert!(out[0].payload.as_ref() == data, "{case}");
                let snap = stats.snapshot();
                assert_eq!(snap.packets_ignored_malformed, 1, "{case}");
                assert_eq!(snap.packets_ignored(), 1, "{case}");
                assert_eq!(snap.packets_missing, 1, "{case}");
            }
        }
    }

    /// With resend on, the packet is asked for, and only its data completes the
    /// block: not the same packet empty again, and not silence.
    #[test]
    fn an_empty_packet_after_a_block_of_unknown_size_is_asked_for() {
        let data = image(1080, 72);
        let whole = image(1080 + 100, 72);
        for (name, block, payload_size) in blocks_of_unknown_size() {
            let datagrams = with_empty_end(&block, &data);
            let sent = block_datagrams(&block, &whole)[3].clone();
            assert_eq!((sent.kind, sent.packet_id), (PacketKind::Payload, 3));
            let answers = [
                ("the data", Some(sent)),
                ("empty again", Some(datagrams[3].clone())),
                ("silence", None),
            ];
            for order in every_order(&datagrams) {
                for (what, answer) in &answers {
                    let case = format!("{name}, {what}, order {:?}", ids(&order));
                    let (mut asm, stats) = for_block(&block, payload_size, true);
                    let t0 = Instant::now();
                    assert!(feed(&mut asm, &order, t0).is_empty(), "{case}");
                    let asked = due(&mut asm, t0 + 2 * MS);
                    assert_eq!(asked, asks_for(&block, 3), "{case}");
                    let mut out = feed(&mut asm, answer.as_slice(), t0 + 3 * MS);
                    if *what == "the data" {
                        assert_eq!(out[0].status, FrameStatus::Complete, "{case}");
                        assert!(out[0].payload.as_ref() == whole, "{case}");
                        assert_eq!(stats.snapshot().resend_recovered, 1, "{case}");
                    } else {
                        assert!(out.is_empty(), "{case}");
                        out = idle(&mut asm, t0, 4..=103);
                        let missing = FrameStatus::Incomplete { missing_packets: 1 };
                        assert_eq!(out[0].status, missing, "{case}");
                        assert_eq!(stats.snapshot().resend_recovered, 0, "{case}");
                    }
                }
            }
        }
    }

    /// The bare header with which a camera refuses to resend packet `id`.
    fn refusal(status: u16, block_id: u16, id: u8) -> Datagram {
        let [s1, s0] = status.to_be_bytes();
        let [b1, b0] = block_id.to_be_bytes();
        Datagram {
            block_id: u64::from(block_id),
            packet_id: u32::from(id),
            kind: PacketKind::Payload,
            bytes: vec![s1, s0, b1, b0, 0x03, 0, 0, id],
        }
    }

    /// A camera that refuses to send the packet again has not shown that it was
    /// meant to be empty: the block is still incomplete.
    #[test]
    fn a_refusal_does_not_complete_a_block_that_ends_with_an_empty_packet() {
        let data = image(1080, 76);
        for (name, block, payload_size) in blocks_of_unknown_size() {
            for status in [0x800C, 0x8012, 0x8011] {
                let case = format!("{name}, {status:#06x}");
                let (mut asm, stats) = for_block(&block, payload_size, true);
                let t0 = Instant::now();
                assert!(feed(&mut asm, &with_empty_end(&block, &data), t0).is_empty());
                assert_eq!(due(&mut asm, t0 + 2 * MS), asks_for(&block, 3), "{case}");
                let refused = [refusal(status, 3, 3)];
                assert!(feed(&mut asm, &refused, t0 + 3 * MS).is_empty(), "{case}");
                let out = poll(&mut asm, t0 + 103 * MS);
                let missing = FrameStatus::Incomplete { missing_packets: 1 };
                assert_eq!(out[0].status, missing, "{case}");
                assert_eq!(stats.snapshot().resend_unavailable, 1, "{case}");
            }
        }
    }

    /// Nor does running out of requests or of budget complete it.
    #[test]
    fn a_block_that_ends_with_an_empty_packet_outlasts_its_requests() {
        let data = image(1080, 79);
        // Five packets: a quarter is two requests, all of them is three.
        for (budget, asked_at) in [(0.0, vec![]), (0.25, vec![2, 22]), (1.0, vec![2, 22, 42])] {
            for (name, block, payload_size) in blocks_of_unknown_size() {
                let case = format!("{name}, budget {budget}");
                let (mut asm, _) = for_block(&block, payload_size, true);
                let mut config = asm.config();
                config.resend.budget = budget;
                asm.set_config(config);
                let t0 = Instant::now();
                assert!(feed(&mut asm, &with_empty_end(&block, &data), t0).is_empty());
                let mut asked = Vec::new();
                // As the receive thread does: poll, then ask.
                for ms in 0..100 {
                    assert!(poll(&mut asm, t0 + ms * MS).is_empty(), "{case}, {ms} ms");
                    if !due(&mut asm, t0 + ms * MS).is_empty() {
                        asked.push(ms);
                    }
                }
                assert_eq!(asked, asked_at, "{case}");
                let out = poll(&mut asm, t0 + 100 * MS);
                let missing = FrameStatus::Incomplete { missing_packets: 1 };
                assert_eq!(out[0].status, missing, "{case}");
            }
        }
    }

    /// What two BFS-PGE-31S4M cameras do, from the recording on #255: while a
    /// lost packet is sent again, the block's own next packet is skipped, and an
    /// empty one goes out in its place. Mostly that has the id of an earlier
    /// packet, sometimes the id of the skipped one or of the one after it, with
    /// chunks (`0x0005`) and without. The camera sends the skipped
    /// packet only if asked, so without it the block is never complete.
    #[test]
    fn a_packet_skipped_for_an_empty_one_is_asked_for() {
        const LOST: usize = 11;
        for payload_type in [0x0001, 0x4001, 0x0005] {
            let mut block = BlockSpec::image(3, 640, 480, 0x0110_0007, 9000);
            block.payload_type = payload_type;
            let img = image(614_400, 84);
            let datagrams = block_datagrams(&block, &img);
            assert_eq!(datagrams.len(), 71, "69 data packets");
            for skipped in [21, 69] {
                for empty_id in [skipped - 5, skipped, skipped + 1] {
                    for comes in [true, false] {
                        let case = format!(
                            "type {payload_type:#06x}, {skipped} skipped, {empty_id} empty, \
                             comes {comes}"
                        );
                        // 128 bytes of chunks are announced, so nothing says
                        // that the chunk block is short but `PayloadSize`.
                        let (mut asm, stats) = for_block(&block, Some(614_400 + 128), true);
                        let t0 = Instant::now();
                        let before = [&datagrams[..LOST], &datagrams[LOST + 1..19]].concat();
                        assert!(feed(&mut asm, &before, t0).is_empty(), "{case}");
                        assert_eq!(due(&mut asm, t0 + 2 * MS), asks_for(&block, LOST as u32));
                        let mut after = datagrams[19..].to_vec();
                        after[skipped - 19] = emptied(&datagrams[skipped], empty_id as u32);
                        after.insert(skipped - 18, datagrams[LOST].clone());
                        assert!(feed(&mut asm, &after, t0 + 2 * MS).is_empty(), "{case}");
                        let asked = due(&mut asm, t0 + 4 * MS);
                        assert_eq!(asked, asks_for(&block, skipped as u32), "{case}");
                        let (out, status) = if comes {
                            let sent = &datagrams[skipped..=skipped];
                            (feed(&mut asm, sent, t0 + 5 * MS), FrameStatus::Complete)
                        } else {
                            (
                                idle(&mut asm, t0, 5..=102),
                                FrameStatus::Incomplete { missing_packets: 1 },
                            )
                        };
                        assert_eq!(out[0].status, status, "{case}");
                        assert!(!comes || out[0].payload.as_ref() == img, "{case}");
                        assert_eq!(stats.snapshot().packets_ignored_malformed, 1, "{case}");
                    }
                }
            }
        }
    }

    /// Asks for a lost packet up to ten times, 40 ms apart: longer than the block
    /// timeout.
    fn patient_assembler(budget: f64) -> Assembler {
        let (mut asm, _) = resend_assembler();
        let mut config = asm.config();
        config.resend.max_requests = 10;
        config.resend.retry_interval = 40 * MS;
        config.resend.budget = budget;
        asm.set_config(config);
        asm
    }

    /// Lose packet 4 of a block. `answer` says after how many ms something comes
    /// back, and its status: 0 for the packet itself, else a refusal. Returns
    /// when the packet was asked for, when the block closed, and how.
    fn lose_a_packet(
        mut asm: Assembler,
        answer: Option<(u32, u16)>,
    ) -> (Vec<u32>, u32, FrameStatus) {
        let mut datagrams = block_datagrams(&spec(5, 64, 64), &image(4096, 82));
        let lost = datagrams.remove(4);
        let t0 = Instant::now();
        assert!(feed(&mut asm, &datagrams, t0).is_empty());
        let mut asked = Vec::new();
        // As the receive thread does: take what came, poll, then ask.
        let closed = (0..1000).find_map(|ms| {
            let at = t0 + ms * MS;
            let mut out = match answer {
                Some((when, 0)) if when == ms => feed(&mut asm, std::slice::from_ref(&lost), at),
                Some((when, status)) if when == ms => feed(&mut asm, &[refusal(status, 5, 4)], at),
                _ => Vec::new(),
            };
            out.append(&mut poll(&mut asm, at));
            if !due(&mut asm, at).is_empty() {
                asked.push(ms);
            }
            out.pop().map(|block| (ms, block.status))
        });
        let (ms, status) = closed.expect("the block never closed");
        (asked, ms, status)
    }

    /// A block stays open for as long as a packet of it is asked for, also when
    /// that takes longer than the block timeout.
    #[test]
    fn a_block_waits_for_the_last_request_of_a_packet() {
        let every: Vec<u32> = (0..10).map(|n| 2 + n * 40).collect();
        let missing = FrameStatus::Incomplete { missing_packets: 1 };
        // The answer to the last request completes the block.
        let came = lose_a_packet(patient_assembler(1.0), Some((370, 0)));
        assert_eq!(came, (every.clone(), 370, FrameStatus::Complete));
        // Without one, the block closes once that request has had its time.
        let lost = lose_a_packet(patient_assembler(1.0), None);
        assert_eq!(lost, (every, 402, missing));
        // Nothing is left to wait for after a refusal: the block timeout stands.
        let (asked, closed, status) = lose_a_packet(patient_assembler(1.0), Some((10, 0x800C)));
        assert_eq!((asked, status), (vec![2], missing));
        assert!(closed <= 110, "{closed} ms");
        // Nor once the budget is spent: a quarter of ten packets is three requests,
        // and it is seen a tick after the fourth was due.
        let spent = lose_a_packet(patient_assembler(0.25), None);
        assert_eq!(spent, (vec![2, 42, 82], 123, missing));
    }

    /// A block without every second of its 200 data packets, and a camera that answers two
    /// requests every millisecond, in the order they come, as an acA4024-8gm does. Its
    /// answer number `n` brings the packet if `answer(n)` is 0, else refuses it with that
    /// status, and `None` is lost. Returns how the block ends and when (ms), and the most
    /// requests that waited in the camera.
    fn answered_one_by_one(
        mut asm: Assembler,
        answer: impl Fn(u32) -> Option<u16>,
    ) -> (FrameStatus, u32, usize) {
        let stride = payload_stride(PACKET_SIZE, GVSP_HEADER_SIZE);
        let datagrams = block_datagrams(&spec(5, stride as u32, 200), &image(200 * stride, 85));
        let t0 = Instant::now();
        for datagram in datagrams.iter().filter(|d| d.packet_id % 2 == 0) {
            feed(&mut asm, std::slice::from_ref(datagram), t0);
        }
        feed(&mut asm, &datagrams[201..], t0);
        let (mut waiting, mut most) = (VecDeque::new(), 0);
        for n in 0..20_000 {
            let at = t0 + n * MS / 2;
            waiting.extend(due(&mut asm, at));
            most = most.max(waiting.len());
            let answered = waiting.pop_front().map(|request| request.first as usize);
            let mut out = match answered.zip(answer(n)) {
                Some((id, 0)) => feed(&mut asm, &datagrams[id..=id], at),
                Some((id, status)) => feed(&mut asm, &[refusal(status, 5, id as u8)], at),
                None => Vec::new(),
            };
            out.extend(poll(&mut asm, at));
            if let Some(block) = out.pop() {
                return (block.status, n / 2, most);
            }
        }
        panic!("the block never closes");
    }

    /// The camera never has more requests to answer than it takes, but always one as long
    /// as something is missing: it is done with all 100 after 50 ms. Whether it sends the
    /// packets, refuses them, or some answers are lost.
    #[test]
    fn a_camera_gets_no_more_requests_than_it_takes() {
        let (status, ms, most) = answered_one_by_one(patient_assembler(10.0), |_| Some(0));
        assert_eq!((status, most), (FrameStatus::Complete, MAX_UNANSWERED));
        assert!(ms <= 52, "{ms} ms");
        let (status, _, most) =
            answered_one_by_one(patient_assembler(10.0), |n| (n % 3 > 0).then_some(0));
        assert_eq!((status, most), (FrameStatus::Complete, MAX_UNANSWERED));
        // Refused, the block closes after the block timeout.
        let missing_packets = 100;
        let refused = FrameStatus::Incomplete { missing_packets };
        let (status, ms, most) = answered_one_by_one(patient_assembler(10.0), |_| Some(0x800C));
        assert_eq!((status, ms, most), (refused, 100, MAX_UNANSWERED));
    }

    /// Where no answer comes at all, requests that wait for their turn do not hold a block
    /// up: it closes when the time for all requests is over, as if none had waited. Only the
    /// last one that went out still gets its time, here half of that between two requests.
    #[test]
    fn a_block_does_not_wait_longer_for_requests_that_had_to_wait() {
        let missing_packets = 100;
        for (requests, every) in [(10, 40), (3, 100)] {
            let mut asm = patient_assembler(10.0);
            let mut config = asm.config();
            config.resend.max_requests = requests;
            config.resend.retry_interval = every * MS;
            asm.set_config(config);
            let (status, ms, most) = answered_one_by_one(asm, |_| None);
            assert_eq!(status, FrameStatus::Incomplete { missing_packets });
            let over = 2 + requests * every;
            assert!((over..=over + every / 2).contains(&ms), "{ms} ms");
            assert!(most <= MAX_UNANSWERED, "{most}");
        }
    }

    /// Nor does it close before its first request, however long that is put off.
    #[test]
    fn a_block_waits_for_a_first_request_later_than_the_block_timeout() {
        let mut asm = patient_assembler(1.0);
        let mut config = asm.config();
        (config.resend.delay, config.resend.max_requests) = (300 * MS, 1);
        asm.set_config(config);
        let (asked, closed, status) = lose_a_packet(asm, Some((303, 0)));
        assert_eq!(
            (asked, closed, status),
            (vec![300], 303, FrameStatus::Complete)
        );
    }

    /// An application that sets a block timeout wants its blocks by then.
    #[test]
    fn a_block_timeout_that_was_set_ends_the_requests() {
        for (timeout, asked) in [(20, vec![2]), (100, vec![2, 42, 82])] {
            let mut asm = patient_assembler(1.0);
            let mut config = asm.config();
            config.block_timeout = timeout * MS;
            config.block_timeout_set = true;
            asm.set_config(config);
            let missing = FrameStatus::Incomplete { missing_packets: 1 };
            assert_eq!(lose_a_packet(asm, None), (asked, timeout, missing));
        }
    }

    /// The thread may come round late every time. The last request still gets its
    /// time.
    #[test]
    fn a_block_waits_for_a_late_last_request() {
        // The last one goes out at 408 or 498 ms, and has 20 ms.
        for every in [45, 55] {
            let mut asm = patient_assembler(1.0);
            let mut datagrams = block_datagrams(&spec(5, 64, 64), &image(4096, 84));
            let lost = datagrams.remove(4);
            let t0 = Instant::now();
            assert!(feed(&mut asm, &datagrams, t0).is_empty());
            for request in 0..10 {
                let at = t0 + (3 + every * request) * MS;
                assert!(poll(&mut asm, at).is_empty(), "request {request}");
                assert_eq!(due(&mut asm, at).len(), 1, "request {request}");
            }
            let at = t0 + (3 + every * 9 + 19) * MS;
            assert!(poll(&mut asm, at).is_empty());
            let out = feed(&mut asm, &[lost], at);
            assert_eq!(out[0].status, FrameStatus::Complete);
        }
    }

    /// With resend turned off nothing is asked for any more, so there is nothing
    /// to wait for either.
    #[test]
    fn a_block_does_not_wait_once_resend_is_off() {
        let (mut asm, _) = resend_assembler();
        let mut datagrams = block_datagrams(&spec(5, 64, 64), &image(4096, 83));
        datagrams.remove(4);
        let t0 = Instant::now();
        assert!(feed(&mut asm, &datagrams, t0).is_empty());
        assert_eq!(due(&mut asm, t0 + 2 * MS).len(), 1);
        let mut config = asm.config();
        config.resend.enabled = false;
        asm.set_config(config);
        assert!(poll(&mut asm, t0 + 99 * MS).is_empty());
        assert_eq!(poll(&mut asm, t0 + 100 * MS).len(), 1);
    }

    /// Where an image has pixels, neither a refusal nor the end of the requests
    /// completes it: it waits out the block timeout like any other gap.
    #[test]
    fn an_empty_packet_an_image_needs_waits_for_the_block_timeout() {
        let img = image(2048, 80);
        for status in [None, Some(0x800C), Some(0x8011)] {
            for size_y in [32, 0, 33] {
                let mut block = spec(3, 64, 32);
                block.size_y = size_y;
                let mut datagrams = block_datagrams(&block, &img);
                datagrams[4] = emptied(&datagrams[4], 4);
                let (mut asm, _) = for_block(&block, None, true);
                let t0 = Instant::now();
                assert!(feed(&mut asm, &datagrams, t0).is_empty());
                assert_eq!(due(&mut asm, t0 + 2 * MS), asks_for(&block, 4));
                if let Some(status) = status {
                    assert!(feed(&mut asm, &[refusal(status, 3, 4)], t0 + 2 * MS).is_empty());
                }
                for ms in 3..100 {
                    assert!(poll(&mut asm, t0 + ms * MS).is_empty(), "{status:?} {ms}");
                    due(&mut asm, t0 + ms * MS);
                }
                let out = poll(&mut asm, t0 + 102 * MS);
                let missing = FrameStatus::Incomplete { missing_packets: 1 };
                assert_eq!(out[0].status, missing, "{status:?}, Size Y {size_y}");
            }
        }
    }

    /// Once the trailer is in, an empty packet beyond its count does not take
    /// the place of the one at the end.
    #[test]
    fn an_empty_packet_beyond_the_trailer_does_not_hide_the_one_at_the_end() {
        let data = image(1080, 81);
        for (name, block, payload_size) in blocks_that_end_empty() {
            let datagrams = with_empty_end(&block, &data);
            let [leader, one, two, empty, trailer] = datagrams.as_slice() else {
                panic!("five packets");
            };
            let beyond = emptied(empty, 9);
            for order in [
                [leader, one, empty, trailer, &beyond, two],
                [leader, one, trailer, &beyond, empty, two],
                [leader, one, &beyond, trailer, empty, two],
            ] {
                let order: Vec<Datagram> = order.into_iter().cloned().collect();
                let case = format!("{name}, order {:?}", ids(&order));
                let (mut asm, stats) = for_block(&block, payload_size, false);
                let out = feed(&mut asm, &order, Instant::now());
                assert_eq!(out.len(), 1, "{case}");
                assert_eq!(out[0].status, FrameStatus::Complete, "{case}");
                assert!(out[0].payload.as_ref() == data, "{case}");
                assert_eq!(stats.snapshot().packets_ignored_malformed, 1, "{case}");
            }
        }
    }

    /// #255: an empty packet in the place of an image's last one is missing,
    /// whatever the trailer's Size Y: at 0, or above the leader's, the leader's
    /// height stands. Resend keeps asking, also when the answer is empty too.
    #[test]
    fn an_empty_packet_where_an_image_has_pixels_is_missing_in_any_order() {
        const MONO16: u32 = 0x0110_0007;
        for (size_y, resend) in [
            (3, false),
            (3, true),
            (0, false),
            (0, true),
            (4, false),
            (4, true),
        ] {
            let mut block = BlockSpec::image(3, 200, 3, MONO16, PACKET_SIZE);
            block.size_y = size_y;
            let img = image(1200, 73);
            let mut datagrams = block_datagrams(&block, &img);
            let whole = datagrams[3].clone();
            datagrams[3] = emptied(&whole, 3);
            for order in every_order(&datagrams) {
                let case = format!("Size Y {size_y}, resend {resend}, order {:?}", ids(&order));
                let (mut asm, stats) = for_block(&block, Some(1200), resend);
                let t0 = Instant::now();
                assert!(feed(&mut asm, &order, t0).is_empty(), "{case}");
                if resend {
                    assert_eq!(due(&mut asm, t0 + 2 * MS), asks_for(&block, 3), "{case}");
                    assert!(feed(&mut asm, &datagrams[3..4], t0 + 3 * MS).is_empty());
                    assert_eq!(due(&mut asm, t0 + 22 * MS), asks_for(&block, 3), "{case}");
                    let out = feed(&mut asm, std::slice::from_ref(&whole), t0 + 23 * MS);
                    assert_eq!(out[0].status, FrameStatus::Complete, "{case}");
                    assert!(out[0].payload.as_ref() == img, "{case}");
                    assert_eq!(stats.snapshot().packets_ignored_malformed, 2, "{case}");
                } else {
                    let out = poll(&mut asm, t0 + 100 * MS);
                    let status = FrameStatus::Incomplete { missing_packets: 1 };
                    assert_eq!(out[0].status, status, "{case}");
                    assert_eq!(stats.snapshot().packets_ignored_malformed, 1, "{case}");
                }
            }
        }
    }

    /// The two frames of #255 at their own sizes: the fake camera's 640 × 480
    /// `Mono8`, and the `Mono16` one a FLIR Blackfly S user received as complete
    /// with its 68 full packets, 609 552 of 614 400 bytes.
    #[test]
    fn the_frames_of_issue_255_are_not_complete() {
        for (format, packet_size, last) in [(MONO8, 1500, 210), (0x0110_0007, 9000, 69)] {
            for resend in [false, true] {
                let block = BlockSpec::image(2, 640, 480, format, packet_size);
                let img = image(image_size(format, 640, 480), 74);
                let mut datagrams = block_datagrams(&block, &img);
                let whole = datagrams[last].clone();
                assert_eq!(datagrams.len(), last + 2);
                datagrams[last] = emptied(&whole, last as u32);
                let (mut asm, _) = for_block(&block, Some(img.len()), resend);
                let t0 = Instant::now();
                assert!(feed(&mut asm, &datagrams, t0).is_empty());
                if resend {
                    let asked = due(&mut asm, t0 + 2 * MS);
                    assert_eq!(asked, asks_for(&block, last as u32));
                    let out = feed(&mut asm, &[whole], t0 + 3 * MS);
                    assert_eq!(out[0].status, FrameStatus::Complete);
                    assert!(out[0].payload.as_ref() == img);
                } else {
                    let out = poll(&mut asm, t0 + 100 * MS);
                    let status = FrameStatus::Incomplete { missing_packets: 1 };
                    assert_eq!(out[0].status, status);
                }
            }
        }
    }

    /// The empty packet at the end hides no other loss, and is not one itself.
    #[test]
    fn a_packet_lost_before_an_empty_end_is_the_only_one_missing() {
        let data = image(1080, 75);
        for (name, block, payload_size) in blocks_that_end_empty() {
            let mut datagrams = with_empty_end(&block, &data);
            datagrams.remove(1);
            for order in every_order(&datagrams) {
                let case = format!("{name}, order {:?}", ids(&order));
                let (mut asm, stats) = for_block(&block, payload_size, false);
                let t0 = Instant::now();
                assert!(feed(&mut asm, &order, t0).is_empty(), "{case}");
                let out = poll(&mut asm, t0 + 100 * MS);
                let status = FrameStatus::Incomplete { missing_packets: 1 };
                assert_eq!(out[0].status, status, "{case}");
                assert_eq!(out[0].expected_size, Some(1080), "{case}");
                assert_eq!(stats.snapshot().packets_missing, 1, "{case}");
            }
        }
    }

    /// A lost data packet is asked for once its gap is old enough, and
    /// counts as recovered when it comes.
    #[test]
    fn a_lost_packet_is_asked_for_and_counted_when_it_comes() {
        let (mut asm, stats) = resend_assembler();
        let datagrams = block_datagrams(&spec(5, 64, 32), &image(2048, 30));
        let t0 = Instant::now();
        let lost = datagrams[2].clone();
        let rest: Vec<Datagram> = datagrams
            .iter()
            .filter(|d| d.packet_id != 2)
            .cloned()
            .collect();
        assert!(feed(&mut asm, &rest, t0).is_empty());
        assert!(due(&mut asm, t0 + MS).is_empty(), "younger than the delay");
        assert_eq!(
            due(&mut asm, t0 + 2 * MS),
            vec![ResendRequest {
                block_id: 5,
                first: 2,
                last: 2,
                extended_ids: false
            }]
        );
        let out = feed(&mut asm, &[lost], t0 + 3 * MS);
        assert_eq!(out[0].status, FrameStatus::Complete);
        let snap = stats.snapshot();
        assert_eq!((snap.resend_requested, snap.resend_recovered), (1, 1));
    }

    /// An empty data packet leaves its gap open: resend asks for the packet,
    /// and the block completes whole when it comes.
    #[test]
    fn an_empty_data_packet_is_asked_for_again() {
        let (mut asm, stats) = resend_assembler();
        let img = image(2048, 42);
        let mut datagrams = block_datagrams(&spec(3, 64, 32), &img);
        let last = datagrams.len() - 2;
        let whole = datagrams[last].clone();
        datagrams[last].bytes.truncate(GVSP_HEADER_SIZE);
        let t0 = Instant::now();
        assert!(feed(&mut asm, &datagrams, t0).is_empty());
        assert_eq!(
            due(&mut asm, t0 + 2 * MS),
            vec![ResendRequest {
                block_id: 3,
                first: whole.packet_id,
                last: whole.packet_id,
                extended_ids: false
            }]
        );
        let out = feed(&mut asm, &[whole], t0 + 3 * MS);
        assert_eq!(out[0].status, FrameStatus::Complete);
        assert_eq!(out[0].payload.as_ref(), img.as_slice());
        let snap = stats.snapshot();
        assert_eq!((snap.resend_requested, snap.resend_recovered), (1, 1));
    }

    /// An empty data packet in the middle of a block is asked for again too.
    /// Taken for an arrival, it was refused as a short packet once a higher
    /// one came, counted as a packet-size disagreement, and never asked for.
    #[test]
    fn an_empty_middle_data_packet_is_asked_for_again() {
        let (mut asm, stats) = resend_assembler();
        let img = image(2048, 43);
        let mut datagrams = block_datagrams(&spec(3, 64, 32), &img);
        let whole = datagrams[2].clone();
        assert_eq!(whole.packet_id, 2);
        datagrams[2].bytes.truncate(GVSP_HEADER_SIZE);
        let t0 = Instant::now();
        assert!(feed(&mut asm, &datagrams, t0).is_empty());
        assert_eq!(
            due(&mut asm, t0 + 2 * MS),
            vec![ResendRequest {
                block_id: 3,
                first: 2,
                last: 2,
                extended_ids: false
            }]
        );
        let out = feed(&mut asm, &[whole], t0 + 3 * MS);
        assert_eq!(out[0].status, FrameStatus::Complete);
        assert_eq!(out[0].payload.as_ref(), img.as_slice());
        let snap = stats.snapshot();
        assert_eq!(
            (snap.packets_ignored_malformed, snap.packets_size_mismatch),
            (1, 0)
        );
    }

    /// Block `id`, of 40 packets, without its last `lost` ones (the trailer is
    /// one), and those packets. Ten may be asked for.
    fn without_end(id: u64, lost: usize) -> (Vec<Datagram>, Vec<Datagram>) {
        let mut sent = block_datagrams(&spec(id, 64, 320), &image(20_480, id as u32));
        let end = sent.split_off(sent.len() - lost);
        (sent, end)
    }

    /// The leader of block `id`, which shows that the block before was sent.
    fn next_leader(id: u64) -> Vec<Datagram> {
        block_datagrams(&spec(id, 64, 32), &image(2048, 6))[..1].to_vec()
    }

    /// The ranges asked for from `at` to 6 ms later: long enough for a gap to
    /// age, too short for a retry.
    fn asked_from(asm: &mut Assembler, at: Instant) -> Vec<(u64, u32, u32)> {
        [0, 3, 6]
            .into_iter()
            .flat_map(|ms| due(asm, at + ms * MS))
            .map(|r| (r.block_id, r.first, r.last))
            .collect()
    }

    /// Nothing in a block says that its end is missing; the next block's
    /// leader does. The lost packets, the trailer among them, go out as one
    /// request once that block is 2 ms old, and the block completes whole when
    /// they come.
    #[test]
    fn a_lost_end_is_asked_for_once_a_newer_block_starts() {
        for lost in [2, 3] {
            let (mut asm, stats) = resend_assembler();
            let (sent, end) = without_end(5, lost);
            let t0 = Instant::now();
            assert!(feed(&mut asm, &sent, t0).is_empty());
            assert!(due(&mut asm, t0 + 10 * MS).is_empty(), "nothing newer yet");
            assert!(feed(&mut asm, &next_leader(6), t0 + 10 * MS).is_empty());
            assert!(due(&mut asm, t0 + 11 * MS).is_empty(), "just starting");
            assert_eq!(
                due(&mut asm, t0 + 12 * MS),
                vec![ResendRequest {
                    block_id: 5,
                    first: end[0].packet_id,
                    last: end[lost - 1].packet_id,
                    extended_ids: false
                }]
            );
            let out = feed(&mut asm, &end, t0 + 15 * MS);
            assert_eq!((out[0].block_id, out[0].status), (5, FrameStatus::Complete));
            assert_eq!(out[0].payload.len(), 20_480);
            let snap = stats.snapshot();
            let lost = lost as u64;
            assert_eq!((snap.resend_requested, snap.resend_recovered), (lost, lost));
        }
    }

    /// The trailer follows the last data packet at once, so a block that has that
    /// one, short or not, does not wait for a newer block to miss its trailer.
    #[test]
    fn a_lost_trailer_is_asked_for_soon_after_the_last_data_packet() {
        for (width, height) in [(64, 320), (54, 400)] {
            let (mut asm, _) = resend_assembler();
            let bytes = image((width * height) as usize, 5);
            let sent = block_datagrams(&spec(5, width, height), &bytes);
            let (sent, trailer) = sent.split_at(sent.len() - 1);
            let id = trailer[0].packet_id;
            let t0 = Instant::now();
            assert!(feed(&mut asm, sent, t0).is_empty());
            assert!(due(&mut asm, t0 + MS).is_empty(), "it may be on its way");
            assert_eq!(asked_from(&mut asm, t0 + 2 * MS), vec![(5, id, id)]);
            let out = feed(&mut asm, trailer, t0 + 5 * MS);
            assert_eq!(out[0].status, FrameStatus::Complete);
            assert!(out[0].payload.as_ref() == bytes);
        }
    }

    /// A camera that is starting a block is left alone. A request for an older
    /// one, the first or a repeated one, waits until the new block is as old as
    /// a gap must be.
    #[test]
    fn a_request_for_an_older_block_waits_while_a_new_one_starts() {
        let (mut asm, _) = resend_assembler();
        let sent = block_datagrams(&spec(5, 64, 320), &image(20_480, 5));
        let t0 = Instant::now();
        feed(&mut asm, &[&sent[..3], &sent[4..]].concat(), t0);
        for (id, starts, waits, asks) in [(6, 10, 11, 12), (7, 31, 32, 33)] {
            let new = block_datagrams(&spec(id, 64, 32), &image(2048, 6));
            feed(&mut asm, &new[..1], t0 + starts * MS);
            feed(&mut asm, &new[1..2], t0 + waits * MS);
            assert!(
                due(&mut asm, t0 + waits * MS).is_empty(),
                "block {id} starts"
            );
            let asked = due(&mut asm, t0 + asks * MS);
            let ranges: Vec<_> = asked
                .iter()
                .map(|r| (r.block_id, r.first, r.last))
                .collect();
            assert_eq!(ranges, vec![(5, 3, 3)], "block {id} is under way");
        }
    }

    /// Blocks can follow each other faster than a gap ages, and then there is
    /// always a new one. A request waits for half the time between two of them,
    /// and goes out before its own block is closed to make room.
    #[test]
    fn a_packet_is_asked_for_while_blocks_follow_fast() {
        // Microseconds between two blocks. The gap is due after 2000, when the
        // newest block began at 1500, or at 1800.
        for apart in [1500, 900] {
            let (mut asm, _) = resend_assembler();
            let t0 = Instant::now();
            let mut asked = Vec::new();
            for n in 0..4 {
                let sent = block_datagrams(&spec(5 + n, 64, 320), &image(20_480, 5));
                let lost = if n == 0 { 3..4 } else { 0..0 };
                let starts = t0 + Duration::from_micros(n * apart);
                let trailer = sent.len() - 1;
                feed(&mut asm, &sent[..lost.start], starts);
                feed(&mut asm, &sent[lost.end..trailer], starts);
                for us in (n * apart..(n + 1) * apart).step_by(100) {
                    if us == (n + 1) * apart - 100 {
                        feed(&mut asm, &sent[trailer..], t0 + Duration::from_micros(us));
                    }
                    let requests = due(&mut asm, t0 + Duration::from_micros(us));
                    asked.extend(requests.iter().map(|r| (r.block_id, r.first, r.last, us)));
                }
            }
            assert_eq!(asked, vec![(5, 3, 3, 2300)], "blocks {apart} us apart");
        }
    }

    /// The receive thread only looks when a packet arrives, or after 5 ms without
    /// one. Where short blocks follow fast with a pause after each, it looks only
    /// while one comes in: the request goes out with the last packet of that.
    #[test]
    fn a_request_does_not_wait_for_a_time_when_nobody_looks() {
        let (mut asm, _) = resend_assembler();
        let t0 = Instant::now();
        let mut asked = Vec::new();
        let mut now = t0;
        for n in 0..3 {
            // Packet 3 of the first block is lost. One comes every 5 us.
            now = t0 + n * MS;
            for datagram in block_datagrams(&spec(5 + u64::from(n), 64, 320), &image(20_480, 5)) {
                now += Duration::from_micros(5);
                if (n, datagram.packet_id) != (0, 3) {
                    feed(&mut asm, &[datagram], now);
                    let requests = due(&mut asm, now);
                    asked.extend(requests.iter().map(|r| (r.block_id, r.first, r.last, now)));
                }
            }
        }
        assert_eq!(asked, vec![(5, 3, 3, now)]);
    }

    /// A request that waited for a new block to get going does not put off the
    /// next ones: with blocks 20.6 ms apart, the third would come after its
    /// block is closed to make room.
    #[test]
    fn a_request_that_waited_does_not_put_off_the_next() {
        let (mut asm, _) = resend_assembler();
        let us = Duration::from_micros;
        let t0 = Instant::now();
        let block = |id| block_datagrams(&spec(id, 64, 320), &image(20_480, 5));
        // Packet 12 of block 5 is missing from 18.9 ms on, and due at 20.9: block
        // 6 has then just begun.
        let sent = block(5);
        feed(&mut asm, &sent[..12], t0);
        let mut asked = Vec::new();
        for now in (0..61_800).step_by(100) {
            match now {
                18_900 => drop(feed(&mut asm, &sent[13..], t0 + us(now))),
                20_600 => drop(feed(&mut asm, &block(6)[..12], t0 + us(now))),
                24_600 => drop(feed(&mut asm, &block(6)[12..], t0 + us(now))),
                41_200 => drop(feed(&mut asm, &block(7), t0 + us(now))),
                _ => {}
            }
            asked.extend(due(&mut asm, t0 + us(now)).iter().map(|r| (r.first, now)));
        }
        assert_eq!(asked, vec![(12, 22_600), (12, 40_900), (12, 60_900)]);
    }

    /// The same for a missing end, which is due once a newer block shows that it is
    /// missing.
    #[test]
    fn a_request_for_an_end_that_waited_does_not_put_off_the_next() {
        let us = Duration::from_micros;
        // The last packet comes at 18.9 ms and block 6 starts at 20.6 or at 30.
        for (starts, asks) in [
            (20_600, [21_500, 40_900, 60_900]),
            (30_000, [32_000, 50_000, 70_000]),
        ] {
            let (mut asm, _) = resend_assembler();
            let (sent, end) = without_end(5, 2);
            let t0 = Instant::now();
            feed(&mut asm, &sent, t0 + us(18_900));
            let mut asked = Vec::new();
            for now in (18_900..80_000).step_by(100) {
                if now == starts {
                    feed(&mut asm, &next_leader(6), t0 + us(now));
                }
                asked.extend(due(&mut asm, t0 + us(now)).iter().map(|r| (r.first, now)));
            }
            assert_eq!(asked, asks.map(|at| (end[0].packet_id, at)), "at {starts}");
        }
    }

    /// `set_resend_delay` takes any duration.
    #[test]
    fn an_endless_resend_delay_asks_for_no_end() {
        for lost in [1, 2] {
            let (mut asm, _) = resend_assembler();
            let mut config = asm.config();
            config.resend.delay = Duration::MAX;
            asm.set_config(config);
            let (sent, _) = without_end(5, lost);
            let t0 = Instant::now();
            feed(&mut asm, &sent, t0);
            assert!(due(&mut asm, t0 + 60 * MS).is_empty());
            feed(&mut asm, &next_leader(6), t0 + 60 * MS);
            assert!(due(&mut asm, t0 + 70 * MS).is_empty());
            // Nor does a block without losses need it.
            feed(&mut asm, &ten_packets(7), t0 + 70 * MS);
            assert!(asm.ended);
        }
    }

    /// Blocks 5 to 7 of 40 data packets, sent one after the other without a pause, a
    /// packet every `pace` microseconds. The first `lost` packets of block 5 never come.
    /// Returns each request: when, and the block's id and packets it asks for.
    fn ask_while_streaming(lost: usize, pace: u64) -> Vec<(Duration, u64, u32, u32)> {
        let (mut asm, _) = resend_assembler();
        let mut config = asm.config();
        config.payload_size = Some(21_600);
        config.resend.retry_interval = 5 * MS;
        config.resend.max_requests = 10;
        asm.set_config(config);
        let block = |id| block_datagrams(&spec(id, 216, 100), &image(21_600, 7));
        let sent = [block(5), block(6), block(7)].concat();
        assert_eq!(sent.len(), 3 * 42);
        let t0 = Instant::now();
        let mut asked = Vec::new();
        for (n, datagram) in sent.iter().enumerate().skip(lost) {
            let at = t0 + n as u32 * Duration::from_micros(pace);
            feed(&mut asm, std::slice::from_ref(datagram), at);
            let requests = due(&mut asm, at);
            asked.extend(
                requests
                    .iter()
                    .map(|r| (at - t0, r.block_id, r.first, r.last)),
            );
        }
        asked
    }

    /// It is due 2 ms after the first data packet and every 5 ms from then on, but not in
    /// the second half of a block. Nor when the block is over 10 ms later, as an answer
    /// can take that long: then the camera may be past the block.
    #[test]
    fn a_leader_is_asked_for_only_early_in_its_own_block() {
        let us = Duration::from_micros;
        for (pace, at) in [
            (1000, vec![3000, 8000, 13_000, 18_000]),
            (500, vec![2500, 7500]),
            (400, vec![2400]),
            (250, vec![]),
        ] {
            let asked = ask_while_streaming(1, pace);
            let expected: Vec<_> = at.iter().map(|at| (us(*at), 5, 0, 0)).collect();
            assert_eq!(asked, expected, "a packet every {pace} us");
        }
    }

    /// Data packets lost with the leader are asked for together with it, and still when it
    /// no longer is.
    #[test]
    fn data_lost_with_a_leader_is_asked_for_without_it() {
        let asked = ask_while_streaming(4, 500);
        let asked: Vec<_> = asked.iter().map(|r| (r.1, r.2, r.3)).collect();
        let (early, late) = asked.split_at(2);
        assert_eq!(early, [(5, 0, 3); 2]);
        assert!(
            !late.is_empty() && late.iter().all(|r| *r == (5, 1, 3)),
            "{late:?}"
        );
    }

    /// While packets wait to be read, the block may already be over. What was lost with the
    /// leader is asked for all the same.
    #[test]
    fn a_leader_is_asked_for_once_all_that_came_is_read() {
        let (mut asm, _) = resend_assembler();
        let mut config = asm.config();
        config.payload_size = Some(21_600);
        asm.set_config(config);
        let t0 = Instant::now();
        let datagrams = block_datagrams(&spec(5, 216, 100), &image(21_600, 7));
        for n in 2..=8 {
            feed(&mut asm, &datagrams[n..=n], t0 + (n as u32 - 2) * MS / 2);
        }
        for (ms, up_to_date, asked) in [(3, false, (1, 1)), (4, true, (0, 0))] {
            let mut out = Vec::new();
            asm.resend_due(t0 + ms * MS, || up_to_date, &mut out);
            let requests: Vec<_> = out.iter().map(|r| (r.first, r.last)).collect();
            assert_eq!(requests, [asked], "{ms} ms");
        }
    }

    /// Block 4 has lost some data, and block 5 its leader. The data are asked for first, or
    /// at the same time, and the camera answers in that order.
    #[test]
    fn a_leader_is_not_asked_for_behind_many_packets() {
        for (lost, first, asked) in [(4, true, true), (5, true, false), (5, false, false)] {
            let (mut asm, _) = resend_assembler();
            let mut config = asm.config();
            config.payload_size = Some(21_600);
            asm.set_config(config);
            let t0 = Instant::now();
            let block = |id| block_datagrams(&spec(id, 216, 100), &image(21_600, 7));
            feed(&mut asm, &block(4)[..10], t0);
            feed(&mut asm, &block(4)[10 + lost..], t0);
            if first {
                assert_eq!(due(&mut asm, t0 + 2 * MS).len(), 1);
            }
            for n in 1..=8 {
                feed(&mut asm, &block(5)[n..=n], t0 + 5 * MS + n as u32 * MS / 2);
            }
            let requests = due(&mut asm, t0 + 9 * MS);
            let leader = requests.iter().any(|r| (r.block_id, r.first) == (5, 0));
            assert_eq!(leader, asked, "{lost} packets, {first}");
        }
    }

    /// The receive thread was held up for 100 ms. What it reads then shows that the block
    /// went on, so its leader is asked for in the pause after it.
    #[test]
    fn a_leader_is_not_given_up_while_packets_wait() {
        let (mut asm, _) = resend_assembler();
        let mut config = asm.config();
        config.payload_size = Some(21_600);
        config.block_timeout = 4 * LEADER_KEPT;
        asm.set_config(config);
        let t0 = Instant::now();
        let datagrams = block_datagrams(&spec(5, 216, 100), &image(21_600, 7));
        feed(&mut asm, &datagrams[1..=1], t0);
        let (late, mut out) = (t0 + LEADER_KEPT, Vec::new());
        asm.resend_due(late, || false, &mut out);
        assert!(out.is_empty());
        feed(&mut asm, &datagrams[2..], late);
        let asked = due(&mut asm, late + PAUSE);
        assert_eq!((asked.len(), asked[0].first, asked[0].last), (1, 0, 0));
    }

    /// Of 40 data packets, one every 0.5 ms, 12 are in. The others take 14 ms, also when
    /// they are not seen: after 4 ms of silence there are 10 left, and then too few.
    #[test]
    fn a_leader_has_less_time_after_a_silence() {
        for (delay, asked) in [(9500, 1), (9600, 0)] {
            let (mut asm, _) = resend_assembler();
            let mut config = asm.config();
            config.payload_size = Some(21_600);
            config.resend.delay = Duration::from_micros(delay);
            asm.set_config(config);
            let t0 = Instant::now();
            let datagrams = block_datagrams(&spec(5, 216, 100), &image(21_600, 7));
            for n in 1..=12 {
                feed(&mut asm, &datagrams[n..=n], t0 + (n as u32 - 1) * MS / 2);
            }
            let at = t0 + config.resend.delay;
            assert_eq!(due(&mut asm, at).len(), asked, "{delay} us");
        }
    }

    /// Of 40 data packets, one every 0.2 ms, 1 and 3 to 8 come, and 2 when it was asked
    /// for. The block is over after 8 ms, so there is no time for the leader.
    #[test]
    fn a_packet_sent_again_makes_no_time_for_a_leader() {
        let (mut asm, _) = resend_assembler();
        let mut config = asm.config();
        config.payload_size = Some(21_600);
        asm.set_config(config);
        let t0 = Instant::now();
        let datagrams = block_datagrams(&spec(5, 216, 100), &image(21_600, 7));
        for n in [1, 3, 4, 5, 6, 7, 8] {
            feed(&mut asm, &datagrams[n..=n], t0 + n as u32 * MS / 5);
        }
        let asked = due(&mut asm, t0 + 3 * MS);
        assert_eq!((asked.len(), asked[0].first, asked[0].last), (1, 2, 2));
        // Then comes the answer, and a duplicate of the last packet.
        for (ms, packet) in [(4, 2), (5, 8), (6, 8)] {
            feed(&mut asm, &datagrams[packet..=packet], t0 + ms * MS);
            assert!(due(&mut asm, t0 + ms * MS).is_empty(), "{ms} ms");
        }
    }

    /// The camera pauses after packet 1 and then sends a packet every 0.1 ms. The pause is
    /// no sign of a slow camera: 4 ms later the block is over.
    #[test]
    fn a_pause_early_in_a_block_makes_no_time_for_a_leader() {
        let (mut asm, _) = resend_assembler();
        let mut config = asm.config();
        config.payload_size = Some(21_600);
        asm.set_config(config);
        let t0 = Instant::now();
        let datagrams = block_datagrams(&spec(5, 216, 100), &image(21_600, 7));
        feed(&mut asm, &datagrams[1..=1], t0);
        assert!(due(&mut asm, t0 + 5 * MS).is_empty());
        for n in 2..=40 {
            let at = t0 + 20 * MS + n as u32 * MS / 10;
            feed(&mut asm, &datagrams[n..=n], at);
            assert!(due(&mut asm, at).is_empty(), "packet {n}");
        }
    }

    /// `PayloadSize` stands for 40 data packets, but the second one is short, so it is the
    /// last. The leader waits for the pause after it.
    #[test]
    fn a_short_packet_ends_the_block_for_its_leader() {
        let (mut asm, _) = resend_assembler();
        let mut config = asm.config();
        config.payload_size = Some(21_600);
        config.resend.budget = 1.0;
        asm.set_config(config);
        let t0 = Instant::now();
        let datagrams = block_datagrams(&spec(5, 200, 4), &image(800, 7));
        assert_eq!(datagrams.len(), 4);
        feed(&mut asm, &datagrams[1..=1], t0);
        feed(&mut asm, &datagrams[2..=2], t0 + 3 * MS);
        let asked: Vec<_> = (3..12)
            .flat_map(|ms| {
                let requests = due(&mut asm, t0 + ms * MS);
                requests.into_iter().map(move |r| (ms, r.first, r.last))
            })
            .collect();
        assert_eq!(asked, [(5, 3, 3), (8, 0, 0)]);
    }

    /// Packets 1 to 8 came within 1.6 ms, and then nothing. Half a block timeout later the
    /// rest is asked for. The first answer does not show that the camera is slow.
    #[test]
    fn an_answer_after_a_silence_makes_no_time_for_a_leader() {
        let (mut asm, _) = resend_assembler();
        let mut config = asm.config();
        config.payload_size = Some(21_600);
        config.resend.budget = 1.0;
        asm.set_config(config);
        let t0 = Instant::now();
        let datagrams = block_datagrams(&spec(5, 216, 100), &image(21_600, 7));
        for n in 1..=8 {
            feed(&mut asm, &datagrams[n..=n], t0 + n as u32 * MS / 5);
        }
        assert!(due(&mut asm, t0 + 20 * MS).is_empty());
        let asked = due(&mut asm, t0 + 55 * MS);
        assert_eq!((asked.len(), asked[0].first, asked[0].last), (1, 9, 41));
        for n in 9..=20 {
            let at = t0 + (47 + n as u32) * MS;
            feed(&mut asm, &datagrams[n..=n], at);
            assert!(due(&mut asm, at).iter().all(|r| r.first != 0), "packet {n}");
        }
    }

    /// The leader of an older block is not asked for, so it takes nothing of the budget:
    /// the end of the block needs all of it.
    #[test]
    fn a_leader_given_up_leaves_the_budget_to_the_others() {
        let (mut asm, _) = resend_assembler();
        let mut config = asm.config();
        config.payload_size = Some(21_600);
        asm.set_config(config);
        let t0 = Instant::now();
        let block = |id| block_datagrams(&spec(id, 216, 100), &image(21_600, 7));
        feed(&mut asm, &block(5)[1..=30], t0);
        feed(&mut asm, &block(6)[..5], t0 + MS);
        let asked = due(&mut asm, t0 + 4 * MS);
        assert_eq!(config.resend.allowed(42), 11);
        assert_eq!((asked.len(), asked[0].first, asked[0].last), (1, 31, 41));
    }

    /// Nothing came of block 5 but an empty packet, and the next block shows that all of
    /// it is lost: the rest is asked for without the leader.
    #[test]
    fn the_leader_of_a_block_that_is_all_lost_is_not_asked_for() {
        let (mut asm, _) = resend_assembler();
        let mut config = asm.config();
        config.payload_size = Some(21_600);
        config.resend.budget = 1.0;
        asm.set_config(config);
        let block = |id| block_datagrams(&spec(id, 216, 100), &image(21_600, 7));
        let mut empty = block(5)[7].clone();
        empty.bytes.truncate(GVSP_HEADER_SIZE);
        let t0 = Instant::now();
        feed(&mut asm, &[empty], t0);
        feed(&mut asm, &block(6)[..30], t0 + MS);
        let asked = (5..100).flat_map(|ms| due(&mut asm, t0 + ms * MS));
        let asked: Vec<_> = asked.filter(|r| r.block_id == 5).collect();
        assert!(!asked.is_empty());
        assert!(
            asked.iter().all(|r| (r.first, r.last) == (1, 41)),
            "{asked:?}"
        );
    }

    /// `PayloadSize` says 10 data packets, but the block has 40. A silence after packet 39
    /// is not a pause after its end.
    #[test]
    fn a_block_longer_than_announced_is_not_over() {
        let (mut asm, _) = resend_assembler();
        let mut config = asm.config();
        config.payload_size = Some(5_400);
        asm.set_config(config);
        let t0 = Instant::now();
        let datagrams = block_datagrams(&spec(5, 216, 100), &image(21_600, 7));
        let mut asked = Vec::new();
        for n in 1..60 {
            let at = t0 + n as u32 * 5 * MS / 2;
            if n < 40 {
                feed(&mut asm, &datagrams[n..=n], at);
            }
            let leaders = due(&mut asm, at).iter().filter(|r| r.first == 0).count();
            asked.extend(std::iter::repeat_n(n, leaders));
        }
        assert_eq!(asked, [2], "with packet 2, the one after which it was due");
    }

    /// After the end of block 6 the camera is silent, and its leader is missing. That is
    /// asked for if the camera was also silent before the block. In a stream without pauses,
    /// or where that cannot be told, such a silence may mean that the next blocks are lost.
    #[test]
    fn a_leader_is_asked_for_in_a_pause_only_after_a_pause() {
        let block = |id| block_datagrams(&spec(id, 216, 100), &image(21_600, 7));
        let assembler = || {
            let (mut asm, _) = resend_assembler();
            let mut config = asm.config();
            config.payload_size = Some(21_600);
            asm.set_config(config);
            asm
        };
        let leaders_asked_for = |asm: &mut Assembler, id: u64, from: Instant| {
            let requests = (0..20).flat_map(|ms| due(asm, from + ms * MS));
            requests
                .filter(|r| (r.block_id, r.first) == (id, 0))
                .count()
        };
        // Packets of block 5, the silence after them, and which block comes from which
        // packet on.
        for (before, silent, id, from, asked) in [
            (42, 5, 6, 1, 1),
            (42, 4, 6, 1, 0),
            (41, 5, 6, 1, 0),
            (42, 5, 6, 2, 0),
            (42, 5, 7, 1, 0),
        ] {
            let (mut asm, t0) = (assembler(), Instant::now());
            feed(&mut asm, &block(5)[..before], t0);
            // One that comes twice changes nothing.
            feed(&mut asm, &block(5)[3..=3], t0);
            let t1 = t0 + silent * MS;
            feed(&mut asm, &block(id)[from..], t1);
            let case = format!("{before} packets, {silent} ms, block {id} from {from}");
            assert_eq!(leaders_asked_for(&mut asm, id, t1), asked, "{case}");
        }
        // The first block of the stream.
        for (from, asked) in [(1, 1), (2, 0)] {
            let (mut asm, t0) = (assembler(), Instant::now());
            feed(&mut asm, &block(5)[from..], t0);
            assert_eq!(leaders_asked_for(&mut asm, 5, t0), asked, "from {from}");
        }
        // Block 6 comes after a pause, but its end is lost.
        let (mut asm, t0) = (assembler(), Instant::now());
        feed(&mut asm, &block(5), t0);
        feed(&mut asm, &block(6)[..41], t0 + PAUSE);
        feed(&mut asm, &block(7)[1..], t0 + 2 * PAUSE);
        assert_eq!(leaders_asked_for(&mut asm, 7, t0 + 2 * PAUSE), 0);
    }

    /// No other block follows, as with a trigger: the leader is asked for again.
    #[test]
    fn a_leader_is_asked_for_again_in_a_pause() {
        let (mut asm, _) = resend_assembler();
        let mut config = asm.config();
        config.payload_size = Some(21_600);
        asm.set_config(config);
        let t0 = Instant::now();
        let datagrams = block_datagrams(&spec(5, 216, 100), &image(21_600, 7));
        for n in 1..4 {
            feed(&mut asm, &datagrams[n..=n], t0 + (n as u32 - 1) * MS / 2);
        }
        assert_eq!(due(&mut asm, t0 + 2 * MS).len(), 1);
        feed(&mut asm, &datagrams[4..], t0 + 20 * MS);
        assert!(due(&mut asm, t0 + 24 * MS).is_empty());
        let asked = due(&mut asm, t0 + 25 * MS);
        assert_eq!((asked.len(), asked[0].first, asked[0].last), (1, 0, 0));
        let out = feed(&mut asm, &datagrams[..1], t0 + 26 * MS);
        assert_eq!(out[0].status, FrameStatus::Complete);
    }

    /// In a silence in the middle of a block, the camera may be sending the next ones
    /// unseen. The end of the block tells that it still has it. A leader that does not
    /// come is asked for until the camera may have thrown the block away.
    #[test]
    fn a_leader_is_not_asked_for_while_its_block_may_be_gone() {
        let (mut asm, _) = resend_assembler();
        let mut config = asm.config();
        config.payload_size = Some(21_600);
        config.block_timeout = 400 * MS;
        config.resend.max_requests = 100;
        config.resend.retry_interval = 10 * MS;
        config.resend.budget = 10.0;
        asm.set_config(config);
        let t0 = Instant::now();
        let datagrams = block_datagrams(&spec(5, 216, 100), &image(21_600, 7));
        feed(&mut asm, &datagrams[1..30], t0);
        let mut leader = Vec::new();
        for ms in 1..350 {
            if ms == 60 {
                feed(&mut asm, &datagrams[30..], t0 + ms * MS);
            }
            let asked = due(&mut asm, t0 + ms * MS);
            leader.extend(asked.iter().filter(|r| r.first == 0).map(|_| ms));
        }
        assert_eq!(leader, [65, 70, 80, 90, 100, 110, 120, 130, 140, 150]);
    }

    /// The last block before a pause has no newer one after it: half the block
    /// timeout without a packet stands in, which leaves time to ask again.
    #[test]
    fn a_lost_end_with_nothing_after_it_is_asked_for_after_a_silence() {
        for timeout in [DEFAULT_BLOCK_TIMEOUT, 3 * DEFAULT_BLOCK_TIMEOUT] {
            let (mut asm, _) = resend_assembler();
            let mut config = asm.config();
            config.block_timeout = timeout;
            asm.set_config(config);
            let (sent, end) = without_end(5, 2);
            let t0 = Instant::now();
            assert!(feed(&mut asm, &sent, t0).is_empty());
            let silent = t0 + timeout / 2;
            assert_eq!(asked_from(&mut asm, silent - 7 * MS), vec![]);
            for retry in 0..3 {
                let at = silent + retry * 20 * MS;
                assert_eq!(due(&mut asm, at).len(), 1, "request {retry}");
                assert!(poll(&mut asm, at).is_empty(), "still open");
            }
            let out = feed(&mut asm, &end, silent + 43 * MS);
            assert_eq!(out[0].status, FrameStatus::Complete);
        }
    }

    /// Found by silence, a lost end is first asked for at half the block timeout,
    /// so that also at the default limits the last request has its time only after
    /// the timeout. The block waits for it, unless the application set the timeout.
    #[test]
    fn a_block_waits_for_the_last_request_of_its_end() {
        for (set, closes) in [(false, 110), (true, 100)] {
            let (mut asm, _) = resend_assembler();
            let mut config = asm.config();
            config.block_timeout_set = set;
            asm.set_config(config);
            let (sent, _) = without_end(5, 2);
            let t0 = Instant::now();
            assert!(feed(&mut asm, &sent, t0).is_empty());
            let mut asked = Vec::new();
            // As the receive thread does: poll, then ask.
            let closed = (0..200).find(|&ms| {
                let out = poll(&mut asm, t0 + ms * MS);
                if !due(&mut asm, t0 + ms * MS).is_empty() {
                    asked.push(ms);
                }
                !out.is_empty()
            });
            assert_eq!((asked, closed), (vec![50, 70, 90], Some(closes)));
        }
    }

    /// The end of a plain image follows from its leader, also where
    /// `PayloadSize` is a stale, larger one. Chunks come after the image, so
    /// there `PayloadSize` is what counts them, as it does for chunk data and
    /// where the leader is lost too. An image that fills its last packet, and
    /// one with extended ids, whose packets carry less, end right too.
    #[test]
    fn the_end_is_where_the_leader_or_payload_size_says() {
        for (payload_type, width, height, bytes, extended_ids, leader) in [
            (0x0001, 64, 320, 20_480, false, true),
            (0x4001, 64, 320, 24_576, false, true),
            (0x4001, 64, 384, 24_576, false, true),
            (0x0005, 64, 320, 24_576, false, true),
            (0x0004, 0, 0, 24_576, false, true),
            (0x0001, 64, 384, 24_576, false, false),
            (0x0001, 54, 400, 21_600, false, true),
            (0x0001, 64, 320, 20_480, true, true),
        ] {
            let (mut asm, _) = resend_assembler();
            let mut config = asm.config();
            config.payload_size = Some(24_576);
            asm.set_config(config);
            let block = BlockSpec {
                payload_type,
                extended_ids,
                ..spec(5, width, height)
            };
            let sent = block_datagrams(&block, &image(bytes, 5));
            let trailer = sent[sent.len() - 1].packet_id;
            let first = usize::from(!leader);
            let t0 = Instant::now();
            feed(&mut asm, &sent[first..sent.len() - 3], t0);
            feed(&mut asm, &next_leader(6), t0);
            let asked = asked_from(&mut asm, t0);
            assert!(
                asked.contains(&(5, trailer - 2, trailer)),
                "{payload_type:#06x}: {asked:?}"
            );
            // The leader of an older block is not asked for.
            assert_eq!(asked.len(), 1);
        }
    }

    /// Where a block ends is not guessed at: not for chunk data without
    /// `PayloadSize`, which says nowhere how long it is, and not once more has
    /// come than the leader announced, with the short last packet lost as well.
    #[test]
    fn an_end_that_is_not_known_is_not_asked_for() {
        let chunk_data = block_datagrams(&BlockSpec::chunk_data(5, PACKET_SIZE), &image(2048, 5));
        let longer = block_datagrams(&spec(5, 32, 16), &image(20_480, 5));
        for sent in [&chunk_data[..1], &longer[..longer.len() - 2]] {
            let (mut asm, _) = resend_assembler();
            let t0 = Instant::now();
            feed(&mut asm, sent, t0);
            feed(&mut asm, &next_leader(6), t0);
            assert_eq!(asked_from(&mut asm, t0), vec![]);
        }
    }

    /// A short packet ends the data (SR-36), so the trailer is the packet after
    /// it, however much more the leader or `PayloadSize` announced.
    #[test]
    fn the_trailer_after_a_short_packet_is_asked_for() {
        let mut fewer_lines = spec(1, 64, 320);
        fewer_lines.size_y = 160;
        // The block of a LUCID TRT009S-E: 824 bytes under a Size Y of 64,000.
        let mut evt = spec(1, 1, 64_000);
        (evt.extended_ids, evt.size_y, evt.pixel_format) = (true, 824, 0x8110_0E30);
        for (block, len) in [
            (&fewer_lines, 64 * 160),
            (&evt, 824),
            (&BlockSpec::chunk_data(1, PACKET_SIZE), 2048),
        ] {
            let (mut asm, _) = resend_assembler();
            let sent = block_datagrams(block, &image(len, 1));
            let trailer = sent[sent.len() - 1].packet_id;
            let t0 = Instant::now();
            feed(&mut asm, &sent[..sent.len() - 1], t0);
            feed(&mut asm, &next_leader(2), t0);
            assert_eq!(asked_from(&mut asm, t0), vec![(1, trailer, trailer)]);
        }
    }

    /// A frame can be shorter than its leader says and fill its last packet.
    /// Its trailer comes, the packets beyond it are refused, and it is whole.
    #[test]
    fn the_end_of_a_frame_shorter_than_announced_completes_it() {
        for refused_first in [false, true] {
            let (mut asm, stats) = resend_assembler();
            let mut block = spec(5, 54, 400);
            block.size_y = 370;
            let img = image(54 * 370, 5);
            let sent = block_datagrams(&block, &img);
            let (sent, trailer) = sent.split_at(38);
            let t0 = Instant::now();
            feed(&mut asm, sent, t0);
            feed(&mut asm, &next_leader(6), t0);
            assert_eq!(asked_from(&mut asm, t0), vec![(5, 38, 41)]);
            let mut answers = trailer.to_vec();
            answers.extend((39..=41).map(|id| refusal(0x800C, 5, id)));
            answers.rotate_left(usize::from(refused_first));
            let out = feed(&mut asm, &answers, t0 + 7 * MS);
            assert_eq!(out[0].status, FrameStatus::Complete);
            assert!(out[0].payload.as_ref() == img);
            let snap = stats.snapshot();
            assert_eq!((snap.resend_requested, snap.resend_recovered), (4, 1));
        }
    }

    /// A refused end is not asked for again, and it does not keep the block open:
    /// a complete frame behind it waits no longer than without the request.
    #[test]
    fn a_refused_end_does_not_hold_the_next_frame_longer() {
        for status in [0x800C, 0x8012, 0x8011] {
            let (mut asm, _) = resend_assembler();
            let (sent, end) = without_end(5, 1);
            let whole = block_datagrams(&spec(6, 64, 32), &image(2048, 6));
            let t0 = Instant::now();
            feed(&mut asm, &sent, t0);
            let next = t0 + 60 * MS;
            assert!(feed(&mut asm, &whole, next).is_empty());
            assert_eq!(due(&mut asm, next + 2 * MS).len(), 1);
            let refused = refusal(status, 5, end[0].packet_id as u8);
            assert!(feed(&mut asm, &[refused], next + 3 * MS).is_empty());
            assert_eq!(asked_from(&mut asm, next + 23 * MS), vec![]);
            let out = poll(&mut asm, t0 + DEFAULT_BLOCK_TIMEOUT);
            let left: Vec<_> = out.iter().map(|b| (b.block_id, b.status)).collect();
            let (lost, whole) = (FrameStatus::TrailerMissing, FrameStatus::Complete);
            assert_eq!(left, [(5, lost), (6, whole)], "{status:#06x}");
        }
    }

    /// With chunks, a block may be shorter than `PayloadSize`. Its trailer says
    /// so, and nothing beyond it is asked for.
    #[test]
    fn nothing_beyond_a_trailer_is_asked_for() {
        let (mut asm, _) = resend_assembler();
        let mut config = asm.config();
        config.payload_size = Some(27_000);
        asm.set_config(config);
        let block = BlockSpec {
            payload_type: 0x4001,
            ..spec(5, 64, 320)
        };
        let sent = block_datagrams(&block, &image(24_576, 5));
        let t0 = Instant::now();
        feed(&mut asm, &[&sent[..3], &sent[4..]].concat(), t0);
        feed(&mut asm, &next_leader(6), t0);
        assert_eq!(asked_from(&mut asm, t0), vec![(5, 3, 3)]);
    }

    /// An empty data packet is no arrival, so it is asked for again with what
    /// was lost after it. Right after the last pixels it ends the block, and the
    /// trailer comes one packet later than the image's size says (SR-35).
    #[test]
    fn an_end_lost_after_an_empty_packet_is_asked_for() {
        // Two full packets, and 40.
        let (small, large) = (spec(5, 54, 20), spec(5, 54, 400));
        for (block, ends_empty, empty, lost) in [
            (&small, true, 3, 3),
            (&large, true, 41, 41),
            // In the place of the last pixels (#255), and of earlier ones.
            (&large, false, 40, 40),
            (&large, false, 38, 38),
            // Beyond the end: this one says nothing.
            (&large, false, 45, 41),
        ] {
            let img = image(54 * block.height as usize, 5);
            let sent = if ends_empty {
                with_empty_end(block, &img)
            } else {
                block_datagrams(block, &img)
            };
            let trailer = sent[sent.len() - 1].packet_id;
            let (mut asm, _) = resend_assembler();
            let t0 = Instant::now();
            feed(&mut asm, &sent[..lost], t0);
            feed(&mut asm, &[emptied(&sent[1], empty)], t0);
            feed(&mut asm, &next_leader(6), t0);
            let asked = asked_from(&mut asm, t0);
            assert_eq!(asked, vec![(5, lost as u32, trailer)], "empty {empty}");
            let out = feed(&mut asm, &sent[lost..], t0 + 7 * MS);
            assert_eq!(out[0].status, FrameStatus::Complete, "empty {empty}");
            assert!(out[0].payload.as_ref() == img, "empty {empty}");
        }
    }

    /// An end that the budget does not cover is not asked for, and then the
    /// budget is still there for a hole. A hole counts too: one that waits for
    /// its request, one that was asked for, and one about to be asked for
    /// again. The budget is a quarter of the block, ten of its 40 packets, also
    /// where a stale `PayloadSize` is larger.
    #[test]
    fn an_end_beyond_the_budget_is_not_asked_for() {
        for (lost, hole, next_at, asked) in [
            (10, None, 7, vec![(5, 30, 39)]),
            (11, None, 7, vec![]),
            (9, Some(20), 0, vec![(5, 20, 20), (5, 31, 39)]),
            (10, Some(20), 0, vec![(5, 20, 20)]),
            (9, Some(20), 7, vec![(5, 31, 39)]),
            (10, Some(20), 7, vec![]),
            (9, Some(20), 23, vec![(5, 20, 20)]),
        ] {
            for payload_size in [None, Some(4 * 20_480)] {
                let (mut asm, stats) = resend_assembler();
                let mut config = asm.config();
                config.payload_size = payload_size;
                asm.set_config(config);
                let (mut sent, _) = without_end(5, lost);
                if let Some(id) = hole {
                    sent.remove(id);
                }
                let t0 = Instant::now();
                feed(&mut asm, &sent, t0);
                if next_at > 0 {
                    asked_from(&mut asm, t0);
                }
                let next_at = t0 + next_at * MS;
                feed(&mut asm, &next_leader(6), next_at);
                let mut got = asked_from(&mut asm, next_at);
                got.sort_unstable();
                assert_eq!(got, asked, "{lost} lost, {hole:?}, {payload_size:?}");
                assert_eq!(stats.snapshot().resend_budget_spent, 0);
                // Asking for as many as that again is beyond the budget too.
                if got == [(5, 30, 39)] {
                    assert_eq!(asked_from(&mut asm, next_at + 23 * MS), vec![]);
                }
            }
        }
    }

    /// A frame that lost more than the budget covers counts once as lost to it:
    /// in the middle, at the end, or both.
    #[test]
    fn a_frame_lost_to_the_budget_is_counted_wherever_it_was_hit() {
        for lost in [(10..21, 0..0), (29..40, 0..0), (10..21, 36..40)] {
            let (mut asm, stats) = resend_assembler();
            let mut sent = block_datagrams(&spec(5, 64, 320), &image(20_480, 5));
            sent.retain(|d| !lost.0.contains(&d.packet_id) && !lost.1.contains(&d.packet_id));
            let t0 = Instant::now();
            feed(&mut asm, &sent, t0);
            for ms in 0..=100 {
                poll(&mut asm, t0 + ms * MS);
                assert!(due(&mut asm, t0 + ms * MS).is_empty());
            }
            assert_eq!(asm.in_flight(), 0);
            assert_eq!(stats.snapshot().resend_budget_spent, 1, "{lost:?}");
        }
    }

    /// A trailer that the next block's leader only overtook is not asked for.
    #[test]
    fn an_overtaken_trailer_is_not_asked_for() {
        let (mut asm, stats) = resend_assembler();
        let (sent, end) = without_end(5, 1);
        let t0 = Instant::now();
        feed(&mut asm, &sent, t0);
        feed(&mut asm, &next_leader(6), t0);
        assert!(due(&mut asm, t0).is_empty());
        let out = feed(&mut asm, &end, t0 + MS);
        assert_eq!(out[0].status, FrameStatus::Complete);
        assert!(due(&mut asm, t0 + 10 * MS).is_empty());
        assert_eq!(stats.snapshot().resend_requested, 0);
    }

    /// Blocks may arrive interleaved: while packets of the older one still
    /// come, its end is on its way, not lost.
    #[test]
    fn a_block_still_arriving_beside_a_newer_one_is_not_asked_for() {
        let (mut asm, stats) = resend_assembler();
        let (sent, end) = without_end(5, 6);
        let t0 = Instant::now();
        feed(&mut asm, &sent, t0);
        feed(&mut asm, &next_leader(6), t0);
        let mut out = Vec::new();
        for (ms, packet) in (1..).zip(&end) {
            assert!(due(&mut asm, t0 + ms * MS).is_empty());
            out = feed(&mut asm, std::slice::from_ref(packet), t0 + ms * MS);
        }
        assert_eq!(out[0].status, FrameStatus::Complete);
        assert_eq!(stats.snapshot().resend_requested, 0);
    }

    /// A newer block shows that the one before was sent whole, also where
    /// 16-bit ids wrap. Ids that start again at 1 mean that the acquisition was
    /// restarted, and the blocks before that say nothing, however many new
    /// ones have started, and also when their leader comes late.
    #[test]
    fn the_end_of_a_block_before_a_restart_is_not_asked_for() {
        for (id, next, late_leader, asked) in [
            (5, vec![6], false, 1),
            (65_535, vec![1], false, 1),
            (5, vec![1], false, 0),
            (300, vec![1, 2], false, 0),
            (65_000, vec![1, 2], false, 0),
            (65_000, vec![1, 2], true, 0),
        ] {
            let (mut asm, _) = resend_assembler();
            let (mut sent, _) = without_end(id, 3);
            let leader = sent.remove(0);
            let t0 = Instant::now();
            if !late_leader {
                feed(&mut asm, std::slice::from_ref(&leader), t0);
            }
            feed(&mut asm, &sent, t0);
            for &next in &next {
                feed(&mut asm, &next_leader(next), t0);
            }
            if late_leader {
                feed(&mut asm, &[leader], t0);
            }
            assert_eq!(asked_from(&mut asm, t0).len(), asked, "{id}, then {next:?}");
            let silent = t0 + DEFAULT_BLOCK_TIMEOUT / 2;
            assert_eq!(asked_from(&mut asm, silent).len(), asked, "{next:?}");
        }
    }

    /// A stale `PayloadSize` can also be smaller than a block with chunks. It
    /// says nothing about the block then, neither where it is smaller than the
    /// image nor once more has come: the four packets missing here are more
    /// than a quarter of what it announces, but less than a tenth of the block.
    #[test]
    fn a_block_longer_than_announced_keeps_its_budget() {
        for (height, received) in [(320, 11), (80, 46)] {
            let (mut asm, stats) = resend_assembler();
            let mut config = asm.config();
            config.payload_size = Some(5400);
            asm.set_config(config);
            let block = BlockSpec {
                payload_type: 0x4001,
                ..spec(5, 64, height)
            };
            let sent = block_datagrams(&block, &image(24_576, 5));
            let t0 = Instant::now();
            feed(&mut asm, &[&sent[..2], &sent[6..received]].concat(), t0);
            feed(&mut asm, &next_leader(6), t0);
            assert_eq!(asked_from(&mut asm, t0), vec![(5, 2, 5)], "64 x {height}");
            assert_eq!(stats.snapshot().resend_budget_spent, 0);
        }
    }

    /// Some cameras send a leader long before its data: that silence does not
    /// mean the block was sent, whatever the budget allows.
    #[test]
    fn a_leader_alone_is_not_asked_for_its_block() {
        let (mut asm, _) = resend_assembler();
        let mut config = asm.config();
        config.resend.budget = 1.0;
        asm.set_config(config);
        let (sent, _) = without_end(5, 1);
        let t0 = Instant::now();
        feed(&mut asm, &sent[..1], t0);
        let later = t0 + 10 * DEFAULT_BLOCK_TIMEOUT;
        assert_eq!(asked_from(&mut asm, later), vec![]);
    }

    /// A camera that pauses in the middle of a block seems to have stopped
    /// sending. The rest is more than the budget allows, so it is not asked
    /// for, and the budget is there for a packet lost after the pause.
    #[test]
    fn a_pause_in_a_block_does_not_spend_its_budget() {
        let (mut asm, stats) = resend_assembler();
        let (sent, end) = without_end(5, 1);
        let t0 = Instant::now();
        feed(&mut asm, &sent[..3], t0);
        assert_eq!(asked_from(&mut asm, t0 + 60 * MS), vec![]);
        let resumed = t0 + 70 * MS;
        feed(
            &mut asm,
            &[&sent[3..20], &sent[21..], &end[..]].concat(),
            resumed,
        );
        assert_eq!(asked_from(&mut asm, resumed), vec![(5, 20, 20)]);
        assert_eq!(stats.snapshot().resend_budget_spent, 0);
    }

    /// A block that pauses, goes on past its announced end and then loses its
    /// trailer is not lost to the budget: all of its data came.
    #[test]
    fn a_pause_does_not_count_a_longer_block_as_lost_to_the_budget() {
        let (mut asm, stats) = resend_assembler();
        let mut sent = block_datagrams(&spec(5, 64, 320), &image(41 * 540, 5));
        sent.pop();
        let t0 = Instant::now();
        feed(&mut asm, &sent[..3], t0);
        assert_eq!(asked_from(&mut asm, t0 + 60 * MS), vec![]);
        feed(&mut asm, &sent[3..], t0 + 70 * MS);
        for ms in 70..=200 {
            poll(&mut asm, t0 + ms * MS);
            assert_eq!(due(&mut asm, t0 + ms * MS), vec![], "{ms} ms");
        }
        assert_eq!(asm.in_flight(), 0);
        assert_eq!(stats.snapshot().resend_budget_spent, 0);
    }

    /// The resend delay holds for the end too, and counts from the block's
    /// last packet: with one longer than half the block timeout, a camera that
    /// paused for less is not asked for the rest.
    #[test]
    fn a_long_delay_holds_for_the_end_too() {
        for next in [vec![], next_leader(6)] {
            let (mut asm, _) = resend_assembler();
            let mut config = asm.config();
            config.resend.delay = 60 * MS;
            asm.set_config(config);
            let (sent, _) = without_end(5, 1);
            let t0 = Instant::now();
            feed(&mut asm, &sent, t0);
            feed(&mut asm, &next, t0);
            for ms in [0, 52, 59] {
                assert!(due(&mut asm, t0 + ms * MS).is_empty(), "{ms} ms");
            }
            assert_eq!(due(&mut asm, t0 + 60 * MS).len(), 1);
        }
    }

    /// A block whose missing packets exceed its budget is counted once in
    /// `resend_budget_spent` (SR-32): when the budget runs out, not on every
    /// later tick, and not again when the block closes.
    #[test]
    fn a_spent_resend_budget_is_counted_once_per_block() {
        let (mut asm, stats) = resend_assembler();
        // 4096 bytes at a 540-byte stride: 8 data packets, 10 with leader and
        // trailer, so the budget is ceil(10 × 0.25) = 3 packets.
        let datagrams = block_datagrams(&spec(5, 64, 64), &image(4096, 35));
        assert_eq!(datagrams.len(), 10);
        let t0 = Instant::now();
        let rest: Vec<Datagram> = datagrams
            .iter()
            .filter(|d| !(2..=5).contains(&d.packet_id))
            .cloned()
            .collect();
        feed(&mut asm, &rest, t0);
        assert!(
            due(&mut asm, t0 + 2 * MS).is_empty(),
            "4 > 3: nothing asked"
        );
        assert_eq!(stats.snapshot().resend_budget_spent, 1);
        for tick in 3..60 {
            assert!(due(&mut asm, t0 + tick * MS).is_empty());
        }
        let out = poll(&mut asm, t0 + Duration::from_secs(1));
        assert_eq!(
            out[0].status,
            FrameStatus::Incomplete { missing_packets: 4 }
        );
        let snap = stats.snapshot();
        assert_eq!((snap.resend_budget_spent, snap.resend_requested), (1, 0));

        // A block within its budget spends nothing.
        let datagrams = block_datagrams(&spec(6, 64, 64), &image(4096, 36));
        let rest: Vec<Datagram> = datagrams
            .iter()
            .filter(|d| d.packet_id != 2)
            .cloned()
            .collect();
        let t1 = t0 + Duration::from_secs(2);
        feed(&mut asm, &rest, t1);
        assert_eq!(due(&mut asm, t1 + 2 * MS).len(), 1);
        assert_eq!(stats.snapshot().resend_budget_spent, 1);
    }

    /// A packet the camera sends again may carry status `0x0100`
    /// (`PACKET_RESEND`): a success, so it is used.
    #[test]
    fn a_packet_marked_as_resent_is_used() {
        let (mut asm, _) = assembler();
        let mut datagrams = block_datagrams(&spec(1, 64, 32), &image(2048, 31));
        datagrams[2].bytes[0] = 0x01;
        let out = feed(&mut asm, &datagrams, Instant::now());
        assert_eq!(out[0].status, FrameStatus::Complete);
    }

    /// Packet `id` of a block, sent again by a camera that marks such packets.
    fn sent_again(datagrams: &[Datagram], id: usize) -> Datagram {
        let mut datagram = datagrams[id].clone();
        datagram.bytes[..2].copy_from_slice(&STATUS_RESENT.to_be_bytes());
        datagram
    }

    /// The same, spoiled as by a Blackfly S: after the first bytes comes filler.
    fn spoiled(datagrams: &[Datagram], id: usize) -> Datagram {
        let mut datagram = sent_again(datagrams, id);
        datagram.bytes[20..].fill(0x70);
        datagram
    }

    /// The pixels of [`ten_packets`].
    fn ten_packets_of_pixels() -> Vec<u8> {
        image(10 * payload_stride(PACKET_SIZE, GVSP_HEADER_SIZE), 91)
    }

    /// A leader, ten full data packets and a trailer: ids 0 to 11.
    fn ten_packets(block_id: u64) -> Vec<Datagram> {
        let stride = payload_stride(PACKET_SIZE, GVSP_HEADER_SIZE) as u32;
        block_datagrams(&spec(block_id, stride, 10), &ten_packets_of_pixels())
    }

    /// Whether data packet `id` of the oldest block in flight has been placed.
    fn has(asm: &Assembler, id: usize) -> bool {
        asm.in_flight[0].bitmap.contains(id - 1)
    }

    /// A Blackfly S spoils a packet that it sends again where a block ends, without a sign
    /// of it (SR-37). It is dropped and asked for once more, also if the trailer is lost and
    /// only the next block shows the end.
    #[test]
    fn a_packet_sent_again_where_a_block_ends_is_asked_for_once_more() {
        let (first, second) = (ten_packets(5), ten_packets(6));
        let trailers = [Some(first[11].clone()), Some(sent_again(&first, 11)), None];
        // The next block starts with its leader, or with data if that is lost.
        for (trailer, start) in trailers.iter().flat_map(|t| [(t, 0), (t, 1)]) {
            let case = format!("trailer {trailer:?}, start {start}");
            let (mut asm, stats) = resend_assembler();
            let t0 = Instant::now();
            feed(&mut asm, &first[..4], t0);
            feed(&mut asm, &first[5..=10], t0);
            assert!(!due(&mut asm, t0 + 2 * MS).is_empty(), "{case}");
            feed(&mut asm, &[spoiled(&first, 4)], t0 + 3 * MS);
            feed(&mut asm, trailer.as_slice(), t0 + 3 * MS);
            let ended = u64::from(trailer.is_some());
            assert_eq!(stats.snapshot().packets_ignored_untrusted, ended, "{case}");
            // Not right away: the camera may be starting the next block.
            assert!(due(&mut asm, t0 + 3 * MS).is_empty(), "{case}");
            feed(&mut asm, &second[start..=start], t0 + 3 * MS);
            assert_eq!(stats.snapshot().packets_ignored_untrusted, 1, "{case}");
            assert!(!has(&asm, 4), "{case}");
            let asked = due(&mut asm, t0 + 5 * MS);
            let packet_4 = |r: &ResendRequest| (r.block_id, r.first, r.last) == (5, 4, 4);
            assert!(asked.iter().any(packet_4), "{case}: {asked:?}");
            // More data of the block that is being sent prove it good.
            let mut again = vec![sent_again(&first, 4)];
            if trailer.is_none() {
                again.push(sent_again(&first, 11));
            }
            assert!(feed(&mut asm, &again, t0 + 6 * MS).is_empty(), "{case}");
            let out = feed(&mut asm, &second[start + 1..=start + 1], t0 + 6 * MS);
            assert_eq!(out.len(), 1, "{case}");
            assert_eq!(out[0].status, FrameStatus::Complete, "{case}");
            assert!(
                out[0].payload.as_ref() == ten_packets_of_pixels(),
                "{case}: wrong pixels"
            );
            let snap = stats.snapshot();
            assert_eq!(snap.resend_recovered, snap.resend_requested, "{case}");
        }
    }

    /// Only new data of the block that is being sent prove such a packet good. Where nothing
    /// more comes, it is dropped after a pause, and what comes then is good.
    #[test]
    fn what_proves_a_packet_sent_again() {
        let first = &ten_packets(5);
        let mut beyond = first[10].clone();
        beyond.bytes[5..8].fill(0xFF);
        for (what, next, good) in [
            ("the trailer", first[11].clone(), false),
            ("a refusal", refusal(0x800C, 5, 9), false),
            ("a packet without data", emptied(&first[10], 10), false),
            ("another one sent again", sent_again(first, 7), false),
            ("a second copy of data", first[9].clone(), false),
            ("data that are only late", first[7].clone(), false),
            ("a packet far beyond the block", beyond, false),
            ("new data", first[10].clone(), true),
            // From a camera that marks every packet.
            ("new data with the mark", sent_again(first, 10), true),
        ] {
            let (mut asm, stats) = resend_assembler();
            let t0 = Instant::now();
            feed(&mut asm, &first[..4], t0);
            feed(&mut asm, &first[5..7], t0);
            feed(&mut asm, &first[8..10], t0);
            feed(&mut asm, &[sent_again(first, 4)], t0 + MS);
            feed(&mut asm, &[next], t0 + 2 * MS);
            assert_eq!(has(&asm, 4), good, "{what}");
            let dropped = || stats.snapshot().packets_ignored_untrusted;
            let doubtful = if what.starts_with("another") { 2 } else { 1 };
            let doubtful = if good { 0 } else { doubtful };
            poll(&mut asm, t0 + MS + PAUSE);
            let at_once = u64::from(what == "the trailer");
            assert_eq!(dropped(), at_once, "{what}");
            poll(&mut asm, t0 + 2 * MS + PAUSE);
            assert_eq!(dropped(), doubtful, "{what}");
            let late = [sent_again(first, 4), sent_again(first, 7)];
            feed(&mut asm, &late, t0 + 3 * MS + PAUSE);
            assert!(has(&asm, 4) && has(&asm, 7), "{what}");
            assert_eq!(dropped(), doubtful, "{what}");
        }
    }

    /// What comes after the trailer is used at once, however soon the next block starts. Where
    /// short blocks follow each other closely, many come there.
    #[test]
    fn what_comes_after_the_trailer_is_good() {
        let (first, second) = (ten_packets(5), ten_packets(6));
        for blocks_later in [0, 1] {
            let (mut asm, _) = resend_assembler();
            let t0 = Instant::now();
            feed(&mut asm, &[&first[..4], &first[5..]].concat(), t0);
            assert!(feed(&mut asm, &second[..12 * blocks_later], t0 + MS).is_empty());
            let out = feed(&mut asm, &[sent_again(&first, 4)], t0 + 3 * MS);
            assert_eq!(out.len(), 1 + blocks_later);
            assert!(out.iter().all(|b| b.status == FrameStatus::Complete));
        }
    }

    /// Data of an older block that were on their way for long do not show how far the camera
    /// is.
    #[test]
    fn data_of_an_older_block_prove_nothing() {
        let (first, second) = (&ten_packets(5), &ten_packets(6));
        let (mut asm, _) = resend_assembler();
        let t0 = Instant::now();
        feed(&mut asm, &first[..4], t0);
        feed(&mut asm, &first[5..9], t0);
        feed(&mut asm, &second[..3], t0);
        feed(&mut asm, &[sent_again(first, 4)], t0);
        for (next, good) in [(&first[9], false), (&second[3], true)] {
            feed(&mut asm, std::slice::from_ref(next), t0);
            assert_eq!(has(&asm, 4), good);
        }
    }

    /// A pause that was none: many packets in a row were lost, and the camera goes on, with
    /// the block or with the next one. What is sent again after that needs proof as before.
    #[test]
    fn a_pause_is_over_when_the_camera_goes_on() {
        let (first, second) = (&ten_packets(5), &ten_packets(6));
        for next in [&first[9..=10], &second[..1], &second[1..2]] {
            let (mut asm, _) = resend_assembler();
            let t0 = Instant::now();
            feed(&mut asm, &first[..4], t0);
            feed(&mut asm, &first[5..7], t0);
            poll(&mut asm, t0 + PAUSE);
            feed(&mut asm, next, t0 + 2 * PAUSE);
            feed(&mut asm, &[sent_again(first, 4)], t0 + 2 * PAUSE);
            assert!(!has(&asm, 4));
        }
    }

    /// The end of a block is lost with its trailer, and comes after a pause. All of it is
    /// good, so one request is enough.
    #[test]
    fn a_lost_end_that_comes_after_a_pause_is_good() {
        let first = &ten_packets(5);
        let (mut asm, _) = resend_assembler();
        let t0 = Instant::now();
        feed(&mut asm, &first[..=8], t0);
        poll(&mut asm, t0 + PAUSE);
        let half = t0 + DEFAULT_BLOCK_TIMEOUT / 2;
        let asked = due(&mut asm, half);
        assert_eq!((asked.len(), asked[0].first, asked[0].last), (1, 9, 11));
        let out = feed(
            &mut asm,
            &[9, 10, 11].map(|id| sent_again(first, id)),
            half + MS,
        );
        assert_eq!((out.len(), out[0].status), (1, FrameStatus::Complete));
    }

    /// While they are held back they are there: they are not asked for again, however long
    /// that is. Dropped, they go out as one request, as before.
    #[test]
    fn packets_held_back_are_not_asked_for_again() {
        for block_ends in [false, true] {
            let mut asm = patient_assembler(1.0);
            let first = ten_packets(5);
            let t0 = Instant::now();
            feed(&mut asm, &first[..4], t0);
            feed(&mut asm, &first[8..10], t0);
            let ids = |out: Vec<ResendRequest>| -> Vec<_> {
                out.iter().map(|r| (r.first, r.last)).collect()
            };
            assert_eq!(ids(due(&mut asm, t0 + 2 * MS)), [(4, 7)]);
            let answers = [4, 5, 6, 7].map(|id| sent_again(&first, id));
            feed(&mut asm, &answers, t0 + 3 * MS);
            // Their next request would be due at 42 ms.
            assert!((3..49).all(|ms| due(&mut asm, t0 + ms * MS).is_empty()));
            if block_ends {
                assert!(feed(&mut asm, &first[11..], t0 + 49 * MS).is_empty());
                assert_eq!(ids(due(&mut asm, t0 + 51 * MS)), [(4, 7), (10, 10)]);
            } else {
                assert_eq!(feed(&mut asm, &first[10..], t0 + 49 * MS).len(), 1);
            }
        }
    }

    /// A camera may answer with a packet without data. It is not held back, and the packet is
    /// asked for once more.
    #[test]
    fn an_empty_answer_is_not_held_back() {
        let first = ten_packets(5);
        let (mut asm, _) = resend_assembler();
        let t0 = Instant::now();
        feed(&mut asm, &first[..4], t0);
        feed(&mut asm, &first[5..=9], t0);
        assert_eq!(due(&mut asm, t0 + 2 * MS).len(), 1);
        let mut empty = first.clone();
        empty[4] = emptied(&first[4], 4);
        feed(&mut asm, &[sent_again(&empty, 4)], t0 + 3 * MS);
        assert!(asm.held_back.is_empty());
        let asked = due(&mut asm, t0 + 22 * MS);
        assert_eq!((asked.len(), asked[0].first, asked[0].last), (1, 4, 4));
    }

    /// Where the application has turned resend off since, an answer that still comes is used
    /// at once: no other would come.
    #[test]
    fn nothing_is_held_back_once_resend_is_off() {
        let first = ten_packets(5);
        let (mut asm, _) = resend_assembler();
        let t0 = Instant::now();
        feed(&mut asm, &first[..4], t0);
        feed(&mut asm, &first[5..=10], t0);
        let mut config = asm.config();
        config.resend.enabled = false;
        asm.set_config(config);
        feed(&mut asm, &[sent_again(&first, 4)], t0 + 3 * MS);
        assert_eq!(feed(&mut asm, &first[11..], t0 + 3 * MS).len(), 1);
    }

    /// If the packet itself comes while another copy of it is held back, that one is taken.
    #[test]
    fn a_first_copy_is_better_than_one_sent_again() {
        let first = &ten_packets(5);
        let (mut asm, _) = resend_assembler();
        let t0 = Instant::now();
        feed(&mut asm, &first[..9], t0);
        feed(&mut asm, &first[10..=10], t0);
        feed(&mut asm, &[spoiled(first, 9)], t0);
        assert!(feed(&mut asm, &first[9..10], t0).is_empty());
        let out = feed(&mut asm, &first[11..], t0);
        assert_eq!((out.len(), out[0].status), (1, FrameStatus::Complete));
        assert!(out[0].payload.as_ref() == ten_packets_of_pixels());
    }

    /// Another sender may keep the socket from ever running empty, so that nothing settles
    /// what is held back. The block closes all the same.
    #[test]
    fn a_held_back_packet_does_not_keep_a_block_open() {
        let first = &ten_packets(5);
        let (mut asm, _) = resend_assembler();
        let t0 = Instant::now();
        feed(&mut asm, &first[..4], t0);
        feed(&mut asm, &first[5..=10], t0);
        let mut out = Vec::new();
        let closed = (1..=200).find(|ms| {
            if *ms == 80 {
                feed(&mut asm, &[sent_again(first, 4)], t0 + 80 * MS);
            }
            asm.poll(t0 + *ms * MS, &mut out);
            due(&mut asm, t0 + *ms * MS);
            !out.is_empty()
        });
        // It is the last packet that came.
        let timeout = 80 * MS + DEFAULT_BLOCK_TIMEOUT;
        assert_eq!(closed.map(|ms| ms * MS), Some(timeout));
        assert_eq!(out[0].status, FrameStatus::TrailerMissing);
    }

    /// What was held back is older than the packet that proved it good. The timeout counts
    /// from that one.
    #[test]
    fn a_packet_that_was_held_back_does_not_set_the_clock_back() {
        let first = &ten_packets(5);
        let (mut asm, _) = resend_assembler();
        let t0 = Instant::now();
        feed(&mut asm, &first[..4], t0);
        feed(&mut asm, &first[5..9], t0);
        feed(&mut asm, &[sent_again(first, 4)], t0 + MS);
        feed(&mut asm, &first[9..=9], t0 + 4 * MS);
        assert!(has(&asm, 4));
        let end = t0 + 4 * MS + DEFAULT_BLOCK_TIMEOUT;
        assert!(poll(&mut asm, end - MS).is_empty());
        assert_eq!(poll(&mut asm, end).len(), 1);
    }

    /// Of several packets sent again in a row only the first eight are held back, each once:
    /// later ones were always good. A new packet starts the count again.
    #[test]
    fn only_the_first_of_a_run_are_held_back() {
        let first = &ten_packets(5);
        let (mut asm, stats) = resend_assembler();
        let t0 = Instant::now();
        feed(&mut asm, &first[..1], t0);
        feed(&mut asm, &first[9..=9], t0);
        let run = [1, 2, 2, 2, 2, 4, 5, 6, 7].map(|id| sent_again(first, id));
        feed(&mut asm, &run, t0);
        let placed = |asm: &Assembler| (1..=10).filter(|id| has(asm, *id)).collect::<Vec<_>>();
        assert_eq!(placed(&asm), [7, 9]);
        assert_eq!(stats.snapshot().packets_duplicate, 3);
        feed(&mut asm, &first[10..=10], t0);
        assert_eq!(placed(&asm), [1, 2, 4, 5, 6, 7, 9, 10]);
        feed(&mut asm, &[sent_again(first, 3)], t0);
        assert!(!has(&asm, 3));
    }

    /// The camera's "no longer available" is a bare header, here in the
    /// trailer's format. It closes that packet and is not the frame's status.
    #[test]
    fn an_unavailable_answer_closes_the_packet_not_the_frame() {
        let (mut asm, stats) = resend_assembler();
        let datagrams = block_datagrams(&spec(5, 64, 32), &image(2048, 32));
        let t0 = Instant::now();
        let rest: Vec<Datagram> = datagrams
            .iter()
            .filter(|d| d.packet_id != 2)
            .cloned()
            .collect();
        feed(&mut asm, &rest, t0);
        assert_eq!(due(&mut asm, t0 + 2 * MS).len(), 1);
        let bare = Datagram {
            block_id: 5,
            packet_id: 2,
            kind: PacketKind::Trailer,
            bytes: vec![0x80, 0x0C, 0x00, 0x05, 0x02, 0x00, 0x00, 0x02],
        };
        assert!(feed(&mut asm, &[bare], t0 + 3 * MS).is_empty());
        assert!(due(&mut asm, t0 + 30 * MS).is_empty(), "not asked again");
        let out = poll(&mut asm, t0 + Duration::from_secs(1));
        assert_eq!(
            out[0].status,
            FrameStatus::Incomplete { missing_packets: 1 }
        );
        let snap = stats.snapshot();
        assert_eq!(snap.resend_unavailable, 1);
        assert_eq!(snap.packets_ignored_error_status, 1);
    }

    /// "Not yet available" and "temporarily unavailable" leave the range to
    /// its retries.
    #[test]
    fn a_transient_answer_leaves_the_range_to_its_retries() {
        let (mut asm, stats) = resend_assembler();
        let datagrams = block_datagrams(&spec(5, 64, 32), &image(2048, 33));
        let t0 = Instant::now();
        let rest: Vec<Datagram> = datagrams
            .iter()
            .filter(|d| d.packet_id != 2)
            .cloned()
            .collect();
        feed(&mut asm, &rest, t0);
        assert_eq!(due(&mut asm, t0 + 2 * MS).len(), 1);
        let bare = Datagram {
            block_id: 5,
            packet_id: 2,
            kind: PacketKind::Payload,
            bytes: vec![0x80, 0x14, 0x00, 0x05, 0x03, 0x00, 0x00, 0x02],
        };
        feed(&mut asm, &[bare], t0 + 3 * MS);
        assert_eq!(due(&mut asm, t0 + 22 * MS).len(), 1, "asked again");
        assert_eq!(stats.snapshot().resend_unavailable, 0);
    }

    /// A short packet is not asked for again: the camera would send the same
    /// bytes.
    #[test]
    fn a_short_packet_is_not_asked_for_again() {
        let (mut asm, stats) = resend_assembler();
        let mut s = spec(1, 64, 32);
        s.packet_size = 500;
        let t0 = Instant::now();
        feed(&mut asm, &block_datagrams(&s, &image(2048, 34)), t0);
        assert!(due(&mut asm, t0 + 10 * MS).is_empty());
        assert_eq!(stats.snapshot().resend_requested, 0);
    }

    /// A trailer claiming four billion packets allocates and counts nothing on
    /// that say-so; the block closes incomplete on the timeout.
    #[test]
    fn an_absurd_trailer_packet_count_is_bounded() {
        let (mut asm, stats) = assembler();
        let mut s = spec(1, 64, 32);
        s.extended_ids = true;
        let mut datagrams = block_datagrams(&s, &image(2048, 21));
        let trailer = datagrams.last_mut().unwrap();
        trailer.bytes[16..20].copy_from_slice(&u32::MAX.to_be_bytes());
        let t0 = Instant::now();
        assert!(feed(&mut asm, &datagrams, t0).is_empty());
        let out = poll(&mut asm, t0 + Duration::from_secs(1));
        assert!(matches!(out[0].status, FrameStatus::Incomplete { .. }));
        assert!(stats.snapshot().packets_missing > 1 << 31);
    }

    #[test]
    fn a_trailer_error_status_is_reported_as_the_frame_status() {
        let (mut asm, _) = assembler();
        let mut s = spec(1, 64, 32);
        s.trailer_status = 0x8015;
        let out = feed(
            &mut asm,
            &block_datagrams(&s, &image(2048, 18)),
            Instant::now(),
        );
        assert_eq!(
            out[0].status,
            FrameStatus::DeviceStatus(GigeStatus::Overflow)
        );
    }

    #[test]
    fn a_data_packet_with_an_error_status_is_ignored() {
        let (mut asm, stats) = assembler();
        let mut datagrams = block_datagrams(&spec(1, 64, 32), &image(2048, 19));
        datagrams[2].bytes[0] = 0x80;
        datagrams[2].bytes[1] = 0x0C; // PACKET_UNAVAILABLE
        let out = feed(&mut asm, &datagrams, Instant::now());
        assert!(out.is_empty());
        assert_eq!(stats.snapshot().packets_ignored_error_status, 1);
        let out = poll(&mut asm, Instant::now() + Duration::from_secs(1));
        assert_eq!(
            out[0].status,
            FrameStatus::Incomplete { missing_packets: 1 }
        );
    }

    /// TC-05: a block of another payload type is counted, not silently lost.
    #[test]
    fn an_unsupported_payload_type_is_counted() {
        let (mut asm, stats) = assembler();
        let mut s = spec(1, 64, 32);
        s.payload_type = 0x0003; // file
        let out = feed(
            &mut asm,
            &block_datagrams(&s, &image(2048, 20)),
            Instant::now(),
        );
        assert!(out.is_empty());
        let snap = stats.snapshot();
        assert_eq!(snap.frames_unsupported, 1);
        // The leader and four data packets; the trailer closes the block.
        assert_eq!(snap.packets_ignored_unsupported, 5, "{snap:?}");
    }

    #[test]
    fn a_datagram_that_is_not_gvsp_is_counted() {
        let (mut asm, stats) = assembler();
        feed(
            &mut asm,
            &[Datagram {
                block_id: 0,
                packet_id: 0,
                kind: PacketKind::Payload,
                bytes: vec![1, 2, 3],
            }],
            Instant::now(),
        );
        assert_eq!(stats.snapshot().packets_ignored_malformed, 1);
    }

    /// Property: any permutation of a block's datagrams, with repeats, yields
    /// the original bytes; with losses, an incomplete block whose received
    /// bytes are still in place. Seeded, so a failure names its case.
    #[test]
    fn any_order_with_repeats_and_losses_reassembles_what_arrived() {
        for seed in 0..400u64 {
            let mut rng = fastrand::Rng::with_seed(seed);
            let width = rng.u32(1..200);
            let height = rng.u32(1..24);
            let packet_size = rng.u32(64..700);
            let extended_ids = rng.bool();
            let mut s = BlockSpec::image(rng.u64(1..1 << 40), width, height, MONO8, packet_size);
            s.extended_ids = extended_ids;
            if !extended_ids {
                s.block_id = rng.u64(1..65536);
            }
            let stride = s.payload_stride();
            let img = image((width * height) as usize, seed as u32);
            let mut datagrams = block_datagrams(&s, &img);

            let lose = rng.u8(..4) == 0;
            let mut lost: Vec<u32> = Vec::new();
            if lose {
                let victim = rng.usize(..datagrams.len());
                lost.push(datagrams[victim].packet_id);
                datagrams.remove(victim);
            }
            let repeats = rng.usize(..4);
            for _ in 0..repeats {
                let copy = datagrams[rng.usize(..datagrams.len())].clone();
                datagrams.push(copy);
            }
            rng.shuffle(&mut datagrams);

            let stats = StreamStatsAccumulator::new();
            let mut asm = Assembler::new(AssemblyConfig::new(packet_size), stats.clone());
            let t0 = Instant::now();
            let mut out = feed(&mut asm, &datagrams, t0);
            out.extend(poll(&mut asm, t0 + Duration::from_secs(1)));
            let case = format!(
                "seed {seed}: {width}x{height} at {packet_size}, extended {extended_ids}, lost {lost:?}"
            );
            assert_eq!(out.len(), 1, "{case}");
            let block = &out[0];
            let snap = stats.snapshot();
            assert_eq!(
                snap.packets_duplicate + snap.packets_ignored_late,
                repeats as u64,
                "{case}: every repeat is counted once"
            );
            if lost.is_empty() {
                assert_eq!(block.status, FrameStatus::Complete, "{case}");
                assert!(block.payload.as_ref() == img.as_slice(), "{case}");
                continue;
            }
            assert!(!block.status.is_complete(), "{case}: {:?}", block.status);
            for d in datagrams.iter().filter(|d| d.kind == PacketKind::Payload) {
                let start = (d.packet_id as usize - 1) * stride;
                let end = (start + stride).min(img.len());
                assert_eq!(&block.payload[start..end], &img[start..end], "{case}");
            }
        }
    }

    /// The same, across several blocks at once: whatever the interleaving,
    /// every block leaves once, in order, intact.
    #[test]
    fn shuffled_neighbouring_blocks_all_complete_in_order() {
        for seed in 0..100u64 {
            let mut rng = fastrand::Rng::with_seed(seed);
            let first = rng.u64(1..65000);
            let images: Vec<Vec<u8>> = (0..3)
                .map(|i| image(40 * 30, (seed * 3 + i) as u32))
                .collect();
            let mut datagrams: Vec<Datagram> = (0..3)
                .flat_map(|i| block_datagrams(&spec(first + i as u64, 40, 30), &images[i]))
                .collect();
            // Shuffle within a window, so the first packet of each block still
            // precedes the others' — as on a wire, where reordering is local.
            for chunk in datagrams.chunks_mut(4) {
                rng.shuffle(chunk);
            }
            let (mut asm, _) = assembler();
            let t0 = Instant::now();
            let mut out = feed(&mut asm, &datagrams, t0);
            out.extend(poll(&mut asm, t0 + Duration::from_secs(1)));
            let ids: Vec<u64> = out.iter().map(|b| b.block_id).collect();
            let complete = out.iter().filter(|b| b.status.is_complete()).count();
            assert_eq!(complete, out.len(), "seed {seed}: {ids:?}");
            for b in &out {
                let i = (b.block_id - first) as usize;
                assert!(b.payload.as_ref() == images[i].as_slice(), "seed {seed}");
            }
            assert!(ids.windows(2).all(|w| w[0] < w[1]), "seed {seed}: {ids:?}");
        }
    }

    /// A block of `count` full data packets.
    fn block_of(id: u64, count: u32) -> Vec<Datagram> {
        let stride = payload_stride(PACKET_SIZE, GVSP_HEADER_SIZE);
        let pixels = image(count as usize * stride, 80 + id as u32);
        block_datagrams(&spec(id, stride as u32, count), &pixels)
    }

    /// The same with an empty data packet before the trailer.
    fn ending_empty(mut datagrams: Vec<Datagram>) -> Vec<Datagram> {
        let at = datagrams.len() - 1;
        renumber_trailer(&mut datagrams, at as u32 + 1);
        let mut empty = datagrams[at - 1].clone();
        empty.packet_id = at as u32;
        empty.bytes.truncate(GVSP_HEADER_SIZE);
        empty.bytes[5..8].copy_from_slice(&(at as u32).to_be_bytes()[1..]);
        datagrams.insert(at, empty);
        datagrams
    }

    /// A patient assembler that is told the image of [`block_of`] with `count` packets.
    fn told_assembler(count: u32) -> Assembler {
        let mut asm = patient_assembler(1.0);
        let mut config = asm.config();
        config.image = Some(LeaderInfo {
            timestamp: None,
            pixel_format: MONO8,
            width: payload_stride(PACKET_SIZE, GVSP_HEADER_SIZE) as u32,
            height: count,
            padding_x: 0,
        });
        asm.set_config(config);
        asm
    }

    /// Where the caller has said what every block holds, a lost leader is no loss, and it
    /// is never asked for. What was lost with it is.
    #[test]
    fn a_told_image_is_whole_without_its_leader() {
        let datagrams = block_of(5, 40);
        for lost in [1, 4] {
            let mut asm = told_assembler(40);
            let t0 = Instant::now();
            let mut out = feed(&mut asm, &datagrams[lost..], t0);
            let asked: Vec<_> = (0..200)
                .flat_map(|ms| due(&mut asm, t0 + ms * MS))
                .collect();
            if lost == 1 {
                assert_eq!((out.len(), asked.len()), (1, 0));
            } else {
                assert!(out.is_empty() && !asked.is_empty());
                let ids = |r: &ResendRequest| (r.block_id, r.first, r.last);
                assert!(asked.iter().all(|r| ids(r) == (5, 1, 3)), "{asked:?}");
                out = feed(&mut asm, &datagrams[1..4], t0 + 200 * MS);
            }
            let block = &out[0];
            assert_eq!(block.status, FrameStatus::Complete);
            assert_eq!(block.leader, asm.config().image);
            assert_eq!(block.payload_type, 1);
            assert_eq!(block.payload, image(40 * 540, 85));
            // A leader that was only slow belongs to nothing any more.
            assert!(feed(&mut asm, &datagrams[..1], t0 + 201 * MS).is_empty());
            assert_eq!(asm.in_flight(), 0);
        }
        // The image also says where the block ends, so a lost trailer is asked for, whatever
        // `PayloadSize` says. It is all that is missing.
        for payload_size in [None, Some(46 * 540)] {
            let (mut asm, t0) = (told_assembler(40), Instant::now());
            let mut config = asm.config();
            config.payload_size = payload_size;
            asm.set_config(config);
            feed(&mut asm, &datagrams[1..41], t0);
            let asked: Vec<_> = (0..20).flat_map(|ms| due(&mut asm, t0 + ms * MS)).collect();
            assert!(!asked.is_empty() && asked.iter().all(|r| (r.first, r.last) == (41, 41)));
            let out: Vec<_> = (20..2_000)
                .flat_map(|ms| {
                    due(&mut asm, t0 + ms * MS);
                    poll(&mut asm, t0 + ms * MS)
                })
                .collect();
            assert_eq!((out.len(), out[0].status), (1, FrameStatus::TrailerMissing));
            assert_eq!(out[0].expected_size, payload_size.or(Some(40 * 540)));
            assert_eq!(asm.stats.snapshot().packets_missing, 1);
        }
    }

    /// What the leader's size proves, the told one does too: that the data ended before an
    /// empty packet (SR-35), and that a trailer whose id is too low leaves some out (SR-36).
    #[test]
    fn a_told_image_says_how_many_packets_there_are() {
        // 0: the trailer does not say the height.
        for size_y in [40, 0] {
            let (mut asm, t0) = (told_assembler(40), Instant::now());
            let out = feed(&mut asm, &ending_empty(block_of(5, 40))[1..], t0);
            assert_eq!((out.len(), out[0].status), (1, FrameStatus::Complete));
            let mut spec = spec(6, 540, 40);
            spec.size_y = size_y;
            let mut sixth = block_datagrams(&spec, &image(40 * 540, 6));
            renumber_trailer(&mut sixth, 38);
            // The last packet has come, two before it have not.
            feed(&mut asm, &sixth[1..38], t0);
            assert!(feed(&mut asm, &sixth[40..], t0).is_empty(), "{size_y}");
            let asked: Vec<_> = (0..20).flat_map(|ms| due(&mut asm, t0 + ms * MS)).collect();
            assert!(!asked.is_empty() && asked.iter().all(|r| (r.first, r.last) == (38, 39)));
            let out = feed(&mut asm, &sixth[38..40], t0 + 20 * MS);
            assert_eq!((out.len(), out[0].status), (1, FrameStatus::Complete));
            assert_eq!(out[0].payload, image(40 * 540, 6));
        }
    }

    /// A block that comes with its leader keeps what that says, and one that stays without
    /// data lacks only these.
    #[test]
    fn a_told_image_changes_nothing_where_the_leader_comes() {
        let stride = payload_stride(PACKET_SIZE, GVSP_HEADER_SIZE) as u32;
        let mut spec = spec(5, stride, 3);
        spec.timestamp = 77;
        for datagrams in every_order(&block_datagrams(&spec, &image(3 * 540, 1))) {
            let mut asm = told_assembler(3);
            let out = feed(&mut asm, &datagrams, Instant::now());
            assert_eq!((out.len(), out[0].status), (1, FrameStatus::Complete));
            let last = datagrams.last().expect("five datagrams").packet_id;
            let timestamp = out[0].leader.and_then(|leader| leader.timestamp);
            assert_eq!(timestamp, (last != 0).then_some(77));
        }
        let mut asm = told_assembler(40);
        let mut config = asm.config();
        config.resend.enabled = false;
        asm.set_config(config);
        let (mut datagrams, t0) = (block_of(5, 40), Instant::now());
        datagrams.remove(7);
        feed(&mut asm, &datagrams[1..], t0);
        let out = poll(&mut asm, t0 + DEFAULT_BLOCK_TIMEOUT);
        let lacks_one = FrameStatus::Incomplete { missing_packets: 1 };
        assert_eq!((out.len(), out[0].status), (1, lacks_one));
        assert_eq!(out[0].leader, asm.config().image);
    }

    /// Without its leader, a block that is not just the told image stays incomplete.
    #[test]
    fn a_block_that_is_not_the_told_image_needs_its_leader() {
        let chunks = |spec: &mut BlockSpec| spec.payload_type = 0x4001;
        let (narrow, wide) = (
            |spec: &mut BlockSpec| spec.size_y = 80,
            |spec: &mut BlockSpec| spec.size_y = 20,
        );
        let (no_lines, cut_short) = (
            |spec: &mut BlockSpec| spec.size_y = 0,
            |spec: &mut BlockSpec| spec.size_y = 30,
        );
        let same = |_: &mut BlockSpec| {};
        let stride = payload_stride(PACKET_SIZE, GVSP_HEADER_SIZE);
        for (case, bytes, edit) in [
            ("just that", 40 * stride, &same as &dyn Fn(&mut BlockSpec)),
            ("just that, its lines not said", 40 * stride, &no_lines),
            ("cut short", 30 * stride, &cut_short),
            ("a line more", 41 * stride, &same),
            ("a line less", 39 * stride, &same),
            ("a byte less", 40 * stride - 1, &same),
            ("half as wide, twice as high", 40 * stride, &narrow),
            ("twice as wide, half as high", 40 * stride, &wide),
            ("chunks", 40 * stride, &chunks),
        ] {
            let mut asm = told_assembler(40);
            let mut spec = spec(5, stride as u32, 40);
            edit(&mut spec);
            let (datagrams, t0) = (block_datagrams(&spec, &image(bytes, 1)), Instant::now());
            let mut out = feed(&mut asm, &datagrams[1..], t0);
            assert_eq!(out.len(), usize::from(case.starts_with("just")), "{case}");
            for ms in 0..2_000 {
                let asked = due(&mut asm, t0 + ms * MS);
                assert!(asked.iter().all(|r| r.first > 0), "{case}: {asked:?}");
                out.extend(poll(&mut asm, t0 + ms * MS));
            }
            let status = match case.starts_with("just") {
                true => FrameStatus::Complete,
                false => FrameStatus::Incomplete { missing_packets: 1 },
            };
            assert_eq!((out.len(), out[0].status), (1, status), "{case}");
        }
        // One that is, whose trailer reports an error, lacks nothing.
        let (mut asm, stats) = resend_assembler();
        asm.set_config(told_assembler(40).config());
        let mut spec = spec(5, stride as u32, 40);
        spec.trailer_status = 0x8FFF;
        let datagrams = block_datagrams(&spec, &image(40 * stride, 1));
        let out = feed(&mut asm, &datagrams[1..], Instant::now());
        assert!(matches!(out[0].status, FrameStatus::DeviceStatus(_)));
        assert_eq!(stats.snapshot().packets_missing, 0);
    }

    /// The Manta G-125B rounds up the bytes of a packed image, not of each line. PFNC packs
    /// the pixels in groups.
    #[test]
    fn a_told_image_may_end_in_the_middle_of_a_packed_line() {
        for (width, height, bytes, whole) in [
            (1291, 963, 1_864_849, 0),
            (1291, 963, 1_864_850, 1),
            (1291, 963, 1_865_331, 1),
            (1291, 963, 1_865_332, 0),
            (1291, 963, 1_864_851, 1),
            (1291, 963, 1_864_852, 0),
            // Two pixels in three bytes: 360 pairs, and one pixel in two bytes or three.
            (721, 1, 1_081, 0),
            (721, 1, 1_082, 1),
            (721, 1, 1_083, 1),
            (721, 1, 1_084, 0),
        ] {
            let mut spec = spec(1, width, height);
            spec.pixel_format = MONO12_PACKED;
            let (mut asm, _) = resend_assembler();
            let mut config = asm.config();
            config.image = Some(LeaderInfo {
                timestamp: None,
                pixel_format: MONO12_PACKED,
                width,
                height,
                padding_x: 0,
            });
            asm.set_config(config);
            let datagrams = block_datagrams(&spec, &image(bytes, 63));
            let out = feed(&mut asm, &datagrams[1..], Instant::now());
            assert_eq!(out.len(), whole, "{width} x {height}: {bytes}");
        }
    }

    /// The told image gives a buffer no more room than a leader does.
    #[test]
    fn a_told_image_does_not_get_any_amount_of_memory() {
        let (mut asm, mut config) = (told_assembler(40), told_assembler(40).config());
        config.image = config.image.map(|image| LeaderInfo {
            width: u32::MAX,
            height: u32::MAX,
            ..image
        });
        asm.set_config(config);
        assert!(feed(&mut asm, &block_of(5, 40)[1..2], Instant::now()).is_empty());
        assert_eq!(asm.in_flight[0].buffer.len(), ESTIMATE_CAP);
        assert!(asm.in_flight[0].announced > ESTIMATE_CAP);
    }

    /// Once a leader says something else than the caller, nobody knows what a block without
    /// one holds, though it may have the right size. Blocks in flight are no exception.
    #[test]
    fn a_leader_that_says_something_else_ends_the_told_image() {
        let stride = payload_stride(PACKET_SIZE, GVSP_HEADER_SIZE);
        let other_format = |spec: &mut BlockSpec| spec.pixel_format = 0x0108_0009;
        let chunks = |spec: &mut BlockSpec| spec.payload_type = 0x4001;
        let only_chunks = |spec: &mut BlockSpec| spec.payload_type = 0x0004;
        let a_file = |spec: &mut BlockSpec| spec.payload_type = 0x0003;
        let padding = |spec: &mut BlockSpec| spec.padding_x = 4;
        for (case, edit) in [
            ("another format", &other_format as &dyn Fn(&mut BlockSpec)),
            ("bytes after every line", &padding),
            ("chunks behind the image", &chunks),
            ("nothing but chunks", &only_chunks),
            ("a file", &a_file),
        ] {
            let (mut asm, t0) = (told_assembler(40), Instant::now());
            // Block 5 lacks its leader and packet 7.
            let mut fifth = block_of(5, 40);
            let seventh = fifth.remove(7);
            assert!(feed(&mut asm, &fifth[1..], t0).is_empty());
            let mut other = spec(6, stride as u32, 40);
            edit(&mut other);
            feed(
                &mut asm,
                &block_datagrams(&other, &image(40 * stride, 9)),
                t0,
            );
            assert!(feed(&mut asm, &[seventh], t0).is_empty(), "{case}");
            assert!(feed(&mut asm, &block_of(7, 40)[1..], t0).is_empty());
            let mut out = Vec::new();
            for ms in 0..2_000 {
                due(&mut asm, t0 + ms * MS);
                out.extend(poll(&mut asm, t0 + ms * MS));
            }
            let whole = |block: &&AssembledBlock| block.status.is_complete();
            let whole: Vec<_> = out.iter().filter(whole).map(|b| b.block_id).collect();
            assert!(whole.iter().all(|id| *id == 6), "{case}: {whole:?}");
        }
    }

    /// Such a leader may come late: when its block was whole by the told image and waits for
    /// an older one, or has left already.
    #[test]
    fn a_leader_that_comes_late_ends_the_told_image_too() {
        for waits in [true, false] {
            let (mut asm, t0) = (told_assembler(40), Instant::now());
            let mut other = spec(6, 540, 40);
            other.pixel_format = 0x0108_0009;
            let sixth = block_datagrams(&other, &image(40 * 540, 9));
            let mut fifth = block_of(5, 40);
            let seventh = fifth.remove(7);
            if waits {
                feed(&mut asm, &fifth, t0);
            }
            assert_eq!(feed(&mut asm, &sixth[1..], t0).is_empty(), waits);
            assert!(feed(&mut asm, &sixth[..1], t0).is_empty());
            if waits {
                let out = feed(&mut asm, &[seventh], t0);
                let formats = out.iter().map(|b| b.leader.map(|l| l.pixel_format));
                let formats: Vec<_> = formats.collect();
                assert_eq!(formats, [Some(MONO8), Some(0x0108_0009)]);
            }
            assert!(
                feed(&mut asm, &block_of(7, 40)[1..], t0).is_empty(),
                "{waits}"
            );
        }
    }

    /// The block with the leader that says something else is asked for as any other: up to
    /// `PayloadSize`, which counts the chunks.
    #[test]
    fn the_end_of_a_block_with_chunks_is_asked_for_whatever_was_told() {
        for payload_type in [0x0004, 0x4001] {
            let (mut asm, t0) = (told_assembler(40), Instant::now());
            let mut config = asm.config();
            config.payload_size = Some(46 * 540);
            asm.set_config(config);
            let mut spec = spec(5, 540, 40);
            spec.payload_type = payload_type;
            let datagrams = block_datagrams(&spec, &image(46 * 540, 3));
            assert_eq!(datagrams.len(), 48);
            feed(&mut asm, &datagrams[..45], t0);
            let asked = (0..80).flat_map(|ms| due(&mut asm, t0 + ms * MS));
            let asked: Vec<_> = asked.map(|r| (r.first, r.last)).collect();
            assert_eq!(asked.first(), Some(&(45, 47)), "{payload_type:#x}");
        }
    }

    /// Blocks in flight go on as in a stream that was told nothing, whatever they lack.
    #[test]
    fn a_wrong_image_leaves_no_trace() {
        let run = |told: Option<u32>, lines: u32, lost: u32, leader_comes: bool| {
            let mut asm = told.map_or_else(|| patient_assembler(1.0), told_assembler);
            let mut config = asm.config();
            config.resend.enabled = false;
            asm.set_config(config);
            let mut fifth = ending_empty(block_of(5, lines));
            let leader = fifth.remove(0);
            fifth.retain(|datagram| datagram.packet_id != lost);
            let t0 = Instant::now();
            let mut out = feed(&mut asm, &fifth, t0);
            out.extend(feed(&mut asm, &block_of(6, 30)[..1], t0));
            if leader_comes {
                out.extend(feed(&mut asm, &[leader], t0));
            }
            out.extend(poll(&mut asm, t0 + DEFAULT_BLOCK_TIMEOUT));
            let seen = |b: &AssembledBlock| {
                let size = (b.expected_size, b.trailer_size_y);
                (b.block_id, b.status, b.leader, size, b.payload.clone())
            };
            let out: Vec<_> = out.iter().map(seen).collect();
            (out, asm.stats.snapshot().packets_missing)
        };
        for (lines, told) in [(40, 80), (40, 20), (40, 41)] {
            for lost in [0, 7, 39, 40, 41, 42] {
                for leader_comes in [true, false] {
                    let (told_wrong, never_told) = (
                        run(Some(told), lines, lost, leader_comes),
                        run(None, lines, lost, leader_comes),
                    );
                    assert_eq!(told_wrong, never_told, "{told}, {lost}, {leader_comes}");
                }
            }
        }
    }

    /// The leader of a block in flight may itself come late and say that the image is larger.
    /// The rest is then asked for, and nothing twice.
    #[test]
    fn a_late_leader_says_how_many_packets_are_missing() {
        let (mut asm, t0) = (told_assembler(40), Instant::now());
        // Two packets a line, and a trailer whose id is too low.
        let pixels = image(80 * 540, 3);
        let mut datagrams = block_datagrams(&spec(5, 1080, 40), &pixels);
        renumber_trailer(&mut datagrams, 38);
        feed(&mut asm, &datagrams[1..38], t0);
        feed(&mut asm, &datagrams[81..], t0);
        feed(&mut asm, &datagrams[..1], t0 + MS);
        let asked = (1..10).flat_map(|ms| due(&mut asm, t0 + ms * MS));
        let asked: Vec<_> = asked.map(|r| (r.first, r.last)).collect();
        assert_eq!(asked, [(38, 80)]);
        let out = feed(&mut asm, &datagrams[38..81], t0 + 10 * MS);
        assert_eq!((out.len(), out[0].status), (1, FrameStatus::Complete));
        assert_eq!(out[0].payload, pixels);
    }

    /// Nor is anything asked for by its size.
    #[test]
    fn nothing_is_asked_for_by_the_size_of_a_wrong_image() {
        // Neither the leader nor the trailer of block 5 comes; or only its trailer, and the
        // image is told to be twice as wide.
        for (sent, width, height) in [(1..41, 540, 80), (1..42, 1080, 40)] {
            let (mut asm, t0) = (told_assembler(80), Instant::now());
            let mut config = asm.config();
            config.image = config.image.map(|told| LeaderInfo {
                width,
                height,
                ..told
            });
            asm.set_config(config);
            feed(&mut asm, &block_of(5, 40)[sent], t0);
            feed(&mut asm, &block_of(6, 30)[..1], t0);
            let asked: Vec<_> = (0..80).flat_map(|ms| due(&mut asm, t0 + ms * MS)).collect();
            assert!(asked.iter().all(|r| r.block_id != 5), "{width}: {asked:?}");
        }
    }

    /// A block that was complete by the told image, and waits for an older one to leave, needs
    /// its leader once that image counts for nothing.
    #[test]
    fn a_block_that_waits_needs_its_leader_once_the_told_image_ends() {
        let (mut asm, t0) = (told_assembler(40), Instant::now());
        let (mut fifth, sixth) = (block_of(5, 40), block_of(6, 40));
        let seventh = fifth.remove(7);
        let mut other = spec(7, 540, 40);
        other.pixel_format = 0x0108_0009;
        feed(&mut asm, &fifth, t0);
        assert!(feed(&mut asm, &sixth[1..], t0).is_empty());
        let other = block_datagrams(&other, &image(40 * 540, 9));
        assert!(feed(&mut asm, &other, t0).is_empty());
        let mut out = feed(&mut asm, &[seventh], t0);
        assert_eq!((out.len(), out[0].block_id), (1, 5));
        out.extend((0..2_000).flat_map(|ms| {
            due(&mut asm, t0 + ms * MS);
            poll(&mut asm, t0 + ms * MS)
        }));
        let whole: Vec<_> = out.iter().map(|b| b.status.is_complete()).collect();
        assert_eq!(whole, [true, false, true]);
    }
}
