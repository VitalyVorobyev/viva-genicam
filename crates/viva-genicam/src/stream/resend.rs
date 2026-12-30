//! Which lost packets to ask for again, and when (SR-04).
//!
//! Socket- and clock-free like the assembler that owns it: each block in
//! flight keeps a [`ResendState`], told of every packet that arrives and asked
//! on every tick which ranges are due. The receive thread turns the answer into
//! `PACKETRESEND_CMD`s.
//!
//! - **Gaps.** Packets arrive in id order on a quiet link, so a packet beyond
//!   the next one expected opens a gap: every id in between is missing. A gap
//!   is not asked for until it is [`ResendConfig::delay`] old, so a packet
//!   that was only overtaken fills it first.
//! - **The end.** Nothing in a block says that its own last packets are
//!   missing. Once the assembler takes the block to have been sent whole, what
//!   is missing of it up to the trailer is a gap too
//!   ([`ResendState::sent_through`]), if the budget covers it.
//!   What is missing beyond a trailer whose id is too low, the assembler names
//!   ([`ResendState::beyond_trailer`]).
//! - **New blocks.** The assembler does not ask for an older block's packets
//!   while a new one is younger than [`ResendConfig::delay`], or than half the
//!   time between the last two, unless its trailer is in: some cameras do not
//!   take a request well while they start a block.
//! - **Leaders.** One is asked for only while the camera should still have its block:
//!   early in the block, or after its end if the camera makes pauses between
//!   blocks. A FLIR Blackfly S that is asked for the leader of a block it no
//!   longer has stops sending. Any other packet of such a block it refuses.
//!   A camera answers one request after the other, so none is asked for early
//!   while more than a few packets are still to come. Nor while packets wait in
//!   the socket, as they may show that the camera is further on.
//! - **Ranges.** A gap is one contiguous run of missing ids and goes out as one
//!   request. A packet that arrives inside a gap splits it.
//! - **Retries.** A gap still open is asked for again every
//!   [`ResendConfig::retry_interval`], at most [`ResendConfig::max_requests`]
//!   times in all. A request that had to wait does not put off the next ones.
//! - **Budget.** A block's requests — retries included — stop once they would
//!   ask for more than [`ResendConfig::budget`] of its packets.
//! - **Dropped packets.** One that has come but may have wrong bytes is dropped, and is
//!   missing again ([`ResendState::dropped`]). The next request for it counts like any other.
//! - **Waiting requests.** The camera gets [`MAX_UNANSWERED`] requests to answer at a
//!   time, for all blocks together, and one more for every [`NO_ANSWER`] without an
//!   answer. The next ones wait for their turn ([`Unanswered`]).
//! - **Answers.** A camera that cannot resend says so with a bare GVSP header
//!   whose status names why; the final ones stop retries for the named packet
//!   (or that packet and its predecessors), preserving recoverable neighbours
//!   ([`ResendState::unavailable`]).

use std::collections::VecDeque;
use std::time::{Duration, Instant};

/// Wait this long after a gap opens before asking for it.
pub(crate) const DEFAULT_RESEND_DELAY: Duration = Duration::from_millis(2);
/// Ask again this long after a request that brought nothing.
pub(crate) const DEFAULT_RESEND_RETRY_INTERVAL: Duration = Duration::from_millis(20);
/// Requests per gap, the first included.
pub(crate) const DEFAULT_RESEND_MAX_REQUESTS: u32 = 3;
/// Share of a block's packets its requests may ask for, retries included.
pub(crate) const DEFAULT_RESEND_BUDGET: f64 = 0.25;

/// How a stream asks for lost packets.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct ResendConfig {
    /// Whether to ask at all.
    pub enabled: bool,
    /// Age a gap must reach before it is asked for.
    pub delay: Duration,
    /// Time between requests for a gap still open.
    pub retry_interval: Duration,
    /// Requests per gap, the first included.
    pub max_requests: u32,
    /// Share of a block's packets that may be asked for, retries included.
    pub budget: f64,
}

impl Default for ResendConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            delay: DEFAULT_RESEND_DELAY,
            retry_interval: DEFAULT_RESEND_RETRY_INTERVAL,
            max_requests: DEFAULT_RESEND_MAX_REQUESTS,
            budget: DEFAULT_RESEND_BUDGET,
        }
    }
}

impl ResendConfig {
    /// How many packets a block of `packets` may ask for, retries included.
    pub(super) fn allowed(&self, packets: u64) -> u64 {
        (packets as f64 * self.budget).ceil() as u64
    }
}

/// One range to ask for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ResendRequest {
    pub block_id: u64,
    pub first: u32,
    pub last: u32,
    pub extended_ids: bool,
}

/// Requests that a camera may have to answer at once. A Basler acA4024-8gm stopped
/// answering, until it was reset, when it had about 130 of them. A BFS-PGE-120S4M takes
/// about 32 and drops the rest.
pub(super) const MAX_UNANSWERED: usize = 24;

/// `PACKET_RESEND`, the status of a packet that is sent again.
pub(super) const STATUS_RESENT: u16 = 0x0100;

