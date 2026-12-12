//! The life of an input capture session as the portal defines it, without Wayland: whether it
//! is enabled, whether a capture is under way, and which activation ids are still current. The
//! Wayland thread asks the [`Machine`] what a request or an event means and does what the
//! returned [`Effect`]s say, in order.
//!
//! ```text
//!            enable                     a barrier is crossed
//!  Idle  ────────────▶  Enabled  ───────────────────────────▶  Active(id)
//!   ▲  ◀──────────────     ▲  ◀──────────────────────────────      │
//!   │       disable        │     release(id), or the compositor    │
//!   │                      │     ending the capture                │
//!   └──────────────────────┴───────────────────────────────────────┘
//!            disable / close / new barriers / new zones
//! ```
//!
//! The portal says what the app did not itself cause. A `Release` or `Disable` of the app's
//! is answered by its return, so the capture it ends is not announced with `Deactivated`
//! (nor `Disabled` sent for a `Disable`); a capture the compositor takes away, or a session
//! it disables, is.
//!
//! An activation id names one capture: [`Machine::release`] with any other id (an older
//! capture the app is still answering) changes nothing.

/// What the thread has to do, in the order given.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Effect {
    /// Put the strips of the current barriers on screen.
    Raise,
    /// Take them down again.
    Lower,
    /// Start capturing: lock the pointer, take the keyboard, begin the EIS sequence.
    Capture { id: u32, barrier_id: u32 },
    /// Stop capturing: lift what is held, give the pointer and keyboard back, end the
    /// sequence, and, when `tell` is set, tell the app (`Deactivated`).
    Release { id: u32, tell: bool },
    /// Tell the app the session no longer captures anything (`Disabled`).
    Disabled,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Active {
    id: u32,
}

/// The state of one session.
#[derive(Debug, Default)]
pub struct Machine {
    enabled: bool,
    active: Option<Active>,
    /// The id the last capture had; 0 before any.
    last_id: u32,
}

impl Machine {
    pub fn new() -> Self {
        Self::default()
    }

    /// The app calls `Enable`: barriers start to trigger. Enabling twice does nothing.
    pub fn enable(&mut self) -> Vec<Effect> {
        if self.enabled {
            return Vec::new();
        }
        self.enabled = true;
        vec![Effect::Raise]
    }

    /// The app calls `Disable`, or sets other barriers, which is the same for a session that
    /// has to be enabled again: nothing is captured until the next `Enable`, and a capture
    /// under way ends. Nothing is announced, the app asked for it.
    pub fn disable(&mut self) -> Vec<Effect> {
        if !self.enabled {
            return Vec::new();
        }
        self.enabled = false;
        let mut effects = self.end(false);
        effects.push(Effect::Lower);
        effects
    }

    /// The barriers cannot stay as they are for a reason of the compositor's (the monitors
    /// changed): the capture under way is announced as over, the session is disabled and the
    /// app is told.
    pub fn invalidated(&mut self) -> Vec<Effect> {
        if !self.enabled {
            return Vec::new();
        }
        self.enabled = false;
        let mut effects = self.end(true);
        effects.push(Effect::Lower);
        effects.push(Effect::Disabled);
        effects
    }

    /// The pointer crossed the barrier `barrier_id`. Only an enabled session with no capture
    /// under way starts one; a second barrier hit during a capture is ignored.
    pub fn crossed(&mut self, barrier_id: u32) -> Vec<Effect> {
        if !self.enabled || self.active.is_some() {
            return Vec::new();
        }
        // 0 is not an id: it is what an unset activation would look like.
        self.last_id = self.last_id.checked_add(1).unwrap_or(1);
        let id = self.last_id;
        self.active = Some(Active { id });
        vec![Effect::Capture { id, barrier_id }]
    }

    /// The app calls `Release` for the capture `id`, which it knows is over. A capture that
    /// is already over (and perhaps replaced by another) is not touched.
    pub fn release(&mut self, id: u32) -> Vec<Effect> {
        match self.active {
            Some(active) if active.id == id => self.end(false),
            _ => Vec::new(),
        }
    }

    /// The compositor took the capture away (the pointer left, the lock was dropped, the
    /// strip was closed). The session stays enabled.
    pub fn lost(&mut self) -> Vec<Effect> {
        self.end(true)
    }

    /// The session is closed: nothing stays on screen. No signal, nobody listens.
    pub fn close(&mut self) -> Vec<Effect> {
        self.disable()
    }

