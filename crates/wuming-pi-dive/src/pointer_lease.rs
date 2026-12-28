//! Non-exclusive system pointer lease inspired by `sayhand/src/pointer_lease.rs`.
//!
//! The OS mouse pointer belongs to the user. In Drive mode, Pi-Dive borrows the real cursor
//! only for the brief milliseconds of a click/scroll/drag and returns it immediately to `home`.
//! Any real mouse movement made by the user during the loan is accumulated into `home` and
//! applied when the cursor returns, so the user never feels the pointer fighting them.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

pub type ScreenPoint = (i32, i32);

#[derive(Clone, Copy, Debug, PartialEq)]
enum HoldState {
    Free,
    Borrowed(Instant),
    /// Hovering at a target (`move X Y`) until the user moves their mouse or the next step runs.
    Parked,
}

#[derive(Debug)]
struct LeaseInner {
    hold: HoldState,
    home: ScreenPoint,
    last_user_move: Option<Instant>,
}

/// Decision returned to the low-level mouse hook for a real (non-injected) mouse event.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct HookVerdict {
    /// Swallow this event from foreground apps so it does not hit the agent's temporary click target.
    pub swallow: bool,
    /// Snap the system cursor back to this position right away (e.g. if a loan expired).
    pub warp_to: Option<ScreenPoint>,
}

pub struct PointerLease {
    inner: Mutex<LeaseInner>,
    keys_held: AtomicBool,
}

impl Default for PointerLease {
    fn default() -> Self {
        Self {
            inner: Mutex::new(LeaseInner {
                hold: HoldState::Free,
                home: (0, 0),
                last_user_move: None,
            }),
            keys_held: AtomicBool::new(false),
        }
    }
}

impl PointerLease {
    /// True if the user moved the physical mouse within `still_gap`.
    pub fn user_moving(&self, still_gap: Duration) -> bool {
        self.inner
            .lock()
            .ok()
            .and_then(|s| s.last_user_move)
            .is_some_and(|t| t.elapsed() < still_gap)
    }

    /// True if a loan is currently active.
    pub fn is_borrowed(&self) -> bool {
        self.inner
            .lock()
            .ok()
            .is_some_and(|s| matches!(s.hold, HoldState::Borrowed(_)))
    }

    /// Begin borrowing the physical cursor. `read_cursor` is called while holding the lock
    /// so user movement during handoff cannot be lost.
    pub fn begin(&self, read_cursor: impl FnOnce() -> ScreenPoint, max_duration: Duration) {
        if let Ok(mut s) = self.inner.lock() {
            if matches!(s.hold, HoldState::Free) {
                s.home = read_cursor();
            }
            s.hold = HoldState::Borrowed(Instant::now() + max_duration);
        }
    }

    /// Extend an active loan (e.g. during a drag).
    pub fn extend(&self, max_duration: Duration) {
        if let Ok(mut s) = self.inner.lock() {
            if matches!(s.hold, HoldState::Borrowed(_)) {
                s.hold = HoldState::Borrowed(Instant::now() + max_duration);
            }
        }
    }

    /// Park the cursor at the current target (for `move X Y` hover) until the user moves
    /// their mouse or the next step finishes. Home remains the user's original resting spot.
    pub fn park(&self) {
        if let Ok(mut s) = self.inner.lock() {
            if matches!(s.hold, HoldState::Borrowed(_)) {
                s.hold = HoldState::Parked;
            }
        }
    }

    /// Current home position (including accumulated user deltas while borrowed or parked).
    pub fn home(&self) -> Option<ScreenPoint> {
        self.inner.lock().ok().and_then(|s| match s.hold {
            HoldState::Free => None,
            HoldState::Borrowed(_) | HoldState::Parked => Some(s.home),
        })
    }

    /// Finish the loan/park and return the final home position to restore the cursor to.
    pub fn end(&self) -> Option<ScreenPoint> {
        self.inner.lock().ok().and_then(|mut s| {
            let home = match s.hold {
                HoldState::Free => None,
                HoldState::Borrowed(_) | HoldState::Parked => Some(s.home),
            };
            s.hold = HoldState::Free;
            home
        })
    }

    pub fn set_keys_held(&self, down: bool) {
        self.keys_held.store(down, Ordering::Relaxed);
    }

    pub fn keys_held(&self) -> bool {
        self.keys_held.load(Ordering::Relaxed)
    }

