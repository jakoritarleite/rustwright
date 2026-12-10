//! The order in which the engine's shared locks may be taken.
//!
//! Event handling, command dispatch and the caller's own thread all take more
//! than one of these at once. Any two threads that take the same two locks in
//! opposite orders can wait on each other forever, so there is one order, and
//! [`OrderedMutex`] holds every thread to it: a thread may only take a lock
//! whose rank is greater than that of every ordered lock it already holds.
//!
//! The crate's own tests, and a debug build run with
//! `RUSTWRIGHT_CHECK_LOCK_ORDER=1`, panic before a lock taken out of order can
//! block. Nobody else does: the two threads may never meet, while a panic
//! surely ends whatever the caller was at. In release builds the check compiles
//! away.
//!
//! No ordered lock may be held across an `.await`, and none may be taken by a
//! `Drop` that can run while another is held.

use std::ops::{Deref, DerefMut};
use std::sync::{LockResult, Mutex, MutexGuard, PoisonError};

/// Serializes every write to retained browser history. Outermost: one per
/// connection, and taken by each message sent or received.
pub(crate) const RETENTION_GATE: u8 = 10;
/// Serializes a page's navigation commits.
pub(crate) const NAVIGATION_TRANSITION: u8 = 20;
pub(crate) const IFRAME_SETUP_TASKS: u8 = 30;
pub(crate) const NETWORK_REQUESTS: u8 = 40;
pub(crate) const EVENT_LOG: u8 = 50;
pub(crate) const MAIN_FRAME_ID: u8 = 60;
pub(crate) const FRAME_STATE: u8 = 70;
pub(crate) const NATIVE_NETWORK_RECORDS: u8 = 80;
pub(crate) const CONSOLE_RECORDS: u8 = 90;
pub(crate) const CONSOLE_REPLAY_CURSORS: u8 = 100;
/// Innermost: nothing else may be taken while the page registry is held.
pub(crate) const ATTACHED_PAGES: u8 = 110;

/// A [`Mutex`] that knows its place in the lock order.
pub(crate) struct OrderedMutex<T, const RANK: u8> {
    inner: Mutex<T>,
}

impl<T, const RANK: u8> OrderedMutex<T, RANK> {
    pub(crate) fn new(value: T) -> Self {
        Self {
            inner: Mutex::new(value),
        }
    }

    #[track_caller]
    pub(crate) fn lock(&self) -> LockResult<OrderedMutexGuard<'_, T>> {
        let held = HeldRank::take(RANK);
        match self.inner.lock() {
            Ok(guard) => Ok(OrderedMutexGuard { guard, _held: held }),
            Err(poisoned) => Err(PoisonError::new(OrderedMutexGuard {
                guard: poisoned.into_inner(),
                _held: held,
            })),
        }
    }

    #[cfg(test)]
    pub(crate) fn is_poisoned(&self) -> bool {
        self.inner.is_poisoned()
    }
}

impl<T: Default, const RANK: u8> Default for OrderedMutex<T, RANK> {
    fn default() -> Self {
        Self::new(T::default())
    }
}

pub(crate) struct OrderedMutexGuard<'a, T> {
    guard: MutexGuard<'a, T>,
    _held: HeldRank,
}

impl<T> Deref for OrderedMutexGuard<'_, T> {
    type Target = T;

    fn deref(&self) -> &T {
        &self.guard
    }
}

impl<T> DerefMut for OrderedMutexGuard<'_, T> {
    fn deref_mut(&mut self) -> &mut T {
        &mut self.guard
    }
}

#[cfg(debug_assertions)]
use checked::HeldRank;

#[cfg(debug_assertions)]
mod checked {
    use std::cell::RefCell;
    use std::ffi::OsStr;
    use std::sync::OnceLock;

    /// Set by the tests that are to fail on a lock taken out of order.
    const CHECK_VARIABLE: &str = "RUSTWRIGHT_CHECK_LOCK_ORDER";

    thread_local! {
        static HELD: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
    }

