//! The options sleeve's session slots and the single authority that may open
//! an options position. At most one slot holds authority; a slot that ends
//! with an open position hands off and flattens before the next slot starts.

use super::{BookError, BookResult, ExitReason, named_enum};
use serde::{Deserialize, Serialize};

named_enum!(
    /// One trading window of the options sleeve.
    SessionSlot, "session_slot_unknown" {
        Open => "open",
        Midday => "midday",
        Afternoon => "afternoon",
    }
);

/// One slot's minutes since midnight IST: entries in
/// `entry_from..entry_until`, then exits only until `flatten_at`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SlotWindow {
    pub slot: SessionSlot,
    pub entry_from: u32,
    pub entry_until: u32,
    pub flatten_at: u32,
}

/// The three windows in session order. Only [`SlotSchedule::new`] builds
/// one, so every schedule in the program is sorted and non-overlapping.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "[SlotWindow; 3]", into = "[SlotWindow; 3]")]
pub struct SlotSchedule([SlotWindow; 3]);

/// What the options sleeve may do at one minute.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SlotPhase {
    /// New entries allowed for this slot.
    Entry(SessionSlot),
    /// Exits only; the slot's entry window has closed.
    Manage(SessionSlot),
    Closed,
}

const fn hm(hour: u32, minute: u32) -> u32 {
    hour * 60 + minute
}

/// Minutes after the final slot's `flatten_at` before an unclosed options lot
/// is declared stuck (15:15 -> 15:25 IST on the default NSE schedule).
const STUCK_GRACE_MINUTES: u32 = 10;

impl SlotSchedule {
    /// The NSE default: 09:20–10:30, 10:45–13:00, 13:15–14:55, flattening at
    /// 10:45, 13:15 and 15:15, with stuck cutoff at 15:25.
    pub const NSE: Self = Self([
        SlotWindow {
            slot: SessionSlot::Open,
            entry_from: hm(9, 20),
            entry_until: hm(10, 30),
            flatten_at: hm(10, 45),
        },
        SlotWindow {
            slot: SessionSlot::Midday,
            entry_from: hm(10, 45),
            entry_until: hm(13, 0),
            flatten_at: hm(13, 15),
        },
        SlotWindow {
            slot: SessionSlot::Afternoon,
            entry_from: hm(13, 15),
            entry_until: hm(14, 55),
            flatten_at: hm(15, 15),
        },
    ]);

    pub fn new(windows: [SlotWindow; 3]) -> BookResult<Self> {
        for (index, window) in windows.iter().enumerate() {
            if window.slot != SessionSlot::ALL[index] {
                return Err(BookError("slot_order_invalid"));
            }
            if !(window.entry_from < window.entry_until && window.entry_until <= window.flatten_at)
                || window.flatten_at > hm(24, 0)
            {
                return Err(BookError("slot_window_invalid"));
            }
            if windows
                .get(index + 1)
                .is_some_and(|next| window.flatten_at > next.entry_from)
            {
                return Err(BookError("slot_windows_overlap"));
            }
        }
        Ok(Self(windows))
    }

    pub fn windows(&self) -> &[SlotWindow; 3] {
        &self.0
    }

    /// The configured window for one session slot.
    pub fn window(&self, slot: SessionSlot) -> SlotWindow {
        match slot {
            SessionSlot::Open => self.0[0],
            SessionSlot::Midday => self.0[1],
            SessionSlot::Afternoon => self.0[2],
        }
    }

    /// The session cutoff: an options position still open here after the final
    /// flatten window is declared stuck.
    pub fn cutoff(&self) -> u32 {
        self.0[2]
            .flatten_at
            .saturating_add(STUCK_GRACE_MINUTES)
            .min(hm(24, 0))
    }

    pub fn at(&self, minute: u32) -> SlotPhase {
        for window in &self.0 {
            if (window.entry_from..window.entry_until).contains(&minute) {
                return SlotPhase::Entry(window.slot);
            }
            if (window.entry_until..window.flatten_at).contains(&minute) {
                return SlotPhase::Manage(window.slot);
            }
        }
        SlotPhase::Closed
    }
}

impl TryFrom<[SlotWindow; 3]> for SlotSchedule {
    type Error = BookError;

    fn try_from(windows: [SlotWindow; 3]) -> BookResult<Self> {
        Self::new(windows)
    }
}

impl From<SlotSchedule> for [SlotWindow; 3] {
    fn from(schedule: SlotSchedule) -> Self {
        schedule.0
    }
}

impl Default for SlotSchedule {
    fn default() -> Self {
        Self::NSE
    }
}

/// Who may open an options position. `generation` counts grants, so a decision
/// taken under one grant cannot act under the next.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum OptionsAuthority {
    Active {
        slot: SessionSlot,
        generation: u64,
    },
    Handoff {
        from: SessionSlot,
        since_ms: i64,
        generation: u64,
    },
    Idle {
        generation: u64,
    },
    /// Terminal for the session: a position outlived the cutoff, or was open
    /// with no slot to own it. Rollover resets it to `Idle`.
    Stuck {
        since_ms: i64,
        generation: u64,
    },
}