/// After so long without an answer one more request goes out, to see whether the camera
/// answers again.
const NO_ANSWER: Duration = Duration::from_millis(50);

/// Requests on the list of [`Unanswered`] at most. A camera that answers none for good
/// would make it grow without end.
const LONGEST_LIST: usize = 4 * MAX_UNANSWERED;

/// The requests that the camera still has to answer, in the order they were sent.
///
/// The cameras tried so far, two Blackfly S models and an acA4024-8gm, answer them in
/// that order. So an answer to one of them, a refusal too, shows that the camera is done
/// with those before, whether their answers came or were lost.
///
/// Some cameras mark the packets they send again (`PACKET_RESEND`, a Blackfly S does),
/// others do not. Where none is marked, any packet that was asked for passes for an
/// answer, also one that is only late.
#[derive(Debug, Default)]
pub(super) struct Unanswered {
    requests: VecDeque<ResendRequest>,
    /// The camera has marked a packet.
    marks: bool,
    /// When the last answer came, or the first of these requests or the last one over
    /// [`MAX_UNANSWERED`] was sent.
    since: Option<Instant>,
}

impl Unanswered {
    /// Whether the next request has to wait at `now`.
    fn is_full(&self, now: Instant) -> bool {
        let answers = |since| now.saturating_duration_since(since) < NO_ANSWER;
        self.requests.len() >= MAX_UNANSWERED && self.since.is_some_and(answers)
    }

    /// `request` goes out at `now`.
    fn sent(&mut self, request: ResendRequest, now: Instant) {
        if self.requests.is_empty() || self.requests.len() >= MAX_UNANSWERED {
            self.since = Some(now);
        }
        if self.requests.len() >= LONGEST_LIST {
            self.requests.pop_front();
        }
        self.requests.push_back(request);
    }

    /// Packet `id` of block `block_id` came at `now`, or the camera's word that it cannot
    /// send it. `status` is the packet's.
    pub(super) fn came(&mut self, block_id: u64, id: u32, status: u16, now: Instant) {
        self.marks |= status == STATUS_RESENT;
        if status == 0 && self.marks {
            return;
        }
        let asks_for =
            |r: &ResendRequest| r.block_id == block_id && (r.first..=r.last).contains(&id);
        if let Some(at) = self.requests.iter().position(asks_for) {
            // One for several packets is answered with the last of them.
            let done = at + usize::from(self.requests[at].last == id);
            self.requests.drain(..done);
            self.since = Some(now);
        }
    }
}

/// The leader's packet id.
const LEADER: u32 = 0;

/// A run of missing packet ids.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Gap {
    first: u32,
    last: u32,
    /// Requests sent for it so far.
    requests: u32,
    /// When to ask next; `None` once it has been asked for as often as allowed.
    due: Option<Instant>,
    /// How long the last request may take to be answered: as long as until another
    /// one would follow.
    awaited_until: Option<Instant>,
    /// Set once a request has had to wait for its turn ([`Unanswered`]): when the time for
    /// all of them would have been over without that. None follows then.
    ends: Option<Instant>,
}

impl Gap {
    fn len(&self) -> u64 {
        u64::from(self.last - self.first) + 1
    }

    fn contains(&self, id: u32) -> bool {
        self.first <= id && id <= self.last
    }

    /// Whether its packets may still come: a request for them has time left to
    /// be answered, or another is to follow. None follows once the block's
    /// budget is `spent`.
    fn may_be_filled(&self, now: Instant, spent: bool) -> bool {
        let awaited = self.awaited_until.is_some_and(|until| now < until);
        awaited || (self.due.is_some() && !spent)
    }
}

/// Requests for one block, as its packets arrive.
#[derive(Debug, Default)]
pub(crate) struct ResendState {
    /// The next packet id not yet seen: every id below it arrived or is in a
    /// gap.
    frontier: u32,
    gaps: Vec<Gap>,
    /// Packets asked for, retries included, against the budget.
    asked: u64,
    /// The budget is spent: no further requests for this block.
    spent: bool,
    /// [`Self::beyond_trailer`] has opened its gaps.
    beyond_trailer: bool,
    /// The end of the block is missing and the budget does not cover it.
    end_beyond_budget: bool,
    /// See [`Self::hold_leader`].
    leader_waits: bool,
}

/// What [`ResendState::due`] did.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Due {
    /// Packets asked for the first time.
    pub newly_requested: u64,
    /// Whether this call spent the budget.
    pub budget_spent: bool,
}

/// How a camera answered a resend request it could not serve.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Answer {
    /// The packet is gone (`PACKET_UNAVAILABLE`, `PACKET_REMOVED_FROM_MEMORY`).
    Gone,
    /// The packet and every one before it are gone
    /// (`PACKET_AND_PREVIOUS_REMOVED_FROM_MEMORY`).
    GoneWithPrevious,
}

