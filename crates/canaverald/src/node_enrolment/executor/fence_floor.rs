//! The local fence floor and the resolver's copy of what is on its way there.
//!
//! The floor lives behind the network controller's lock, which a network
//! operation can hold for about a second. The resolver drops newly fenced
//! members before that lock is taken, and only adds or removes the
//! assignments it was given: several threads add at once, and replacing the
//! whole set would drop what another thread added and has not committed.
//! Every assignment added to the copy is removed again once the controller
//! holds it in its floor, or when its execution is reaped, so the copy only
//! holds assignments in flight or left by a failed commit.

use super::*;
use canaveral_network::{AssignmentId, DnsSnapshot};
use std::collections::BTreeSet;

pub(super) const MAX_FENCED: usize = 1024;

/// The local floor, held under the controller's lock.
pub(super) trait Floor {
    fn fenced(&self) -> &BTreeSet<AssignmentId>;
    /// Persist `next` and hand it to the controller, which republishes its
    /// resolver view with it.
    fn commit(&mut self, next: BTreeSet<AssignmentId>) -> Result<(), Failure>;
}

/// Add `fenced` to the floor `lock` returns. On an error the assignments
/// stay in the resolver's copy, failing closed, until they are reaped.
pub(super) fn add<F: Floor>(
    dns: &DnsSnapshot,
    lock: impl FnOnce() -> Result<F, Failure>,
    fenced: &BTreeSet<AssignmentId>,
) -> Result<(), Failure> {
    dns.fence_more(fenced);
    let mut floor = lock()?;
    let mut next = floor.fenced().clone();
    next.extend(fenced.iter().copied());
    if next.len() > MAX_FENCED {
        return Err(local("host_executor_fence_floor_full"));
    }
    if &next != floor.fenced() {
        floor.commit(next)?;
    }
    // The controller's view now leaves these members out itself.
    dns.unfence(fenced);
    Ok(())
}

/// Remove reaped executions from the floor and from the resolver's copy.
pub(super) fn remove<F: Floor>(
    dns: &DnsSnapshot,
    floor: &mut F,
    reaped: &BTreeSet<AssignmentId>,
) -> Result<(), Failure> {
    let mut next = floor.fenced().clone();
    next.retain(|assignment| !reaped.contains(assignment));
    if &next != floor.fenced() {
        floor.commit(next)?;
    }
    dns.unfence(reaped);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;
    use std::sync::{Arc, Mutex, MutexGuard};

    fn assignment(value: u128) -> AssignmentId {
        AssignmentId::try_from(Uuid::from_u128(value)).unwrap()
    }

    /// The controller's lock and the floor behind it. `fail` makes the next
    /// commit fail.
    #[derive(Default)]
    struct Controller {
        floor: BTreeSet<AssignmentId>,
        fail: bool,
    }

    struct Locked<'a>(MutexGuard<'a, Controller>);

    impl Floor for Locked<'_> {
        fn fenced(&self) -> &BTreeSet<AssignmentId> {
            &self.0.floor
        }
        fn commit(&mut self, next: BTreeSet<AssignmentId>) -> Result<(), Failure> {
            if std::mem::take(&mut self.0.fail) {
                return Err(local("fixture_commit_failed"));
            }
            self.0.floor = next;
            Ok(())
        }
    }

    /// Two threads add at once. B's thread has put B in the resolver's copy
    /// and waits for the controller while A's thread commits A: B must stay
    /// fenced in DNS throughout, and once both commit the copy is empty
    /// because the controller holds both. The interleaving is forced with
    /// channels, so the run is the same every time.
    #[test]
    fn concurrent_adds_never_drop_an_uncommitted_assignment() {
        let dns = DnsSnapshot::default();
        let controller = Arc::new(Mutex::new(Controller::default()));
        let (a, b) = (assignment(1), assignment(2));

        let (b_added, b_waiting) = mpsc::channel();
        let (release_b, b_released) = mpsc::channel::<()>();
        let b_thread = {
            let (dns, controller) = (dns.clone(), controller.clone());
            std::thread::spawn(move || {
                add(
                    &dns,
                    || {
                        b_added.send(()).unwrap();
                        b_released.recv().unwrap();
                        Ok(Locked(controller.lock().unwrap()))
                    },
                    &BTreeSet::from([b]),
                )
            })
        };
        b_waiting.recv().unwrap();
        assert_eq!(dns.fenced(), BTreeSet::from([b]));

        add(
            &dns,
            || Ok(Locked(controller.lock().unwrap())),
            &BTreeSet::from([a]),
        )
        .unwrap();
        assert_eq!(controller.lock().unwrap().floor, BTreeSet::from([a]));
        assert!(
            dns.fenced().contains(&b),
            "A's commit dropped B before B reached the controller"
        );

        release_b.send(()).unwrap();
        b_thread.join().unwrap().unwrap();
        assert_eq!(controller.lock().unwrap().floor, BTreeSet::from([a, b]));
        assert!(dns.fenced().is_empty(), "the controller took both over");
    }

    /// The copy cannot grow without bound: a failed commit or a full floor
    /// leaves its assignments fenced in DNS, and reaping them removes them,
    /// from the copy as from the floor, while unrelated entries stay.
    #[test]
    fn every_fenced_assignment_leaves_the_copy_on_commit_or_reap() {
        let dns = DnsSnapshot::default();
        let controller = Mutex::new(Controller::default());
        let (a, b, c) = (assignment(1), assignment(2), assignment(3));
        controller.lock().unwrap().fail = true;
        assert!(add(
            &dns,
            || Ok(Locked(controller.lock().unwrap())),
            &BTreeSet::from([a])
        )
        .is_err());
        assert_eq!(dns.fenced(), BTreeSet::from([a]), "fails closed");

        add(
            &dns,
            || Ok(Locked(controller.lock().unwrap())),
            &BTreeSet::from([b, c]),
        )
        .unwrap();
        assert_eq!(dns.fenced(), BTreeSet::from([a]));
        remove(
            &dns,
            &mut Locked(controller.lock().unwrap()),
            &BTreeSet::from([a, b]),
        )
        .unwrap();
        assert!(dns.fenced().is_empty());
        assert_eq!(controller.lock().unwrap().floor, BTreeSet::from([c]));

        let full: BTreeSet<_> = (10..10 + MAX_FENCED as u128).map(assignment).collect();
        controller.lock().unwrap().floor = full.clone();
        assert!(add(
            &dns,
            || Ok(Locked(controller.lock().unwrap())),
            &BTreeSet::from([a])
        )
        .is_err());
        assert_eq!(dns.fenced(), BTreeSet::from([a]));
        remove(
            &dns,
            &mut Locked(controller.lock().unwrap()),
            &BTreeSet::from([a]),
        )
        .unwrap();
        assert!(dns.fenced().is_empty());
        assert_eq!(controller.lock().unwrap().floor, full);
    }
}
