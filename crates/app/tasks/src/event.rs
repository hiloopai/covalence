//! Lifecycle events, and the state they add up to.

use std::num::NonZeroU32;

use covalence_lib_error::snafu::Snafu;
use covalence_lib_serde::{Deserialize, Serialize};
pub use covalence_lib_webtransport::{Service, Transport};

use crate::{Error, EventRef, ItemRef, Record, RootId, Timestamp, invalid};

/// A state a caller can ask for.
#[derive(
    Clone,
    Copy,
    Debug,
    PartialEq,
    Eq,
    Hash,
    Serialize,
    Deserialize,
    strum::Display,
    strum::EnumString,
    strum::AsRefStr,
)]
#[serde(crate = "covalence_lib_serde::serde", rename_all = "lowercase")]
#[strum(serialize_all = "lowercase")]
#[cfg_attr(feature = "typescript", derive(tsify::Tsify))]
pub enum Goal {
    /// Running and able to accept work.
    Ready,
    /// Stopped, with its private files kept.
    Suspended,
    /// Ended for good.
    Closed,
}

/// Why a sandbox or task closed.
#[derive(
    Clone,
    Copy,
    Debug,
    PartialEq,
    Eq,
    Hash,
    Serialize,
    Deserialize,
    strum::Display,
    strum::EnumString,
    strum::AsRefStr,
)]
#[serde(crate = "covalence_lib_serde::serde", rename_all = "lowercase")]
#[strum(serialize_all = "lowercase")]
#[cfg_attr(feature = "typescript", derive(tsify::Tsify))]
pub enum Reason {
    /// A caller stopped it.
    Stopped,
    /// Its time ran out.
    Expired,
    /// It could not start.
    Failed,
    /// The provider lost it.
    Lost,
}

/// The state a reader sees.
#[derive(
    Clone,
    Copy,
    Debug,
    PartialEq,
    Eq,
    Hash,
    Serialize,
    Deserialize,
    strum::Display,
    strum::EnumString,
    strum::AsRefStr,
)]
#[serde(crate = "covalence_lib_serde::serde", rename_all = "lowercase")]
#[strum(serialize_all = "lowercase")]
#[cfg_attr(feature = "typescript", derive(tsify::Tsify))]
pub enum State {
    /// A start, wake or suspend is pending.
    Queued,
    /// It accepts work.
    Ready,
    /// It is suspended.
    Suspended,
    /// It is closed. The provider may still be cleaning up.
    Closed,
}

/// One change to a sandbox or task.
///
/// Store each event as a block and keep the order in a log. [`Lifecycle`]
/// computes the state from the events in order.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(
    crate = "covalence_lib_serde::serde",
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
#[cfg_attr(feature = "typescript", derive(tsify::Tsify))]
pub enum Event<Id> {
    /// A caller asked for a state.
    Requested {
        /// The sandbox or task.
        root: Id,
        /// The state asked for.
        state: Goal,
        /// Wake generation. Zero for initial launch, incremented at each wake.
        #[serde(default, skip_serializing_if = "is_zero")]
        epoch: u32,
        /// Why it closes. Present exactly when `state` is [`Goal::Closed`].
        #[serde(skip_serializing_if = "Option::is_none")]
        reason: Option<Reason>,
        /// When it expires. Only the first request has one.
        #[serde(skip_serializing_if = "Option::is_none")]
        #[cfg_attr(feature = "typescript", tsify(type = "string"))]
        expires_at: Option<Timestamp>,
    },
    /// The provider confirmed a requested state.
    Settled {
        /// The state reached.
        state: Goal,
        /// Wake generation. Zero for initial launch, incremented at each wake.
        #[serde(default, skip_serializing_if = "is_zero")]
        epoch: u32,
    },
    /// The provider confirmed an extended lease.
    Renewed {
        /// New deadline, strictly later than the previous one.
        #[cfg_attr(feature = "typescript", tsify(type = "string"))]
        expires_at: Timestamp,
    },
    /// One turn started in a ready task.
    Began {
        /// Consecutive turn number, starting at one.
        #[cfg_attr(feature = "typescript", tsify(type = "number"))]
        turn: NonZeroU32,
        /// The prompt or input.
        #[cfg_attr(feature = "typescript", tsify(type = "DaslLink"))]
        input: ItemRef,
    },
    /// A running turn ended.
    Finished {
        /// Turn being completed.
        #[cfg_attr(feature = "typescript", tsify(type = "number"))]
        turn: NonZeroU32,
        /// Final answer, absent for an interrupted or failed turn.
        #[serde(skip_serializing_if = "Option::is_none")]
        #[cfg_attr(feature = "typescript", tsify(type = "DaslLink"))]
        output: Option<ItemRef>,
    },
    /// An item was attached.
    Linked {
        /// The item.
        #[cfg_attr(feature = "typescript", tsify(type = "DaslLink"))]
        item: ItemRef,
    },
}

