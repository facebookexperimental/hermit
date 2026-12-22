/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! How a run resolves its scheduling choices.
//!
//! The policy is a type, chosen once when the run is built
//! ([`crate::RunMode`]), the way the record-or-replay sub-tool is. Every draw
//! site calls it the same way, after making Detcore's own seeded draw:
//! - [`SeededChoices`], the ordinary run's policy, returns that draw as the
//!   decision. It holds nothing and does nothing else at a draw: no lock, no
//!   allocation, no source, no message. A thread start that offers it a
//!   session is refused by name, and so is a thread that registers itself
//!   (the root) in a run whose configuration has a choice source.
//! - [`ControlledChoices`] offers the draw as the default of a choice point
//!   to the run's [`ChoiceSession`], through the handle the thread received
//!   when it started.
//!
//! Every draw is made by the run mode's choice boundary
//! ([`crate::ChoiceBoundary::choose`]), which first announces it to the policy
//! ([`SchedulingChoices::announce`], through [`crate::run_mode::announce`]):
//! for [`ControlledChoices`], the index of the request the draw takes, which
//! the draw then checks it takes. A policy that announces nothing
//! ([`SeededChoices`]) is never asked.
//!
//! A controlled run's threads share one session, which numbers its requests
//! in the order they arrive. That order is the run's own only while each draw
//! is made in the drawing thread's scheduler turn, so a thread that leaves
//! its turn ([`OffTurn`]) tells its policy, and a controlled thread asked for
//! a choice before it has its turn again is refused by name.

use std::sync::Arc;
use std::sync::Mutex;

use serde::Deserialize;
use serde::Serialize;

use super::ChoiceKind;
use super::ChoicePoint;
use super::ChoiceSession;
use super::ChoiceSite;
use crate::scheduler::Priority;
use crate::scheduler::entropy_to_priority;
use crate::scheduler::runqueue::FIRST_PRIORITY;
use crate::scheduler::runqueue::LAST_PRIORITY;
use crate::types::DetTid;

/// The drawing thread's identity and position, for a choice point's
/// request. Plain copies of two thread-state fields.
#[derive(Debug, Clone, Copy)]
pub struct DrawContext {
    /// The thread that draws (for a child's starting priority, its parent).
    pub dettid: DetTid,
    /// That thread's committed retired-branch count.
    pub thread_rcbs: u64,
}

/// Why a thread is outside its scheduler turn: from the grant that takes the
/// thread out of the run's sequence until the grant that returns it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OffTurn {
    /// A backgrounded call: an external call (`BlockingExternalIO`) or
    /// `rt_sigsuspend` (`BlockingRtSigsuspend`), until its
    /// `BlockedExternalContinue`. Its name, in a refusal, names both.
    BackgroundedCall,
    /// A vfork parent's wait for its child (`BlockingVfork`), until its
    /// `BlockedExternalContinue` or `VforkFailed`.
    VforkWait,
}

impl OffTurn {
    /// What the thread is doing, for a refusal's message.
    pub fn name(self) -> &'static str {
        match self {
            OffTurn::BackgroundedCall => "a backgrounded external call or rt_sigsuspend",
            OffTurn::VforkWait => "a vfork parent's wait for its child",
        }
    }
}