    /// One ordered lock held by this thread, for as long as this lives.
    pub(super) struct HeldRank(u8);

    /// What the variable says, if it is set.
    pub(super) fn asked_for(value: Option<&OsStr>) -> bool {
        value.is_some_and(|value| !value.is_empty() && value != "0")
    }

    fn is_checked() -> bool {
        static CHECKED: OnceLock<bool> = OnceLock::new();
        *CHECKED
            .get_or_init(|| cfg!(test) || asked_for(std::env::var_os(CHECK_VARIABLE).as_deref()))
    }

    impl HeldRank {
        #[track_caller]
        pub(super) fn take(rank: u8) -> Self {
            Self::take_checked(rank, is_checked())
        }

        #[track_caller]
        pub(super) fn take_checked(rank: u8, check: bool) -> Self {
            if !check {
                return Self(rank);
            }
            let caller = std::panic::Location::caller();
            let _ = HELD.try_with(|held| {
                let innermost = held.borrow().iter().copied().max();
                if let Some(innermost) = innermost.filter(|innermost| *innermost >= rank) {
                    // A second panic while unwinding would abort the process.
                    assert!(
                        std::thread::panicking(),
                        "lock order violation: rank {rank} taken while holding rank {innermost}, at {caller}"
                    );
                }
                held.borrow_mut().push(rank);
            });
            Self(rank)
        }
    }

    impl Drop for HeldRank {
        fn drop(&mut self) {
            let _ = HELD.try_with(|held| {
                let mut held = held.borrow_mut();
                if let Some(index) = held.iter().rposition(|rank| *rank == self.0) {
                    held.remove(index);
                }
            });
        }
    }
}

#[cfg(not(debug_assertions))]
struct HeldRank;

#[cfg(not(debug_assertions))]
impl HeldRank {
    #[inline(always)]
    fn take(_rank: u8) -> Self {
        Self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn locks_taken_in_order_are_allowed_and_may_be_released_in_any() {
        let outer = OrderedMutex::<_, 1>::new(1);
        let inner = OrderedMutex::<_, 2>::new(2);
        let outer_guard = outer.lock().unwrap();
        let inner_guard = inner.lock().unwrap();
        drop(outer_guard);
        assert_eq!(*inner_guard, 2);
        drop(inner_guard);
        assert_eq!(*outer.lock().unwrap(), 1);
    }

    #[test]
    #[cfg(debug_assertions)]
    #[should_panic(expected = "lock order violation: rank 1 taken while holding rank 2")]
    fn a_lock_taken_out_of_order_panics() {
        let outer = OrderedMutex::<_, 1>::new(());
        let inner = OrderedMutex::<_, 2>::new(());
        let _inner = inner.lock().unwrap();
        let _outer = outer.lock();
    }

    #[test]
    #[cfg(debug_assertions)]
    #[should_panic(expected = "lock order violation: rank 1 taken while holding rank 1")]
    fn a_lock_taken_twice_panics() {
        let lock = OrderedMutex::<_, 1>::new(());
        let _first = lock.lock().unwrap();
        let _second = lock.lock();
    }

    #[test]
    #[cfg(debug_assertions)]
    fn only_those_who_ask_are_held_to_the_order() {
        let holding = checked::HeldRank::take_checked(2, false);
        drop(checked::HeldRank::take_checked(1, false));
        drop(holding);
        assert!(!checked::asked_for(None));
        assert!(!checked::asked_for(Some("".as_ref())));
        assert!(!checked::asked_for(Some("0".as_ref())));
        assert!(checked::asked_for(Some("1".as_ref())));
    }

    #[test]
    fn a_poisoned_lock_still_yields_its_value() {
        let lock = OrderedMutex::<_, 1>::new(7);
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = lock.lock().unwrap();
            panic!("poison");
        }));
        let poisoned = lock.lock().unwrap_or_else(PoisonError::into_inner);
        assert_eq!(*poisoned, 7);
    }
}