impl<Id: RootId> Record for Event<Id> {
    type Ref = EventRef;
    const NAME: &'static str = "event";

    fn validate(&self) -> Result<(), Error> {
        match self {
            Self::Requested { state, reason, .. } => check_reason(*state, *reason),
            _ => Ok(()),
        }
    }
}

fn is_zero(n: &u32) -> bool {
    *n == 0
}

fn check_reason(state: Goal, reason: Option<Reason>) -> Result<(), Error> {
    match (state, reason) {
        (Goal::Closed, None) => Err(invalid("reason", "closing needs a reason")),
        (Goal::Ready | Goal::Suspended, Some(_)) => {
            Err(invalid("reason", "only closing has a reason"))
        }
        _ => Ok(()),
    }
}

/// A change that the current state does not allow.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Snafu)]
#[snafu(crate_root(covalence_lib_error::snafu))]
#[non_exhaustive]
pub enum Conflict {
    /// Wrong wake generation or stale settlement.
    #[snafu(display("wrong sandbox generation"))]
    Epoch,
    /// Turn overlap, a skipped number or a stale completion.
    #[snafu(display("conflicting turn"))]
    Turn,
    /// The reason is missing or misplaced.
    #[snafu(display("only a close must have a reason"))]
    Reason,
    /// The first event is not a request for [`Goal::Ready`] with an expiry.
    #[snafu(display("expected a first request for ready with an expiry"))]
    NotStarted,
    /// A later request sets another expiry.
    #[snafu(display("only a confirmed renewal can extend the expiry"))]
    Expiry,
    /// The event names another sandbox or task.
    #[snafu(display("the event is for another root"))]
    Root,
    /// Another request is pending.
    #[snafu(display("a request for {pending} is pending"))]
    Pending {
        /// The state asked for.
        pending: Goal,
    },
    /// It is closed.
    #[snafu(display("it is closed"))]
    Closed,
    /// It is not ready, so it cannot be suspended or take items.
    #[snafu(display("it is not ready"))]
    NotReady,
    /// The provider settled a state that is not pending.
    #[snafu(display("{state} is not pending"))]
    NotPending {
        /// The state reported.
        state: Goal,
    },
}

/// What to do with an allowed request.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Admission {
    /// Append the request.
    New,
    /// The same request is pending or settled already. Append nothing.
    Repeat,
}

