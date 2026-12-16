use std::collections::{HashMap, HashSet};

use input_event::scancode;

use crate::{Position, enter_bind::EnterBindTracker};

/// Who received the key-down of a key that is still held.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum KeyOwner {
    /// passed on to this machine
    Local,
    /// forwarded to the remote client
    Remote,
    /// swallowed by an enter-bind or held past the end of a capture
    Nobody,
}

/// What the keyboard hook does with a key event.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Route {
    /// pass it on to this machine
    Local,
    /// forward it to the active client
    Forward,
    /// drop it
    Swallow,
    /// drop it and begin capture at this position
    Enter(Position),
}

/// Decides where each key event seen by the low-level keyboard hook
/// goes.
///
/// A held key never transfers to a different client. The hook reports
/// auto-repeat as a plain `WM_KEYDOWN` with nothing to tell it apart,
/// so remembering held keys is also the only way to recognise a
/// repeat. Without this, a key bound both as `release_bind` and as an
/// enter-bind flip-flops while held: after each transition its next
/// repeat looks like a fresh press of the bind for the opposite
/// direction.
#[derive(Debug, Default)]
pub(crate) struct KeyRouter {
    held: HashMap<scancode::Linux, KeyOwner>,
    enter_binds: EnterBindTracker,
}

impl KeyRouter {
    pub(crate) fn set_enter_binds(&mut self, binds: HashMap<Position, Vec<scancode::Linux>>) {
        self.enter_binds.set_binds(binds);
    }

    /// Capture began by crossing an edge. Keys held now stop being
    /// observed by the enter-bind tracker, so it must forget them.
    pub(crate) fn capture_began(&mut self) {
        self.enter_binds.clear();
    }

    /// The old client gets synthetic releases. Ignore subsequent repeats
    /// and the physical release even if another capture has started.
    pub(crate) fn capture_ended(&mut self) {
        for owner in self.held.values_mut() {
            if *owner == KeyOwner::Remote {
                *owner = KeyOwner::Nobody;
            }
        }
    }