/// A run's scheduling-choice policy. See the module documentation.
pub trait SchedulingChoices: Default + Clone + Send + Sync + std::fmt::Debug + 'static {
    /// Whether this policy announces its draws ([`Self::announce`]): whether
    /// they are requests a choice boundary can name.
    const ANNOUNCES: bool;

    /// What the policy announces of a coming draw ([`Self::announce`]), which
    /// the run mode's choice boundary is given.
    type Announced: Copy + Send + Sync + std::fmt::Debug + 'static;

    /// The drawing thread's next draw, with context `ctx`, is a point at
    /// `site`, which the run mode's choice boundary makes
    /// ([`crate::ChoiceBoundary`]). The boundary has this called
    /// ([`crate::run_mode::announce`]) immediately before it makes that draw,
    /// for a draw that takes a point and nowhere else, and the draw is made
    /// with what it returns. Called only where [`Self::ANNOUNCES`] holds.
    fn announce(&self, ctx: DrawContext, site: ChoiceSite) -> Self::Announced;

    /// Before the first draw of a thread that registers itself (the root,
    /// whose registration draws its own starting priority before its start
    /// grant), take from the run whatever this policy needs, or refuse a run
    /// this policy cannot serve. Core calls it uniformly there; what is needed
    /// is the policy's business.
    fn init_thread<M, G>(guest: &mut G) -> impl std::future::Future<Output = ()> + Send
    where
        M: crate::RunMode<Choices = Self>,
        G: reverie::Guest<crate::Detcore<M>>;

    /// Take the run's session handle, which the thread's start grant carries
    /// (`GlobalResponse::StartNewThread`), before the thread's first draw.
    fn attach(&mut self, handle: Option<ChoiceHandle>, dettid: DetTid);

    /// The thread leaves its scheduler turn for `why`; it makes no draw until
    /// [`Self::rejoin_turn`]. Called where the grant that takes it out of the
    /// run's sequence returns.
    fn leave_turn(&mut self, why: OffTurn);

    /// The thread holds its turn again: called where the grant that returns
    /// it to the run's sequence returns.
    fn rejoin_turn(&mut self);

    /// The length, in RCBs, of the thread's next timeslice, given Detcore's
    /// draw `seeded` (already made and logged) around the mean `mean_rcbs`.
    fn slice(&self, ctx: DrawContext, seeded: u64, mean_rcbs: f64) -> u64;

    /// The priority to take at `site`, given Detcore's chaos draw `entropy`
    /// (already made and logged), whose priority is the default.
    fn priority(&self, ctx: DrawContext, site: ChoiceSite, entropy: u64) -> Priority;
}

/// The ordinary run's policy: Detcore's own draw is the decision.
#[derive(Debug, Default, Clone, Copy)]
pub struct SeededChoices;

impl SchedulingChoices for SeededChoices {
    /// The seeded draws make no requests: there is nothing to announce.
    const ANNOUNCES: bool = false;

    type Announced = ();

    #[inline(always)]
    fn announce(&self, _ctx: DrawContext, _site: ChoiceSite) {}

    /// Nothing to take: the seeded draws need no session. A thread that
    /// registers itself meets no start grant, so [`Self::attach`] never sees
    /// it; where its configuration has a choice source, it is refused here by
    /// name, as an offered session is there, so that a run whose guest never
    /// starts a second thread does not go ahead seeded with its source never
    /// asked. One configuration read per self-registration, never at a draw.
    #[inline(always)]
    async fn init_thread<M, G>(guest: &mut G)
    where
        M: crate::RunMode<Choices = Self>,
        G: reverie::Guest<crate::Detcore<M>>,
    {
        if guest.config().has_choice_source() {
            super::session::refuse_seeded_session(
                guest.thread_state().dettid,
                "has a choice source in its configuration",
            );
        }
    }

    /// A seeded thread offered a session is refused by name: its run has a
    /// choice source (the tape opened, the record created, the controller
    /// connected) that its seeded draws would never ask. A runner hands such
    /// a configuration to the controlled mode; this, with
    /// [`Self::init_thread`] for a thread that registers itself, keeps that
    /// invariant closed for any other caller. Once per thread start, never at
    /// a draw.
    #[inline(always)]
    fn attach(&mut self, handle: Option<ChoiceHandle>, dettid: DetTid) {
        if handle.is_some() {
            super::session::refuse_seeded_session(dettid, "was offered a choice session");
        }
    }

    #[inline(always)]
    fn leave_turn(&mut self, _why: OffTurn) {}

    #[inline(always)]
    fn rejoin_turn(&mut self) {}

    #[inline(always)]
    fn slice(&self, _ctx: DrawContext, seeded: u64, _mean_rcbs: f64) -> u64 {
        seeded
    }