/// The state of one sandbox or task, computed from its events in order.
///
/// - Only one request is pending at a time. Closing is the exception: it
///   overtakes a pending request and takes effect at once.
/// - [`Self::apply`] refuses the late result of an overtaken request, so its
///   caller knows to release what the provider allocated.
/// - Closed is final.
///
/// ```
/// use covalence_app_tasks::{Record, SpecRef, event::*, task::TaskRoot};
/// use covalence_lib_cid::{Bdasl, Cid, Codec, HashFn};
///
/// let spec = SpecRef::new(Cid::<Bdasl>::of(Codec::Drisl, HashFn::Blake3, b"a spec"))?;
/// let root = TaskRoot::new(spec).link()?;
/// let mut task = Lifecycle::new(root);
/// let request = |state, reason, expires_at| Event::Requested { root, state, reason, expires_at, epoch:0 };
///
/// let expiry = "2026-01-31T09:30:00Z".parse()?;
/// task.apply(&request(Goal::Ready, None, Some(expiry)))?;
/// assert_eq!(task.state(), Some(State::Queued));
///
/// // Stopped before it started: the late start is refused.
/// task.apply(&request(Goal::Closed, Some(Reason::Stopped), None))?;
/// assert_eq!(task.state(), Some(State::Closed));
/// let late = Event::Settled { epoch:0, state: Goal::Ready };
/// assert_eq!(task.apply(&late), Err(Conflict::NotPending { state: Goal::Ready }));
///
/// assert!(!task.is_settled());
/// task.apply(&Event::Settled { epoch:0, state: Goal::Closed })?;
/// assert!(task.is_settled());
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Lifecycle<Id> {
    root: Id,
    started: Option<Started>,
    epoch: u32,
    turns: u32,
    active: Option<NonZeroU32>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Started {
    expires_at: Timestamp,
    requested: Goal,
    settled: bool,
    reason: Option<Reason>,
    items: Vec<ItemRef>,
}

impl<Id: RootId> Lifecycle<Id> {
    /// The lifecycle of a root with no events yet.
    pub fn new(root: Id) -> Self {
        Self {
            root,
            started: None,
            epoch: 0,
            turns: 0,
            active: None,
        }
    }

    /// Current wake generation.
    pub fn epoch(&self) -> u32 {
        self.epoch
    }

    /// Number of turns started.
    pub fn turns(&self) -> u32 {
        self.turns
    }

    /// Turn awaiting completion.
    pub fn active(&self) -> Option<NonZeroU32> {
        self.active
    }

    /// The sandbox or task.
    pub fn root(&self) -> Id {
        self.root
    }

    /// The current state, or `None` before the first request.
    pub fn state(&self) -> Option<State> {
        self.started.as_ref().map(|now| match now.requested {
            Goal::Closed => State::Closed,
            _ if !now.settled => State::Queued,
            Goal::Ready => State::Ready,
            Goal::Suspended => State::Suspended,
        })
    }

    /// Whether the provider confirmed the last request. For a closed root,
    /// this means the cleanup finished.
    pub fn is_settled(&self) -> bool {
        self.started.as_ref().is_some_and(|now| now.settled)
    }

    /// The last state asked for.
    pub fn requested(&self) -> Option<Goal> {
        self.started.as_ref().map(|now| now.requested)
    }

    /// Current deadline, including confirmed renewals.
    pub fn expires_at(&self) -> Option<Timestamp> {
        self.started.as_ref().map(|now| now.expires_at)
    }

    /// Why it closed.
    pub fn reason(&self) -> Option<Reason> {
        self.started.as_ref().and_then(|now| now.reason)
    }

    /// The attached items, in order and without repeats.
    pub fn items(&self) -> &[ItemRef] {
        self.started.as_ref().map_or(&[], |now| &now.items)
    }

    /// Decide whether a request for a state is allowed now.
    pub fn admit(&self, state: Goal) -> Result<Admission, Conflict> {
        let Some(now) = &self.started else {
            return match state {
                Goal::Ready => Ok(Admission::New),
                _ => Err(Conflict::NotStarted),
            };
        };
        if self.active.is_some() && state == Goal::Suspended {
            return Err(Conflict::Turn);
        }
        match (now.requested, state) {
            (current, state) if current == state => Ok(Admission::Repeat),
            (Goal::Closed, _) => Err(Conflict::Closed),
            (_, Goal::Closed) => Ok(Admission::New),
            (pending, _) if !now.settled => Err(Conflict::Pending { pending }),
            _ => Ok(Admission::New),
        }
    }

    /// Apply the next event of the log. A refused event changes nothing.
    pub fn apply(&mut self, event: &Event<Id>) -> Result<(), Conflict> {
        match *event {
            Event::Requested {
                root,
                state,
                reason,
                expires_at,
                epoch,
            } => {
                check_reason(state, reason).map_err(|_| Conflict::Reason)?;
                if root != self.root {
                    return Err(Conflict::Root);
                }
                let admission = self.admit(state)?;
                let waking = self.requested() == Some(Goal::Suspended) && state == Goal::Ready;
                if Some(epoch) != self.epoch.checked_add(u32::from(waking)) {
                    return Err(Conflict::Epoch);
                }
                match (&mut self.started, expires_at) {
                    (None, None) => return Err(Conflict::NotStarted),
                    (Some(_), Some(_)) => return Err(Conflict::Expiry),
                    (started @ None, Some(expires_at)) => {
                        *started = Some(Started {
                            expires_at,
                            requested: state,
                            settled: false,
                            reason,
                            items: Vec::new(),
                        });
                    }
                    (Some(now), None) if admission == Admission::New => {
                        now.requested = state;
                        now.settled = false;
                        now.reason = reason;
                    }
                    (Some(_), None) => {}
                }
                self.epoch = epoch;
                if state == Goal::Closed {
                    self.active = None;
                }
            }
            Event::Settled { epoch, .. } if epoch != self.epoch => return Err(Conflict::Epoch),
            Event::Settled { state, .. } => match &mut self.started {
                Some(now) if now.requested == state && !now.settled => now.settled = true,
                _ => return Err(Conflict::NotPending { state }),
            },
            Event::Renewed { expires_at } => {
                let now = self.started.as_mut().ok_or(Conflict::NotStarted)?;
                if now.requested == Goal::Closed {
                    return Err(Conflict::Closed);
                }
                if expires_at <= now.expires_at {
                    return Err(Conflict::Expiry);
                }
                now.expires_at = expires_at;
            }
            Event::Began { turn, .. } => {
                if self.state() != Some(State::Ready) {
                    return Err(Conflict::NotReady);
                }
                if self.active.is_some() || self.turns.checked_add(1) != Some(turn.get()) {
                    return Err(Conflict::Turn);
                }
                self.active = Some(turn);
                self.turns = turn.get();
            }
            Event::Finished { turn, .. } => {
                if self.active != Some(turn) {
                    return Err(Conflict::Turn);
                }
                self.active = None;
            }
            Event::Linked { item } => {
                if self.state() != Some(State::Ready) {
                    return Err(Conflict::NotReady);
                }
                if let Some(now) = &mut self.started
                    && !now.items.contains(&item)
                {
                    now.items.push(item);
                }
            }
        }
        Ok(())
    }
}

/// What a client sees of a sandbox or task, as JSON over HTTP.
///
/// Links are CID text in JSON. In records they are native links.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    crate = "covalence_lib_serde::serde",
    rename_all = "camelCase",
    deny_unknown_fields,
    bound(serialize = "Id: Serialize", deserialize = "Id: Deserialize<'de>")
)]
#[cfg_attr(feature = "typescript", derive(tsify::Tsify))]
pub struct View<Id> {
    /// The sandbox or task.
    pub id: Id,
    /// The current state.
    pub state: State,
    /// When it expires.
    #[cfg_attr(feature = "typescript", tsify(type = "string"))]
    pub expires_at: Timestamp,
    /// Whether it can be suspended.
    pub can_suspend: bool,
    /// The services it offers.
    pub services: Vec<Service>,
    /// The latest stored event.
    #[cfg_attr(feature = "typescript", tsify(type = "string"))]
    pub head: EventRef,
    /// The place of that event in the log.
    #[cfg_attr(feature = "typescript", tsify(type = "number"))]
    pub position: std::num::NonZeroU64,
}