impl ResendState {
    /// Packet `id` arrived at `now`. Returns whether it had been asked for.
    pub(super) fn arrived(&mut self, id: u32, now: Instant, delay: Duration) -> bool {
        if id >= self.frontier {
            // The camera had not sent the end yet: whether the budget covers it
            // is seen when it is missing again.
            self.end_beyond_budget = false;
            if id > self.frontier {
                self.gaps.push(Gap {
                    first: self.frontier,
                    last: id - 1,
                    requests: 0,
                    due: Some(now + delay),
                    awaited_until: None,
                    ends: None,
                });
            }
            self.frontier = id.saturating_add(1);
            return false;
        }
        self.remove_packet(id).is_some_and(|gap| gap.requests > 0)
    }

    /// Whether any missing packet may still come.
    pub(super) fn may_bring_more(&self, now: Instant) -> bool {
        self.gaps
            .iter()
            .any(|gap| gap.may_be_filled(now, self.spent))
    }

    /// Remove just this missing id, preserving retry history on either side.
    fn remove_packet(&mut self, id: u32) -> Option<Gap> {
        let at = self.gaps.iter().position(|g| g.contains(id))?;
        let gap = self.gaps[at];
        match (id == gap.first, id == gap.last) {
            (true, true) => {
                self.gaps.remove(at);
            }
            (true, false) => self.gaps[at].first = id + 1,
            (false, true) => self.gaps[at].last = id - 1,
            (false, false) => {
                self.gaps[at].last = id - 1;
                self.gaps.insert(
                    at + 1,
                    Gap {
                        first: id + 1,
                        ..gap
                    },
                );
            }
        }
        Some(gap)
    }

    /// Packet `id` has come and is held back: until it is dropped, it is not asked for again.
    /// Returns whether it was missing.
    pub(super) fn held_back(&mut self, id: u32) -> bool {
        let Some(gap) = self.remove_packet(id) else {
            return false;
        };
        let at = self.gaps.partition_point(|gap| gap.last < id);
        let (first, last, due) = (id, id, None);
        self.gaps.insert(
            at,
            Gap {
                first,
                last,
                due,
                ..gap
            },
        );
        true
    }

    /// Packet `id`, which was held back, is dropped: ask for it again from `due` on, if one of
    /// its `max_requests` is left, and together with those right before it that have the same
    /// history. Never if `due` is `None`.
    pub(super) fn dropped(&mut self, id: u32, due: Option<Instant>, max_requests: u32) {
        let Some(at) = self.gaps.iter().position(|gap| gap.contains(id)) else {
            return;
        };
        let gap = &mut self.gaps[at];
        gap.due = due.filter(|_| gap.requests < max_requests);
        let gap = *gap;
        if let Some(before) = at.checked_sub(1).map(|at| &mut self.gaps[at])
            && *before
                == (Gap {
                    first: before.first,
                    last: gap.first.saturating_sub(1),
                    ..gap
                })
        {
            before.last = gap.last;
            self.gaps.remove(at);
        }
    }

    /// The block seems to have been sent whole, up to its trailer, packet
    /// `last`: what has not been seen of it is missing, and due since `due`.
    ///
    /// Not if that is more than what is left of the block's `budget`. It could
    /// not be asked for, and if the camera has only paused, the budget is
    /// needed for a packet lost later.
    pub(super) fn sent_through(&mut self, last: u32, due: Instant, now: Instant, budget: u64) {
        if last < self.frontier {
            return;
        }
        let gap = Gap {
            first: self.frontier,
            last,
            requests: 0,
            due: Some(due),
            awaited_until: None,
            ends: None,
        };
        // The gaps not asked for yet, and those due again, need their share.
        let waiting = self
            .gaps
            .iter()
            .filter(|gap| gap.due.is_some_and(|due| gap.requests == 0 || due <= now));
        let taken = self.asked + waiting.map(Gap::len).sum::<u64>();
        self.end_beyond_budget = taken + gap.len() > budget;
        if !self.end_beyond_budget {
            self.gaps.push(gap);
            self.frontier = last.saturating_add(1);
        }
    }

    /// Whether the leader, if it is missing, waits to be asked for. The packets lost
    /// with it do not.
    pub(super) fn hold_leader(&mut self, waits: bool) {
        self.leader_waits = waits;
    }

    /// Never ask for the leader again: the camera may no longer have the block. It may
    /// still come.
    pub(super) fn give_up_leader(&mut self) {
        if let Some(gap) = self.part_leader() {
            gap.due = None;
        }
    }

    /// The leader's gap, if it is missing, apart from the packets lost with it.
    fn part_leader(&mut self) -> Option<&mut Gap> {
        let at = self.gaps.iter().position(|gap| gap.first == LEADER)?;
        let gap = self.gaps[at];
        if gap.last > LEADER {
            self.gaps[at].last = LEADER;
            let first = LEADER + 1;
            self.gaps.insert(at + 1, Gap { first, ..gap });
        }
        self.gaps.get_mut(at)
    }

    /// Packets asked for that have not come yet.
    pub(super) fn waiting(&self) -> u64 {
        let asked = self.gaps.iter().filter(|gap| gap.requests > 0);
        asked.map(Gap::len).sum()
    }