    fn end(&mut self, tell: bool) -> Vec<Effect> {
        match self.active.take() {
            Some(Active { id }) => vec![Effect::Release { id, tell }],
            None => Vec::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nothing_is_captured_before_enable() {
        let mut m = Machine::new();
        assert_eq!(m.crossed(1), []);
        assert_eq!(m.active.map(|a| a.id), None);
        assert_eq!(m.release(1), []);
        assert_eq!(m.disable(), []);
    }

    #[test]
    fn enable_raises_the_strips_once() {
        let mut m = Machine::new();
        assert_eq!(m.enable(), [Effect::Raise]);
        assert_eq!(m.enable(), []);
        assert!(m.enabled);
    }

    #[test]
    fn crossing_a_barrier_captures_and_release_ends_it() {
        let mut m = Machine::new();
        m.enable();
        let [Effect::Capture { id, barrier_id }] = m.crossed(4)[..] else {
            panic!("a capture starts");
        };
        assert_eq!(barrier_id, 4);
        assert_eq!(m.active.map(|a| a.id), Some(id));
        assert_eq!(m.release(id), [Effect::Release { id, tell: false }]);
        assert_eq!(m.active.map(|a| a.id), None);
        assert!(m.enabled, "releasing leaves the session enabled");
        // It can be triggered again, under a new id.
        let [Effect::Capture { id: next, .. }] = m.crossed(4)[..] else {
            panic!("a second capture starts");
        };
        assert_ne!(next, id);
    }

    #[test]
    fn a_barrier_crossed_during_a_capture_is_ignored() {
        let mut m = Machine::new();
        m.enable();
        let first = m.crossed(1);
        assert_eq!(first.len(), 1);
        assert_eq!(m.crossed(2), []);
    }

    #[test]
    fn a_stale_activation_id_changes_nothing() {
        let mut m = Machine::new();
        m.enable();
        let [Effect::Capture { id: old, .. }] = m.crossed(1)[..] else {
            panic!("captured");
        };
        m.release(old);
        let [Effect::Capture { id: current, .. }] = m.crossed(1)[..] else {
            panic!("captured again");
        };
        // The app answers the first capture late.
        assert_eq!(m.release(old), []);
        assert_eq!(m.active.map(|a| a.id), Some(current));
        assert_eq!(m.release(current + 1), []);
        assert_eq!(m.active.map(|a| a.id), Some(current));
        assert_eq!(
            m.release(current),
            [Effect::Release {
                id: current,
                tell: false
            }]
        );
    }

    #[test]
    fn disable_ends_the_capture_and_lowers_the_strips_without_a_word() {
        let mut m = Machine::new();
        m.enable();
        let [Effect::Capture { id, .. }] = m.crossed(1)[..] else {
            panic!("captured");
        };
        assert_eq!(
            m.disable(),
            [Effect::Release { id, tell: false }, Effect::Lower]
        );
        assert!(!m.enabled);
        assert_eq!(m.crossed(1), [], "disabled sessions capture nothing");
        assert_eq!(m.disable(), []);
        assert_eq!(m.enable(), [Effect::Raise]);
    }

    #[test]
    fn disable_while_idle_only_lowers() {
        let mut m = Machine::new();
        assert_eq!(m.disable(), []);
        m.enable();
        assert_eq!(m.disable(), [Effect::Lower]);
    }

    #[test]
    fn a_session_the_compositor_invalidates_announces_the_end_and_is_disabled() {
        let mut m = Machine::new();
        assert_eq!(
            m.invalidated(),
            [],
            "a disabled session has nothing to lose"
        );
        m.enable();
        assert_eq!(m.invalidated(), [Effect::Lower, Effect::Disabled]);
        m.enable();
        let [Effect::Capture { id, .. }] = m.crossed(1)[..] else {
            panic!("captured");
        };
        assert_eq!(
            m.invalidated(),
            [
                Effect::Release { id, tell: true },
                Effect::Lower,
                Effect::Disabled
            ]
        );
    }

    #[test]
    fn the_compositor_ending_a_capture_keeps_the_session_enabled() {
        let mut m = Machine::new();
        m.enable();
        let [Effect::Capture { id, .. }] = m.crossed(1)[..] else {
            panic!("captured");
        };
        assert_eq!(m.lost(), [Effect::Release { id, tell: true }]);
        assert!(m.enabled);
        assert_eq!(m.lost(), [], "nothing is lost twice");
        // The app's own Release for it, which crossed with the loss, is stale.
        assert_eq!(m.release(id), []);
    }

    #[test]
    fn closing_takes_everything_down() {
        let mut m = Machine::new();
        m.enable();
        let [Effect::Capture { id, .. }] = m.crossed(1)[..] else {
            panic!("captured");
        };
        assert_eq!(
            m.close(),
            [Effect::Release { id, tell: false }, Effect::Lower]
        );
        assert_eq!(m.close(), []);
        assert_eq!(m.crossed(1), []);
    }

    #[test]
    fn activation_ids_increase_and_skip_zero_when_they_wrap() {
        let mut m = Machine::new();
        m.enable();
        m.last_id = u32::MAX - 1;
        let [Effect::Capture { id: a, .. }] = m.crossed(1)[..] else {
            panic!("captured");
        };
        assert_eq!(a, u32::MAX);
        m.release(a);
        let [Effect::Capture { id: b, .. }] = m.crossed(1)[..] else {
            panic!("captured");
        };
        assert_eq!(b, 1);
    }
}