    #[inline(always)]
    fn priority(&self, _ctx: DrawContext, _site: ChoiceSite, entropy: u64) -> Priority {
        entropy_to_priority(entropy)
    }
}

/// The policy of a run with a choice source: each draw becomes a choice
/// point whose default is the draw, answered by the run's session.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ControlledChoices {
    /// The run's session, from the thread's start grant ([`Self::attach`]).
    session: Option<ChoiceHandle>,
    /// Why the thread is outside its turn, from [`Self::leave_turn`] to
    /// [`Self::rejoin_turn`]; `None` while it holds its turn.
    away: Option<OffTurn>,
}

impl ControlledChoices {
    /// The attached session, for a draw in the thread's turn. A thread that
    /// draws before it was attached would ask no one, and one that draws
    /// outside its turn would take the session's next index in host-time
    /// order, so each is refused by name rather than answered.
    fn session(&self, dettid: DetTid) -> &ChoiceHandle {
        if let Some(why) = self.away {
            super::session::refuse_off_turn(dettid, why);
        }
        self.session
            .as_ref()
            .unwrap_or_else(|| super::session::refuse_unattached(dettid))
    }
}

impl SchedulingChoices for ControlledChoices {
    /// Every draw is a request of the run's session, announced before it.
    const ANNOUNCES: bool = true;

    /// The index of the request the announced draw takes.
    type Announced = u64;

    /// Announces the draw in the run's session ([`ChoiceSession::announce`]),
    /// where the draw checks that it takes the request announced. A thread
    /// not yet attached, or outside its turn, is refused by name, as its draw
    /// would be.
    fn announce(&self, ctx: DrawContext, site: ChoiceSite) -> u64 {
        self.session(ctx.dettid).announce(ctx.dettid, site)
    }

    /// A thread not yet attached asks the global state for the run's handle
    /// (`GlobalRequest::ChoiceSession`, which consumes no choice and moves no
    /// scheduler or time state) and attaches it as a start grant's would be.
    async fn init_thread<M, G>(guest: &mut G)
    where
        M: crate::RunMode<Choices = Self>,
        G: reverie::Guest<crate::Detcore<M>>,
    {
        if guest.thread_state().choices.session.is_none() {
            let handle = crate::tool_global::request_choice_session(guest).await;
            let dettid = guest.thread_state().dettid;
            guest.thread_state_mut().choices.attach(handle, dettid);
        }
    }

    /// A handle missing (a backend whose responses cross a serialization
    /// boundary drops the in-process handle, [`ChoiceHandle`]) or naming
    /// another session than the one held is refused by name, never run on
    /// seeded behavior; the held session offered again changes nothing.
    fn attach(&mut self, handle: Option<ChoiceHandle>, dettid: DetTid) {
        match (handle, &self.session) {
            (None, _) => super::session::refuse_unattached(dettid),
            (Some(handle), None) => self.session = Some(handle),
            (Some(handle), Some(held)) if handle == *held => {}
            (Some(_), Some(_)) => super::session::refuse_other_session(dettid),
        }
    }

    /// The thread is outside its turn until [`Self::rejoin_turn`]; a draw
    /// before then is refused by name (`Self::session`).
    fn leave_turn(&mut self, why: OffTurn) {
        self.away = Some(why);
    }

    fn rejoin_turn(&mut self) {
        self.away = None;
    }

    // `hi` is u32::MAX RCBs, or the seeded draw where that is longer. No
    // answer then ends a slice later than the seeded run's own draw could
    // (or than u32::MAX RCBs, at the logical clock's range), and the default
    // is never clamped, so an all-default run is the seeded one whatever its
    // slices' lengths.
    fn slice(&self, ctx: DrawContext, seeded: u64, mean_rcbs: f64) -> u64 {
        let chosen = self.session(ctx.dettid).choose(ChoicePoint {
            kind: ChoiceKind::SchedSlice,
            lo: 1,
            hi: u64::from(u32::MAX).max(seeded),
            default: seeded,
            scale: mean_rcbs.round().max(1.0) as u64,
            dtid: ctx.dettid,
            thread_rcbs: ctx.thread_rcbs,
            site: ChoiceSite::ChaosSlice,
        });
        crate::detlog!("[dtid {}] CHOICE => next_rcbs = {}", ctx.dettid, chosen);
        chosen
    }