    // ---- Low-level mouse hook entrypoints (called for real user events only) ----

    pub fn on_user_move(&self, delta: ScreenPoint, now: Instant) -> HookVerdict {
        let Ok(mut s) = self.inner.lock() else {
            return HookVerdict::default();
        };
        s.last_user_move = Some(now);
        match s.hold {
            HoldState::Free => HookVerdict::default(),
            HoldState::Parked => {
                // User moved the physical mouse while hovered: immediately release park and warp back
                // to the user's home + their fresh delta so the pointer feels completely natural!
                s.home = (s.home.0.saturating_add(delta.0), s.home.1.saturating_add(delta.1));
                let dest = s.home;
                s.hold = HoldState::Free;
                HookVerdict {
                    swallow: true,
                    warp_to: Some(dest),
                }
            }
            HoldState::Borrowed(until) => {
                s.home = (s.home.0.saturating_add(delta.0), s.home.1.saturating_add(delta.1));
                if now < until {
                    HookVerdict {
                        swallow: true,
                        warp_to: None,
                    }
                } else {
                    s.hold = HoldState::Free;
                    HookVerdict {
                        swallow: true,
                        warp_to: Some(s.home),
                    }
                }
            }
        }
    }

    /// A physical user click or wheel event during a brief loan would hit the agent's target
    /// instead of where the user's cursor actually was, so swallow it while the loan returns.
    pub fn on_user_press(&self, now: Instant) -> HookVerdict {
        let Ok(mut s) = self.inner.lock() else {
            return HookVerdict::default();
        };
        match s.hold {
            HoldState::Free => HookVerdict::default(),
            HoldState::Parked => {
                let dest = s.home;
                s.hold = HoldState::Free;
                HookVerdict {
                    swallow: false,
                    warp_to: Some(dest),
                }
            }
            HoldState::Borrowed(until) if now < until => HookVerdict {
                swallow: true,
                warp_to: None,
            },
            HoldState::Borrowed(_) => {
                s.hold = HoldState::Free;
                HookVerdict {
                    swallow: true,
                    warp_to: Some(s.home),
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn user_motion_during_loan_is_preserved_on_return() {
        let lease = PointerLease::default();
        let now = Instant::now();
        assert_eq!(lease.on_user_move((4, 4), now), HookVerdict::default());
        assert!(lease.user_moving(Duration::from_secs(1)));

        lease.begin(|| (100, 200), Duration::from_secs(2));
        assert_eq!(
            lease.on_user_move((10, -5), now),
            HookVerdict {
                swallow: true,
                warp_to: None
            }
        );
        assert_eq!(
            lease.on_user_move((6, 3), now),
            HookVerdict {
                swallow: true,
                warp_to: None
            }
        );
        assert_eq!(lease.home(), Some((116, 198)));
        assert_eq!(lease.end(), Some((116, 198)));
        assert_eq!(lease.end(), None);
    }

    #[test]
    fn expired_loan_self_heals_and_warps_back() {
        let lease = PointerLease::default();
        lease.begin(|| (50, 60), Duration::ZERO);
        let verdict = lease.on_user_move((5, -2), Instant::now() + Duration::from_millis(5));
        assert_eq!(
            verdict,
            HookVerdict {
                swallow: true,
                warp_to: Some((55, 58))
            }
        );
        assert!(!lease.is_borrowed());
    }

    #[test]
    fn user_click_during_loan_never_hits_agent_target() {
        let lease = PointerLease::default();
        let now = Instant::now();
        lease.begin(|| (10, 20), Duration::from_secs(2));
        assert_eq!(
            lease.on_user_press(now),
            HookVerdict {
                swallow: true,
                warp_to: None
            }
        );
        assert_eq!(lease.end(), Some((10, 20)));
    }

    #[test]
    fn parked_hover_stays_until_user_moves_mouse_then_warps_home_with_delta() {
        let lease = PointerLease::default();
        let now = Instant::now();
        lease.begin(|| (300, 400), Duration::from_secs(2));
        lease.park();
        assert_eq!(lease.home(), Some((300, 400)));
        let v = lease.on_user_move((15, -10), now);
        assert_eq!(
            v,
            HookVerdict {
                swallow: true,
                warp_to: Some((315, 390))
            }
        );
        assert_eq!(lease.home(), None);
    }
}