    /// Whether the block's end was not asked for because of the budget, and the
    /// block has not been counted for its budget yet.
    pub(super) fn lost_to_the_budget(&self) -> bool {
        self.end_beyond_budget && !self.spent
    }

    /// The trailer, packet `id`, arrived: nothing beyond it belongs to the
    /// block.
    pub(super) fn trailer(&mut self, id: u32) {
        self.gaps.retain(|g| g.first < id);
        if let Some(last) = self.gaps.last_mut() {
            last.last = last.last.min(id.saturating_sub(1));
        }
        self.frontier = self.frontier.min(id.saturating_add(1));
    }

    /// The block goes on past its trailer, packet `trailer` (SR-36), without
    /// the packets `missing`, in ascending order: ask for them from `due` on,
    /// in the same way as any others. Only the first call opens gaps.
    pub(super) fn beyond_trailer(
        &mut self,
        trailer: u32,
        missing: impl Iterator<Item = u32>,
        due: Instant,
    ) {
        if std::mem::replace(&mut self.beyond_trailer, true) {
            return;
        }
        // An id below the frontier is in a gap already, or was answered as
        // unavailable. Only the trailer's own, which is a data packet's too,
        // passed for arrived.
        let frontier = self.frontier;
        for id in missing.filter(|id| *id == trailer || *id >= frontier) {
            match self.gaps.last_mut() {
                Some(gap) if gap.last + 1 == id && gap.requests == 0 => gap.last = id,
                _ => self.gaps.push(Gap {
                    first: id,
                    last: id,
                    requests: 0,
                    due: Some(due),
                    awaited_until: None,
                    ends: None,
                }),
            }
            self.frontier = self.frontier.max(id.saturating_add(1));
        }
    }

    /// The camera answered `answer` for packet `id`. Returns how many packets
    /// asked for it has thereby declared unavailable.
    ///
    /// "And every one before it" closes the earlier gaps too, counting those
    /// asked for: a late arrival there is then neither asked for again nor
    /// counted as recovered, so each packet asked for ends in one outcome
    /// (Codex review of #195). An earlier gap not yet asked for closes
    /// uncounted.
    pub(super) fn unavailable(&mut self, id: u32, answer: Answer) -> u64 {
        if answer == Answer::Gone {
            if !self
                .gaps
                .iter()
                .any(|gap| gap.contains(id) && gap.requests > 0)
            {
                return 0;
            }
            return u64::from(self.remove_packet(id).is_some());
        }
        let mut gone = 0;
        self.gaps.retain_mut(|gap| {
            if gap.first > id {
                return true;
            }
            let last_gone = gap.last.min(id);
            if gap.requests > 0 {
                gone += u64::from(last_gone - gap.first) + 1;
            }
            if gap.last <= id {
                return false;
            }
            // Here id < gap.last, so incrementing cannot overflow.
            gap.first = id + 1;
            true
        });
        gone
    }

    /// Append the requests due at `now` for block `block_id`, whose packets —
    /// leader and trailer included — number `packets`. Those that have to wait for the
    /// `unanswered` ones stay due.
    pub(super) fn due(
        &mut self,
        now: Instant,
        config: &ResendConfig,
        packets: u64,
        block: (u64, bool),
        unanswered: &mut Unanswered,
        out: &mut Vec<ResendRequest>,
    ) -> Due {
        let mut done = Due::default();
        if self.spent {
            return done;
        }
        let is_due = |gap: &Gap| gap.first == LEADER && gap.due.is_some_and(|due| due <= now);
        if self.leader_waits && self.gaps.iter().any(is_due) {
            self.part_leader();
        }
        let budget = config.allowed(packets);
        for gap in &mut self.gaps {
            let Some(due) = gap.due.filter(|due| *due <= now) else {
                continue;
            };
            if self.leader_waits && gap.first == LEADER {
                continue;
            }
            if gap.ends.is_some_and(|ends| now >= ends) {
                gap.due = None;
                continue;
            }
            if unanswered.is_full(now) {
                let left = config.max_requests.saturating_sub(gap.requests);
                let time = config.retry_interval.saturating_mul(left);
                gap.ends = gap.ends.or_else(|| due.checked_add(time));
                continue;
            }
            let len = gap.len();
            if self.asked + len > budget {
                self.spent = true;
                done.budget_spent = true;
                break;
            }
            self.asked += len;
            if gap.requests == 0 {
                done.newly_requested += len;
            }
            gap.requests += 1;
            // Counted from when this one was due: had it waited, for a new block
            // or a late poll, the next ones would come too late as well. But two
            // never follow each other closely.
            let next = (due + config.retry_interval).max(now + config.retry_interval / 2);
            gap.due = (gap.requests < config.max_requests).then_some(next);
            gap.awaited_until = Some(next);
            let request = ResendRequest {
                block_id: block.0,
                first: gap.first,
                last: gap.last,
                extended_ids: block.1,
            };
            unanswered.sent(request, now);
            out.push(request);
        }
        done
    }