    fn priority(&self, ctx: DrawContext, site: ChoiceSite, entropy: u64) -> Priority {
        let chosen = self.session(ctx.dettid).choose(ChoicePoint {
            kind: ChoiceKind::SchedPriority,
            lo: FIRST_PRIORITY,
            hi: LAST_PRIORITY,
            default: entropy_to_priority(entropy),
            scale: 0,
            dtid: ctx.dettid,
            thread_rcbs: ctx.thread_rcbs,
            site,
        });
        crate::detlog!(
            "[dtid {}] CHOICE({}): priority => {}",
            ctx.dettid,
            site.name(),
            chosen
        );
        chosen
    }
}

/// A run's [`ChoiceSession`], shared by the run's threads.
///
/// An in-process capability: the run's global state holds the session and
/// puts a clone of this handle in each thread's start grant. Serialization
/// skips it (`GlobalResponse::StartNewThread`), so a response that crosses a
/// serialization boundary arrives without it, and [`ControlledChoices`]
/// refuses that thread by name. This attachment does not support backends
/// whose responses are serialized; `hermit run` refuses the choice options on
/// them.
#[derive(Clone)]
pub struct ChoiceHandle(Arc<Mutex<ChoiceSession>>);

impl ChoiceHandle {
    /// The handle of a new run's `session`.
    pub fn new(session: ChoiceSession) -> Self {
        Self(Arc::new(Mutex::new(session)))
    }

    /// Resolve `point` in the run's session ([`ChoiceSession::choose`]).
    pub fn choose(&self, point: ChoicePoint) -> u64 {
        self.0.lock().unwrap().choose(point)
    }

    /// Announce thread `dtid`'s coming draw at `site` in the run's session
    /// ([`ChoiceSession::announce`]): the index of the request it takes.
    pub fn announce(&self, dtid: DetTid, site: ChoiceSite) -> u64 {
        self.0.lock().unwrap().announce(dtid, site)
    }

    /// The index the run's next request will take
    /// ([`ChoiceSession::next_index`]). Read-only: it draws nothing.
    pub fn next_index(&self) -> u64 {
        self.0.lock().unwrap().next_index()
    }

    /// Finish the run's session, once its guest has finished
    /// ([`ChoiceSession::finish`]).
    pub fn finish(&self) {
        self.0.lock().unwrap().finish()
    }
}

impl std::fmt::Debug for ChoiceHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ChoiceHandle")
    }
}

/// Two handles are equal when they share one session.
impl PartialEq for ChoiceHandle {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl Eq for ChoiceHandle {}

/// A vfork child's starting priority, decided by the parent when it prepares
/// the vfork (from a copy of its chaos stream, before the parent's own draw)
/// and consumed once, when the child is registered.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct PreparedChildPriority(Priority);

impl PreparedChildPriority {
    /// The prepared `priority`.
    pub fn new(priority: Priority) -> Self {
        Self(priority)
    }