    /// Route one key event. `capturing` is whether a client is active,
    /// `clients` the positions that have a client.
    pub(crate) fn route(
        &mut self,
        key: scancode::Linux,
        pressed: bool,
        capturing: bool,
        clients: &HashSet<Position>,
        queue_begin: impl FnOnce(Position) -> bool,
    ) -> Route {
        let owner = if pressed {
            self.held.get(&key).copied()
        } else {
            self.held.remove(&key)
        };
        match (owner, capturing) {
            // A key pressed locally before capture began: its release
            // must still reach this machine or the key stays stuck down
            // here. Its repeats reach nobody: the remote never saw the
            // key go down.
            (Some(KeyOwner::Local), true) if pressed => Route::Swallow,
            (Some(KeyOwner::Local), _) => {
                if !capturing {
                    self.enter_binds.key_event(key, pressed, clients);
                }
                Route::Local
            }
            (Some(KeyOwner::Remote), true) => Route::Forward,
            // Capture was released while the key was held. The remote
            // has already been sent a key-up for it, and this machine
            // never saw it go down.
            (Some(KeyOwner::Remote), false) => Route::Swallow,
            (Some(KeyOwner::Nobody), _) => Route::Swallow,
            (None, true) => {
                if pressed {
                    self.held.insert(key, KeyOwner::Remote);
                }
                Route::Forward
            }
            (None, false) => match self
                .enter_binds
                .key_event(key, pressed, clients)
                .filter(|&pos| queue_begin(pos))
            {
                Some(pos) => {
                    self.held.insert(key, KeyOwner::Nobody);
                    // the bind's keys are still physically down
                    self.enter_binds.clear();
                    Route::Enter(pos)
                }
                None => {
                    if pressed {
                        self.held.insert(key, KeyOwner::Local);
                    }
                    Route::Local
                }
            },
        }
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use input_event::scancode::Linux::{
        KeyA, KeyLeftAlt, KeyLeftCtrl, KeyLeftShift, KeyRight, KeyScrollLock,
    };

    /// The keyboard hook plus the part of the capture task that matters
    /// here: forwarded keys are tracked and the release bind releases
    /// capture once all of its keys are held.
    struct Sim {
        router: KeyRouter,
        clients: HashSet<Position>,
        release_bind: Vec<scancode::Linux>,
        active: Option<Position>,
        forwarded_pressed: HashSet<scancode::Linux>,
        enters: usize,
        releases: usize,
    }

    impl Sim {
        fn new(
            release_bind: &[scancode::Linux],
            enter_binds: &[(Position, &[scancode::Linux])],
        ) -> Self {
            let mut router = KeyRouter::default();
            router.set_enter_binds(
                enter_binds
                    .iter()
                    .map(|(pos, keys)| (*pos, keys.to_vec()))
                    .collect(),
            );
            Self {
                router,
                clients: HashSet::from([Position::Right]),
                release_bind: release_bind.to_vec(),
                active: None,
                forwarded_pressed: HashSet::new(),
                enters: 0,
                releases: 0,
            }
        }

        fn key(&mut self, key: scancode::Linux, pressed: bool) -> Route {
            let route =
                self.router
                    .route(key, pressed, self.active.is_some(), &self.clients, |_| true);
            match route {
                Route::Enter(pos) => {
                    self.active = Some(pos);
                    self.enters += 1;
                }
                Route::Forward => {
                    if pressed {
                        self.forwarded_pressed.insert(key);
                    } else {
                        self.forwarded_pressed.remove(&key);
                    }
                    if self
                        .release_bind
                        .iter()
                        .all(|k| self.forwarded_pressed.contains(k))
                    {
                        self.forwarded_pressed.clear();
                        self.router.capture_ended();
                        self.active = None;
                        self.releases += 1;
                    }
                }
                Route::Local | Route::Swallow => {}
            }
            route
        }

        /// key down, `repeats` auto-repeats, key up
        fn hold(&mut self, key: scancode::Linux, repeats: usize) -> Vec<Route> {
            let mut routes = vec![self.key(key, true)];
            for _ in 0..repeats {
                routes.push(self.key(key, true));
            }
            routes.push(self.key(key, false));
            routes
        }
    }

    fn scroll_lock_both_ways() -> Sim {
        Sim::new(&[KeyScrollLock], &[(Position::Right, &[KeyScrollLock])])
    }

    #[test]
    fn failed_begin_keeps_the_entire_key_press_local() {
        let mut sim = scroll_lock_both_ways();
        assert_eq!(
            sim.router
                .route(KeyScrollLock, true, false, &sim.clients, |_| false),
            Route::Local
        );
        assert_eq!(sim.key(KeyScrollLock, true), Route::Local);
        assert_eq!(sim.key(KeyScrollLock, false), Route::Local);
        assert_eq!(sim.key(KeyScrollLock, true), Route::Enter(Position::Right));
    }

    #[test]
    fn held_remote_key_does_not_transfer_to_next_capture() {
        let mut sim = scroll_lock_both_ways();
        sim.hold(KeyScrollLock, 0);
        assert_eq!(sim.key(KeyA, true), Route::Forward);
        sim.hold(KeyScrollLock, 0);
        assert_eq!(sim.active, None);
        sim.active = Some(Position::Left);
        sim.router.capture_began();
        assert_eq!(sim.key(KeyA, true), Route::Swallow);
        assert_eq!(sim.key(KeyA, false), Route::Swallow);
        assert_eq!(sim.hold(KeyA, 0), [Route::Forward, Route::Forward]);
    }

    #[test]
    fn one_key_toggles_both_ways() {
        let mut sim = scroll_lock_both_ways();

        assert_eq!(
            sim.hold(KeyScrollLock, 0),
            [Route::Enter(Position::Right), Route::Swallow]
        );
        assert_eq!(sim.active, Some(Position::Right));

        assert_eq!(sim.hold(KeyScrollLock, 0), [Route::Forward, Route::Swallow]);
        assert_eq!(sim.active, None, "second press releases");

        sim.hold(KeyScrollLock, 0);
        assert_eq!(sim.active, Some(Position::Right), "third press enters");
        assert_eq!((sim.enters, sim.releases), (2, 1));
    }

    #[test]
    fn holding_the_key_does_not_flip_flop() {
        let mut sim = scroll_lock_both_ways();

        // enter, then keep holding: every repeat and the release are
        // dropped instead of reaching the remote's release bind
        let routes = sim.hold(KeyScrollLock, 20);
        assert_eq!(routes[0], Route::Enter(Position::Right));
        assert!(routes[1..].iter().all(|r| *r == Route::Swallow));
        assert_eq!(sim.active, Some(Position::Right));

        // release, then keep holding: no repeat re-enters, and none
        // reaches this machine either
        let routes = sim.hold(KeyScrollLock, 20);
        assert_eq!(routes[0], Route::Forward);
        assert!(routes[1..].iter().all(|r| *r == Route::Swallow));
        assert_eq!(sim.active, None);

        assert_eq!((sim.enters, sim.releases), (1, 1));
    }

    #[test]
    fn the_toggle_key_never_reaches_this_machine_or_the_remote() {
        let mut sim = scroll_lock_both_ways();
        for _ in 0..3 {
            for route in sim.hold(KeyScrollLock, 5) {
                // the remote only sees the key-down that releases it,
                // which the capture task consumes as the release bind
                assert_ne!(route, Route::Local);
            }
        }
    }

    #[test]
    fn modifiers_of_a_bind_are_released_locally() {
        let mut sim = Sim::new(
            &[KeyLeftCtrl, KeyLeftShift, KeyLeftAlt],
            &[(Position::Right, &[KeyLeftCtrl, KeyLeftAlt, KeyRight])],
        );
        assert_eq!(sim.key(KeyLeftCtrl, true), Route::Local);
        assert_eq!(sim.key(KeyLeftAlt, true), Route::Local);
        assert_eq!(sim.key(KeyRight, true), Route::Enter(Position::Right));

        // still held while capturing: the remote never saw these go
        // down, so it does not see them repeat either ...
        assert_eq!(sim.key(KeyLeftCtrl, true), Route::Swallow);
        // ... but this machine did, so it must see them come up
        assert_eq!(sim.key(KeyLeftCtrl, false), Route::Local);
        assert_eq!(sim.key(KeyLeftAlt, false), Route::Local);
        assert_eq!(sim.key(KeyRight, false), Route::Swallow);

        // fresh presses while capturing go to the remote
        assert_eq!(sim.key(KeyA, true), Route::Forward);
        assert_eq!(sim.key(KeyA, false), Route::Forward);
    }

    #[test]
    fn keys_released_out_of_sight_are_forgotten_by_the_bind() {
        let mut sim = Sim::new(
            &[KeyLeftCtrl, KeyLeftShift, KeyLeftAlt],
            &[(Position::Right, &[KeyLeftCtrl, KeyRight])],
        );
        sim.key(KeyLeftCtrl, true);
        // capture begins by crossing the edge with ctrl held
        sim.router.capture_began();
        sim.active = Some(Position::Right);
        sim.key(KeyLeftCtrl, false);
        sim.active = None;

        assert_eq!(sim.key(KeyRight, true), Route::Local);
        assert_eq!(sim.active, None);
    }
}