    /// The next packet id not yet seen.
    pub(super) fn frontier(&self) -> u32 {
        self.frontier
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: Duration = Duration::from_millis(1);

    fn config() -> ResendConfig {
        ResendConfig {
            enabled: true,
            ..ResendConfig::default()
        }
    }

    fn due(state: &mut ResendState, at: Instant, packets: u64) -> Vec<(u32, u32)> {
        let mut out = Vec::new();
        let none = &mut Unanswered::default();
        state.due(at, &config(), packets, (7, false), none, &mut out);
        out.iter().map(|r| (r.first, r.last)).collect()
    }

    /// `count` requests for one packet each, sent at `at`: 2, 4, 6 and so on, of block 5.
    fn one_by_one(count: usize, at: Instant) -> Unanswered {
        let mut unanswered = Unanswered::default();
        for id in (2..).step_by(2).take(count) {
            unanswered.sent(request(5, id, id), at);
        }
        unanswered
    }

    fn request(block_id: u64, first: u32, last: u32) -> ResendRequest {
        ResendRequest {
            block_id,
            first,
            last,
            extended_ids: false,
        }
    }

    /// What was held back and is dropped goes out as one request again, at most as often as
    /// any other gap, and what is between keeps its own time.
    #[test]
    fn dropped_packets_are_asked_for_together() {
        let t0 = Instant::now();
        let mut state = ResendState::default();
        state.arrived(0, t0, Duration::ZERO);
        state.arrived(10, t0, Duration::ZERO);
        assert_eq!(due(&mut state, t0, 100), [(1, 9)]);
        for (at, asked) in [
            (5, vec![(2, 4), (6, 8)]),
            (10, vec![(2, 4), (6, 8)]),
            (15, vec![]),
        ] {
            for id in [2, 3, 4, 6, 7, 8] {
                assert!(state.held_back(id));
            }
            assert!(due(&mut state, t0 + at * MS, 100).is_empty());
            for id in [2, 3, 4, 6, 7, 8] {
                state.dropped(id, Some(t0 + at * MS), DEFAULT_RESEND_MAX_REQUESTS);
            }
            assert_eq!(due(&mut state, t0 + at * MS, 100), asked, "after {at} ms");
        }
        // One that is not missing is not held back.
        assert!(!state.held_back(10) && !state.held_back(11));
    }

    /// The camera answers one request after the other. So an answer settles the requests
    /// before it, and a range is answered with its last packet.
    #[test]
    fn an_answer_settles_the_requests_before_it() {
        let t0 = Instant::now();
        let mut unanswered = Unanswered::default();
        for (block_id, first, last) in [(5, 10, 10), (5, 20, 29), (5, 40, 40), (6, 10, 10)] {
            unanswered.sent(request(block_id, first, last), t0);
        }
        for (block_id, id, left) in [
            (5, 11, 4),
            (7, 10, 4),
            (5, 20, 3),
            (5, 28, 3),
            (5, 10, 3),
            (5, 29, 2),
            (6, 10, 0),
        ] {
            unanswered.came(block_id, id, 0, t0);
            let case = format!("packet {id} of block {block_id}");
            assert_eq!(unanswered.requests.len(), left, "{case}");
        }
    }

    /// Once a camera has marked a packet, one without a mark is only late. A refusal is an
    /// answer in any case.
    #[test]
    fn a_late_packet_settles_nothing_where_the_camera_marks_its_answers() {
        let t0 = Instant::now();
        let mut unanswered = one_by_one(5, t0);
        for (id, status, left) in [
            (2, 0, 4),
            (4, STATUS_RESENT, 3),
            (8, 0, 3),
            (6, 0x800C, 2),
            (10, 0, 2),
            (10, STATUS_RESENT, 0),
        ] {
            unanswered.came(5, id, status, t0);
            assert_eq!(unanswered.requests.len(), left, "packet {id}, {status:#x}");
        }
    }

    /// Where no answer comes, one more request goes out every 50 ms.
    #[test]
    fn one_more_request_goes_out_after_a_while_without_an_answer() {
        let t0 = Instant::now();
        let mut unanswered = one_by_one(MAX_UNANSWERED, t0);
        let full =
            |unanswered: &Unanswered, ms: [u32; 3]| ms.map(|ms| unanswered.is_full(t0 + ms * MS));
        assert_eq!(full(&unanswered, [0, 49, 50]), [true, true, false]);
        unanswered.sent(request(5, 100, 100), t0 + 51 * MS);
        assert_eq!(full(&unanswered, [51, 100, 101]), [true, true, false]);
        // An answer is a sign of life. 25 requests wait then, so one answer is not enough.
        unanswered.came(5, 2, 0, t0 + 120 * MS);
        assert_eq!(full(&unanswered, [120, 169, 170]), [true, true, false]);
        unanswered.came(5, 4, 0, t0 + 121 * MS);
        assert_eq!(full(&unanswered, [121, 122, 170]), [false; 3]);
        // The time counts from when the first one is sent.
        let mut unanswered = one_by_one(MAX_UNANSWERED, t0 + 60 * MS);
        assert_eq!(full(&unanswered, [60, 109, 110]), [true, true, false]);
        // A camera that never answers again does not get more than one either, and the
        // list ends somewhere.
        for n in 1..500 {
            let at = t0 + (60 + n * 50) * MS;
            assert!(!unanswered.is_full(at));
            unanswered.sent(request(5, 100, 100), at);
            assert!(unanswered.is_full(at));
        }
        assert_eq!(unanswered.requests.len(), LONGEST_LIST);
    }

    /// The oldest request is repeated after 50 ms without an answer. An answer that comes
    /// then may be for the first of the two, and settles nothing that was sent in between.
    #[test]
    fn a_late_answer_settles_only_the_oldest_request() {
        let t0 = Instant::now();
        let mut unanswered = one_by_one(MAX_UNANSWERED, t0);
        unanswered.sent(request(5, 2, 2), t0 + 50 * MS);
        unanswered.came(5, 2, 0, t0 + 55 * MS);
        assert_eq!(unanswered.requests.len(), MAX_UNANSWERED);
        assert_eq!(unanswered.requests[0], request(5, 4, 4));
    }

    /// Packets 3 and 4 are overtaken by 5: one gap, asked for as one range
    /// once it is older than the delay.
    #[test]
    fn a_gap_is_asked_for_as_one_range_after_the_delay() {
        let mut state = ResendState::default();
        let t0 = Instant::now();
        for id in [0, 1, 2, 5, 6] {
            assert!(!state.arrived(id, t0, DEFAULT_RESEND_DELAY));
        }
        assert!(due(&mut state, t0 + MS, 100).is_empty(), "too young");
        assert_eq!(due(&mut state, t0 + 2 * MS, 100), vec![(3, 4)]);
    }

    /// Eight of ten packets are lost, and what is sent again as well: a budget of
    /// one is spent after the first request, one of two after the second.
    #[test]
    fn a_budget_above_one_asks_for_packets_more_than_once() {
        for (budget, requests) in [(1.0, 1), (2.0, 2), (f64::INFINITY, 3)] {
            let config = ResendConfig { budget, ..config() };
            let mut state = ResendState::default();
            let t0 = Instant::now();
            for id in [0, 9] {
                state.arrived(id, t0, config.delay);
            }
            let mut out = Vec::new();
            for ms in 0..200 {
                let none = &mut Unanswered::default();
                state.due(t0 + ms * MS, &config, 10, (7, false), none, &mut out);
            }
            assert_eq!(out.len(), requests, "budget {budget}");
        }
    }

    /// A packet that was only overtaken fills its gap before it is due.
    #[test]
    fn a_reordered_packet_is_not_asked_for() {
        let mut state = ResendState::default();
        let t0 = Instant::now();
        for id in [0, 1, 3, 2, 4] {
            state.arrived(id, t0, DEFAULT_RESEND_DELAY);
        }
        assert!(due(&mut state, t0 + 10 * MS, 100).is_empty());
    }

    /// A packet asked for counts as recovered when it arrives; one arriving
    /// in the middle of a gap splits it.
    #[test]
    fn an_arrival_inside_a_requested_gap_splits_it() {
        let mut state = ResendState::default();
        let t0 = Instant::now();
        state.arrived(0, t0, DEFAULT_RESEND_DELAY);
        state.arrived(10, t0, DEFAULT_RESEND_DELAY);
        assert_eq!(due(&mut state, t0 + 2 * MS, 100), vec![(1, 9)]);
        assert!(state.arrived(5, t0 + 3 * MS, DEFAULT_RESEND_DELAY));
        assert!(
            !state.arrived(5, t0 + 3 * MS, DEFAULT_RESEND_DELAY),
            "a repeat"
        );
        assert_eq!(
            due(&mut state, t0 + 22 * MS, 100),
            vec![(1, 4), (6, 9)],
            "the retry asks for both halves"
        );
    }

    /// A camera answering per packet has said nothing about this packet's
    /// neighbours. They remain eligible for recovery, with their retry count
    /// and due time intact.
    #[test]
    fn a_packet_refusal_preserves_recoverable_neighbours() {
        let mut state = ResendState::default();
        let t0 = Instant::now();
        state.arrived(0, t0, DEFAULT_RESEND_DELAY);
        state.arrived(10, t0, DEFAULT_RESEND_DELAY);
        assert_eq!(due(&mut state, t0 + 2 * MS, 100), vec![(1, 9)]);
        assert_eq!(state.unavailable(5, Answer::Gone), 1);
        assert_eq!(state.unavailable(5, Answer::Gone), 0, "duplicate refusal");
        assert!(state.arrived(6, t0 + 3 * MS, DEFAULT_RESEND_DELAY));
        assert!(due(&mut state, t0 + 21 * MS, 100).is_empty());
        assert_eq!(due(&mut state, t0 + 22 * MS, 100), vec![(1, 4), (7, 9)]);
    }

    #[test]
    fn an_unsolicited_refusal_does_not_suppress_the_first_request() {
        let mut state = ResendState::default();
        let t0 = Instant::now();
        state.arrived(0, t0, DEFAULT_RESEND_DELAY);
        state.arrived(5, t0, DEFAULT_RESEND_DELAY);
        assert_eq!(state.unavailable(2, Answer::Gone), 0);
        assert_eq!(due(&mut state, t0 + 2 * MS, 100), vec![(1, 4)]);
    }

    #[test]
    fn gone_with_previous_keeps_the_tail_of_a_gap() {
        let mut state = ResendState::default();
        let t0 = Instant::now();
        state.arrived(0, t0, DEFAULT_RESEND_DELAY);
        state.arrived(10, t0, DEFAULT_RESEND_DELAY);
        assert_eq!(due(&mut state, t0 + 2 * MS, 100), vec![(1, 9)]);
        assert_eq!(state.unavailable(5, Answer::GoneWithPrevious), 5);
        assert_eq!(state.unavailable(5, Answer::GoneWithPrevious), 0);
        assert!(!state.arrived(4, t0 + 3 * MS, DEFAULT_RESEND_DELAY));
        assert!(state.arrived(6, t0 + 3 * MS, DEFAULT_RESEND_DELAY));
        assert_eq!(due(&mut state, t0 + 22 * MS, 100), vec![(7, 9)]);
    }

    /// Beyond a trailer whose id is too low, the trailer's own id is missing
    /// as a data packet. A gap that a later packet opened keeps its requests,
    /// and a repeated call changes nothing.
    #[test]
    fn packets_beyond_the_trailer_are_asked_for_once_each() {
        let mut state = ResendState::default();
        let t0 = Instant::now();
        for id in 0..=4 {
            state.arrived(id, t0, DEFAULT_RESEND_DELAY);
        }
        state.trailer(4);
        // Data packet 7 opens 5..=6, which is asked for.
        state.arrived(7, t0, DEFAULT_RESEND_DELAY);
        assert_eq!(due(&mut state, t0 + 2 * MS, 100), vec![(5, 6)]);
        for _ in 0..2 {
            state.beyond_trailer(4, [4, 5, 6, 8, 9].into_iter(), t0 + 5 * MS);
        }
        assert_eq!(due(&mut state, t0 + 5 * MS, 100), vec![(4, 4), (8, 9)]);
        assert_eq!(due(&mut state, t0 + 22 * MS, 100), vec![(5, 6)]);
        assert!(state.arrived(4, t0 + 23 * MS, DEFAULT_RESEND_DELAY));
    }

    /// A request can come late: it waits for a new block, or for the next look
    /// at the gaps. The one after it keeps to the schedule, but leaves the first
    /// at least half the interval for its answer.
    #[test]
    fn a_late_request_keeps_the_schedule() {
        for (late, next) in [(2, 22), (4, 22), (12, 22), (13, 23), (50, 60)] {
            let t0 = Instant::now();
            let mut state = ResendState::default();
            state.arrived(0, t0, 2 * MS);
            state.arrived(2, t0, 2 * MS);
            let mut asked = Vec::new();
            for ms in late..late + 40 {
                let mut out = Vec::new();
                let none = &mut Unanswered::default();
                state.due(t0 + ms * MS, &config(), 40, (1, false), none, &mut out);
                asked.extend(out.iter().map(|_| ms));
            }
            assert_eq!(asked[..2], [late, next], "first asked for after {late} ms");
        }
    }

    /// Each gap is asked for at most three times, 20 ms apart.
    #[test]
    fn a_gap_is_asked_for_three_times_at_most() {
        let mut state = ResendState::default();
        let t0 = Instant::now();
        state.arrived(0, t0, DEFAULT_RESEND_DELAY);
        state.arrived(2, t0, DEFAULT_RESEND_DELAY);
        let mut asked = 0;
        let mut t = t0;
        while t < t0 + 200 * MS {
            asked += due(&mut state, t, 100).len();
            t += MS;
        }
        assert_eq!(asked, 3);
    }

    /// Requests stop once they would ask for more than a quarter of the
    /// block's packets, retries included.
    #[test]
    fn requests_stop_at_the_budget() {
        let mut state = ResendState::default();
        let t0 = Instant::now();
        for id in (0..40).step_by(2) {
            state.arrived(id, t0, DEFAULT_RESEND_DELAY);
        }
        // 19 single-packet gaps in a 40-packet block: 10 may be asked for.
        let mut out = Vec::new();
        let none = &mut Unanswered::default();
        let done = state.due(t0 + 2 * MS, &config(), 40, (7, false), none, &mut out);
        assert_eq!(out.len(), 10);
        assert_eq!(
            done,
            Due {
                newly_requested: 10,
                budget_spent: true
            }
        );
        assert!(due(&mut state, t0 + 100 * MS, 40).is_empty());
    }

    /// A final "no longer available" closes that packet and counts it;
    /// "and every one before it" also stops the earlier gaps.
    #[test]
    fn an_unavailable_answer_preserves_the_rest_of_the_gap() {
        let mut state = ResendState::default();
        let t0 = Instant::now();
        for id in [0, 2, 5, 9] {
            state.arrived(id, t0, DEFAULT_RESEND_DELAY);
        }
        assert_eq!(
            due(&mut state, t0 + 2 * MS, 100),
            vec![(1, 1), (3, 4), (6, 8)]
        );
        assert_eq!(state.unavailable(7, Answer::Gone), 1);
        assert_eq!(state.unavailable(7, Answer::Gone), 0, "already closed");
        assert_eq!(
            state.unavailable(3, Answer::GoneWithPrevious),
            1 + 1,
            "packet 3, and gap 1 before it; packet 4 is still recoverable"
        );
        assert_eq!(
            due(&mut state, t0 + 50 * MS, 100),
            vec![(4, 4), (6, 6), (8, 8)],
            "only the named ids and predecessors are unavailable"
        );
    }

    /// "This packet and every one before it are gone" closes the earlier
    /// gaps asked for and counts their packets as unavailable, so a late
    /// arrival in one of them is not counted as recovered as well (Codex
    /// review of #195): each packet asked for ends in one outcome.
    #[test]
    fn gone_with_previous_closes_and_counts_the_earlier_gaps() {
        let mut state = ResendState::default();
        let t0 = Instant::now();
        for id in [0, 2, 5, 9] {
            state.arrived(id, t0, DEFAULT_RESEND_DELAY);
        }
        assert_eq!(
            due(&mut state, t0 + 2 * MS, 100),
            vec![(1, 1), (3, 4), (6, 8)]
        );
        assert_eq!(
            state.unavailable(7, Answer::GoneWithPrevious),
            2 + 2 + 1,
            "packets 6-7 and both gaps before them; 8 is still recoverable"
        );
        assert!(
            !state.arrived(1, t0 + 3 * MS, DEFAULT_RESEND_DELAY),
            "packet 1 was counted unavailable; it cannot be recovered too"
        );
        assert_eq!(due(&mut state, t0 + 50 * MS, 100), vec![(8, 8)]);
    }

    /// Ids beyond the trailer are not the block's.
    #[test]
    fn the_trailer_bounds_the_gaps() {
        let mut state = ResendState::default();
        let t0 = Instant::now();
        state.arrived(0, t0, DEFAULT_RESEND_DELAY);
        state.arrived(9, t0, DEFAULT_RESEND_DELAY);
        state.arrived(5, t0, DEFAULT_RESEND_DELAY);
        state.trailer(5);
        assert_eq!(state.frontier(), 6);
        assert_eq!(due(&mut state, t0 + 2 * MS, 100), vec![(1, 4)]);
    }

    /// The end of a block leaves every gap that waits for its first request its
    /// share of the budget, also one that is not due yet because the delay was
    /// longer when it opened. Ten packets may be asked for here.
    #[test]
    fn the_end_leaves_an_earlier_gap_its_share_of_the_budget() {
        let t0 = Instant::now();
        for (last, opened) in [(38, true), (39, false)] {
            let mut state = ResendState::default();
            for id in (0..20).chain(21..30) {
                state.arrived(id, t0, 60 * MS);
            }
            state.sent_through(last, t0 + 3 * MS, t0 + 3 * MS, 10);
            assert_eq!(state.frontier() > last, opened, "packets 30 to {last}");
        }
    }

    /// A gap that has had its last request needs no more: three of the ten
    /// packets were asked for here, and the end can have the other seven.
    #[test]
    fn the_end_gets_the_budget_a_gap_no_longer_needs() {
        let t0 = Instant::now();
        for (last, opened) in [(36, true), (37, false)] {
            let mut state = ResendState::default();
            for id in (0..20).chain(21..30) {
                state.arrived(id, t0, DEFAULT_RESEND_DELAY);
            }
            for retry in 0..3 {
                let at = t0 + (2 + 20 * retry) * MS;
                assert_eq!(due(&mut state, at, 40), vec![(20, 20)]);
            }
            state.sent_through(last, t0 + 100 * MS, t0 + 100 * MS, 10);
            assert_eq!(state.frontier() > last, opened, "packets 30 to {last}");
        }
    }

    /// The leader and packets 1 to 3 are lost and asked for once. While the leader
    /// waits, and once it is given up, the others keep their times. A leader that comes
    /// after all has been asked for.
    #[test]
    fn a_leader_that_waits_holds_up_nothing_else() {
        let t0 = Instant::now();
        let mut state = ResendState::default();
        state.arrived(4, t0, DEFAULT_RESEND_DELAY);
        assert_eq!(due(&mut state, t0 + 2 * MS, 100), vec![(0, 3)]);
        state.hold_leader(true);
        assert_eq!(due(&mut state, t0 + 22 * MS, 100), vec![(1, 3)]);
        state.hold_leader(false);
        assert_eq!(due(&mut state, t0 + 23 * MS, 100), vec![(0, 0)]);
        state.give_up_leader();
        assert_eq!(due(&mut state, t0 + 80 * MS, 100), vec![(1, 3)]);
        assert!(state.arrived(0, t0 + 81 * MS, DEFAULT_RESEND_DELAY));
    }
}