    /// The priority, consuming the preparation.
    pub fn into_priority(self) -> Priority {
        self.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::choice::TapeSource;

    fn ctx() -> DrawContext {
        DrawContext {
            dettid: DetTid::from_raw(5),
            thread_rcbs: 42,
        }
    }

    /// The seeded policy is the identity on slices and Detcore's own mapping
    /// on priorities, for every site.
    #[test]
    fn seeded_choices_return_the_draw() {
        let seeded = SeededChoices;
        for draw in [1, 7, 20_000_000, u64::MAX] {
            assert_eq!(seeded.slice(ctx(), draw, 1e7), draw);
        }
        for site in [
            ChoiceSite::Priority,
            ChoiceSite::ChildPriority,
            ChoiceSite::VforkChildPriority,
        ] {
            for entropy in [0, 1, 9_999, 123_456_789, u64::MAX] {
                assert_eq!(
                    seeded.priority(ctx(), site, entropy),
                    entropy_to_priority(entropy)
                );
            }
        }
    }

    #[test]
    fn seeded_choices_hold_nothing() {
        assert_eq!(std::mem::size_of::<SeededChoices>(), 0);
    }

    /// The seeded policy announces nothing to the run mode's choice
    /// boundary: its announcement is the unit.
    #[test]
    fn seeded_choices_announce_nothing() {
        assert_eq!(
            std::mem::size_of::<<SeededChoices as SchedulingChoices>::Announced>(),
            0
        );
    }

    /// `controlled`'s slice draw, announced first, as Detcore announces it
    /// before the draw's choice boundary.
    fn announced_slice(controlled: &ControlledChoices, seeded: u64, mean_rcbs: f64) -> u64 {
        controlled.announce(ctx(), ChoiceSite::ChaosSlice);
        controlled.slice(ctx(), seeded, mean_rcbs)
    }

    /// `controlled`'s priority draw at `site`, announced first.
    fn announced_priority(
        controlled: &ControlledChoices,
        site: ChoiceSite,
        entropy: u64,
    ) -> Priority {
        controlled.announce(ctx(), site);
        controlled.priority(ctx(), site, entropy)
    }

    /// A controlled policy asks its session: an empty tape answers every
    /// point with its default, and a tape byte selects another value.
    #[test]
    fn controlled_choices_ask_the_attached_session() {
        let session = ChoiceSession::new(Box::new(TapeSource::new(vec![0, 0, 1])), None);
        let mut controlled = ControlledChoices::default();
        controlled.attach(Some(ChoiceHandle::new(session)), DetTid::from_raw(5));
        assert_eq!(announced_slice(&controlled, 1234, 1e6), 1234);
        assert_eq!(
            announced_priority(&controlled, ChoiceSite::Priority, 77),
            entropy_to_priority(77)
        );
        assert_eq!(
            announced_priority(&controlled, ChoiceSite::ChildPriority, 77),
            FIRST_PRIORITY,
            "tape byte 1 is the bottom of the priority range"
        );
    }

    /// A controlled policy returns a slice answer that is not its default:
    /// tape byte 128 selects the mean slice, here a million RCBs, and byte
    /// 144 twice that, where the seeded draw offered was 1234. (Where the
    /// thread runs that slice is `tool_local`'s
    /// `an_answered_slice_is_the_slice_the_thread_runs`.)
    #[test]
    fn controlled_choices_return_a_nondefault_slice_answer() {
        let session = ChoiceSession::new(Box::new(TapeSource::new(vec![128, 144])), None);
        let mut controlled = ControlledChoices::default();
        controlled.attach(Some(ChoiceHandle::new(session)), DetTid::from_raw(5));
        assert_eq!(announced_slice(&controlled, 1234, 1e6), 1_000_000);
        assert_eq!(announced_slice(&controlled, 1234, 1e6), 2_000_000);
    }

    /// A thread back in its turn asks its session again, for either kind of
    /// absence. (A draw while it is away is refused by name, which ends the
    /// process: `tool_global`'s `a_controlled_draw_outside_the_turn_is_refused`
    /// and `a_controlled_priority_outside_the_turn_is_refused`.)
    #[test]
    fn a_thread_back_in_its_turn_asks_again() {
        let session = ChoiceSession::new(Box::new(TapeSource::new(vec![0, 128])), None);
        let mut controlled = ControlledChoices::default();
        controlled.attach(Some(ChoiceHandle::new(session)), DetTid::from_raw(5));
        controlled.leave_turn(OffTurn::BackgroundedCall);
        controlled.rejoin_turn();
        assert_eq!(announced_slice(&controlled, 1234, 1e6), 1234);
        controlled.leave_turn(OffTurn::VforkWait);
        controlled.rejoin_turn();
        assert_eq!(announced_slice(&controlled, 1234, 1e6), 1_000_000);
    }

    /// The seeded slice is the default however long it is: a draw beyond
    /// u32::MAX RCBs is offered unclamped, so an all-default run is the
    /// seeded one at every mean slice.
    #[test]
    fn a_seeded_slice_beyond_u32_max_is_offered_unclamped() {
        let session = ChoiceSession::new(Box::new(TapeSource::new(vec![])), None);
        let mut controlled = ControlledChoices::default();
        controlled.attach(Some(ChoiceHandle::new(session)), DetTid::from_raw(5));
        let long = u64::from(u32::MAX) + 5;
        assert_eq!(announced_slice(&controlled, long, 1e9), long);
        assert_eq!(announced_slice(&controlled, 7, 1e9), 7);
    }

    /// Threads of one run share one session: indices continue across them.
    #[test]
    fn clones_of_a_handle_share_the_session() {
        let handle = ChoiceHandle::new(ChoiceSession::new(
            Box::new(TapeSource::new(vec![0, 255])),
            None,
        ));
        let mut first = ControlledChoices::default();
        let mut second = ControlledChoices::default();
        first.attach(Some(handle.clone()), DetTid::from_raw(1));
        second.attach(Some(handle.clone()), DetTid::from_raw(2));
        assert_eq!(first, second);
        assert_eq!(
            announced_priority(&first, ChoiceSite::Priority, 0),
            FIRST_PRIORITY
        );
        assert_eq!(
            announced_priority(&second, ChoiceSite::Priority, 0),
            LAST_PRIORITY,
            "the second request reads the second tape byte"
        );
    }

    /// The next index is the number of requests made so far, shared by every
    /// thread of the run. Reading it draws nothing, and neither does an
    /// announcement, which names the index the draw after it takes: the tape
    /// is read in order.
    #[test]
    fn an_announcement_names_the_request_its_draw_takes() {
        let handle = ChoiceHandle::new(ChoiceSession::new(
            Box::new(TapeSource::new(vec![1, 255, 1])),
            None,
        ));
        let mut first = ControlledChoices::default();
        let mut second = ControlledChoices::default();
        first.attach(Some(handle.clone()), DetTid::from_raw(1));
        second.attach(Some(handle.clone()), DetTid::from_raw(2));
        assert_eq!(handle.next_index(), 0);
        assert_eq!(handle.next_index(), 0, "a read draws nothing");
        assert_eq!(first.announce(ctx(), ChoiceSite::Priority), 0);
        assert_eq!(handle.next_index(), 0, "an announcement draws nothing");
        assert_eq!(
            first.priority(ctx(), ChoiceSite::Priority, 0),
            FIRST_PRIORITY,
            "the first draw reads the first tape byte"
        );
        assert_eq!(second.announce(ctx(), ChoiceSite::Priority), 1);
        assert_eq!(
            second.priority(ctx(), ChoiceSite::Priority, 0),
            LAST_PRIORITY,
            "the second draw reads the second tape byte"
        );
        assert_eq!(handle.next_index(), 2);
        assert_eq!(first.announce(ctx(), ChoiceSite::ChaosSlice), 2);
        assert_ne!(
            first.slice(ctx(), 1234, 1e6),
            1234,
            "the third byte, not the seeded default, decides the slice"
        );
        assert_eq!(handle.next_index(), 3);
    }

    /// A thread offered the session it already holds (the root: from its
    /// self-registration, then again in its start grant) keeps it.
    #[test]
    fn the_held_session_offered_again_changes_nothing() {
        let handle = ChoiceHandle::new(ChoiceSession::new(Box::new(TapeSource::new(vec![])), None));
        let mut controlled = ControlledChoices::default();
        controlled.attach(Some(handle.clone()), DetTid::from_raw(3));
        let held = controlled.clone();
        controlled.attach(Some(handle), DetTid::from_raw(3));
        assert_eq!(controlled, held);
    }

    #[test]
    fn a_prepared_child_priority_is_its_priority() {
        let prepared = PreparedChildPriority::new(FIRST_PRIORITY + 3);
        assert_eq!(prepared.into_priority(), FIRST_PRIORITY + 3);
    }
}