/// One authority step and whether it left a position stuck.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AuthorityChange {
    pub before: OptionsAuthority,
    pub after: OptionsAuthority,
}

impl AuthorityChange {
    pub fn became_stuck(&self) -> bool {
        matches!(self.after, OptionsAuthority::Stuck { .. })
            && !matches!(self.before, OptionsAuthority::Stuck { .. })
    }
}

impl OptionsAuthority {
    pub const START: Self = Self::Idle { generation: 0 };

    pub fn generation(self) -> u64 {
        match self {
            Self::Active { generation, .. }
            | Self::Handoff { generation, .. }
            | Self::Idle { generation }
            | Self::Stuck { generation, .. } => generation,
        }
    }

    pub fn state_name(self) -> &'static str {
        match self {
            Self::Active { .. } => "active",
            Self::Handoff { .. } => "handoff",
            Self::Idle { .. } => "idle",
            Self::Stuck { .. } => "stuck",
        }
    }

    /// The slot an `Active` or `Handoff` authority names.
    pub fn slot(self) -> Option<SessionSlot> {
        match self {
            Self::Active { slot, .. } => Some(slot),
            Self::Handoff { from, .. } => Some(from),
            Self::Idle { .. } | Self::Stuck { .. } => None,
        }
    }

    pub fn since_ms(self) -> Option<i64> {
        match self {
            Self::Handoff { since_ms, .. } | Self::Stuck { since_ms, .. } => Some(since_ms),
            Self::Active { .. } | Self::Idle { .. } => None,
        }
    }

    /// The inverse of `(state_name, slot, since_ms, generation)`.
    pub fn from_parts(
        state: &str,
        slot: Option<SessionSlot>,
        since_ms: Option<i64>,
        generation: u64,
    ) -> BookResult<Self> {
        match (state, slot, since_ms) {
            ("active", Some(slot), None) => Ok(Self::Active { slot, generation }),
            ("handoff", Some(from), Some(since_ms)) => Ok(Self::Handoff {
                from,
                since_ms,
                generation,
            }),
            ("idle", None, None) => Ok(Self::Idle { generation }),
            ("stuck", None, Some(since_ms)) => Ok(Self::Stuck {
                since_ms,
                generation,
            }),
            _ => Err(BookError("authority_invalid")),
        }
    }

    /// The next authority at `minute`, given whether the options sleeve is
    /// flat. During `Manage(slot)` (`entry_until..flatten_at`) an open lot
    /// keeps its slot active for stops/targets while `may_enter` blocks new
    /// entries; at `flatten_at` an open lot moves to `Handoff` (`SlotEnd`
    /// forced exit). A new slot is granted only when flat, and only the slot
    /// whose entry window contains `minute`; never the "next" slot by order.
    pub fn advance(self, schedule: &SlotSchedule, minute: u32, now_ms: i64, flat: bool) -> Self {
        let generation = self.generation();
        if matches!(self, Self::Stuck { .. }) {
            return self;
        }
        if !flat && minute >= schedule.cutoff() {
            return Self::Stuck {
                since_ms: now_ms,
                generation,
            };
        }
        match self {
            Self::Active { slot, .. } if schedule.at(minute) == SlotPhase::Entry(slot) => self,
            Self::Active { slot, .. }
                if !flat && schedule.at(minute) == SlotPhase::Manage(slot) =>
            {
                self
            }
            Self::Active { slot, .. } if !flat => Self::Handoff {
                from: slot,
                since_ms: now_ms,
                generation,
            },
            Self::Handoff { .. } if !flat => self,
            Self::Idle { .. } if !flat => Self::Stuck {
                since_ms: now_ms,
                generation,
            },
            _ => match schedule.at(minute) {
                SlotPhase::Entry(slot) => Self::Active {
                    slot,
                    generation: generation + 1,
                },
                SlotPhase::Manage(_) | SlotPhase::Closed => Self::Idle { generation },
            },
        }
    }

    /// The slot that may open a position now, if any.
    pub fn may_enter(self, schedule: &SlotSchedule, minute: u32) -> Option<SessionSlot> {
        match self {
            Self::Active { slot, .. } if schedule.at(minute) == SlotPhase::Entry(slot) => {
                Some(slot)
            }
            _ => None,
        }
    }

    /// The exit protection must take for every open options lot now.
    pub fn exit_due(self) -> Option<ExitReason> {
        match self {
            Self::Handoff { .. } | Self::Stuck { .. } => Some(ExitReason::SlotEnd),
            Self::Active { .. } | Self::Idle { .. } => None,
        }
    }

    /// The authority a new session starts with.
    pub fn next_session(self) -> Self {
        Self::Idle {
            generation: self.generation() + 1,
        }
    }
}
