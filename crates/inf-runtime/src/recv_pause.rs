//! The receives that wait for a buffer, oldest first, so a driver resumes them without
//! reading every receive it holds.
//!
//! A pause is its links: an arm keeps them in one `Option`, which is `Some` exactly while its
//! descriptor is on the list, and no flag stands beside them. A receive that stopped for want of
//! a buffer and is on no list would never start again, and nothing else looks for it, so both
//! drivers stop one through [`PausedRecvs::link`] alone.
//!
//! The links stand in the arms, a descriptor for a key: a pause allocates nothing, and the list
//! holds one entry for each armed descriptor at most.

use crate::driver::RawFd;

/// A paused receive's neighbours on the list. [`PausedRecvs`] alone makes one.
#[derive(Debug)]
pub(crate) struct PauseLinks {
    older: Option<RawFd>,
    newer: Option<RawFd>,
}

/// A driver's receive arms, as the list reads them.
pub(crate) trait PauseSlots {
    /// The pause of `fd`'s arm; `None` where `fd` has no arm.
    fn pause_mut(&mut self, fd: RawFd) -> Option<&mut Option<PauseLinks>>;
}

#[derive(Copy, Clone, Debug)]
struct Ends {
    oldest: RawFd,
    newest: RawFd,
}

/// The list. An arm that leaves its driver's table is unlinked first: a neighbour's link names
/// it by its descriptor, a number the next accept takes again.
#[derive(Debug, Default)]
pub(crate) struct PausedRecvs {
    ends: Option<Ends>,
}

impl PausedRecvs {
    /// Puts `fd`'s receive behind those that wait. One that waits already keeps its place, and a
    /// descriptor with no arm has nothing to resume.
    pub(crate) fn link(&mut self, arms: &mut impl PauseSlots, fd: RawFd) {
        // Canary: the receive stops and is on no list.
        if cfg!(inf_canary_paused_arm_unlinked) {
            return;
        }
        let older = self.ends.map(|ends| ends.newest);
        let Some(pause) = arms.pause_mut(fd) else { return };
        if pause.is_some() {
            return;
        }
        *pause = Some(PauseLinks { older, newer: None });
        if let Some(older) = older {
            links_mut(arms, older).newer = Some(fd);
        }
        let oldest = self.ends.map_or(fd, |ends| ends.oldest);
        self.ends = Some(Ends { oldest, newest: fd });
    }

    /// Takes `fd`'s receive off the list, wherever it stands; nothing for one that does not wait.
    pub(crate) fn unlink(&mut self, arms: &mut impl PauseSlots, fd: RawFd) {
        let Some(links) = arms.pause_mut(fd).and_then(Option::take) else { return };
        if let Some(older) = links.older {
            links_mut(arms, older).newer = links.newer;
        }
        if let Some(newer) = links.newer {
            links_mut(arms, newer).older = links.older;
        }
        self.ends = match (links.older, links.newer) {
            (None, None) => None,
            (None, Some(oldest)) => self.ends.map(|ends| Ends { oldest, ..ends }),
            (Some(newest), None) => self.ends.map(|ends| Ends { newest, ..ends }),
            (Some(_), Some(_)) => self.ends,
        };
    }

    /// Takes the receive that has waited longest, for its driver to arm again.
    pub(crate) fn take_oldest(&mut self, arms: &mut impl PauseSlots) -> Option<RawFd> {
        let oldest = self.ends?.oldest;
        debug_assert!(links_mut(arms, oldest).older.is_none(), "paused-list-drift: an older waits");
        self.unlink(arms, oldest);
        Some(oldest)
    }

    /// A debug build's check that the list is the `waiting` arms that hold links, each once.
    #[cfg(debug_assertions)]
    pub(crate) fn judge(&self, arms: &mut impl PauseSlots, waiting: usize) {
        let mut listed = 0;
        let (mut older, mut next) = (None, self.ends.map(|ends| ends.oldest));
        while let Some(fd) = next {
            let links = links_mut(arms, fd);
            debug_assert_eq!(links.older, older, "paused-list-drift: descriptor {fd}'s older");
            (older, next) = (Some(fd), links.newer);
            listed += 1;
            debug_assert!(listed <= waiting, "paused-list-drift: {listed} listed, {waiting} wait");
        }
        debug_assert_eq!(older, self.ends.map(|ends| ends.newest), "paused-list-drift: its newest");
        debug_assert_eq!(listed, waiting, "paused-list-drift: a waiting receive is not listed");
    }
}

/// The links of a receive that the list names. One that holds none left its table, or was started
/// again, without [`PausedRecvs::unlink`]: those behind it would wait for ever.
fn links_mut(arms: &mut impl PauseSlots, fd: RawFd) -> &mut PauseLinks {
    arms.pause_mut(fd).and_then(Option::as_mut).expect("a listed receive waits")
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::{PauseLinks, PauseSlots, PausedRecvs};
    use crate::driver::RawFd;

    #[derive(Default)]
    struct Arms(BTreeMap<RawFd, Option<PauseLinks>>);

    impl PauseSlots for Arms {
        fn pause_mut(&mut self, fd: RawFd) -> Option<&mut Option<PauseLinks>> {
            self.0.get_mut(&fd)
        }
    }

    impl Arms {
        fn waiting(&self) -> usize {
            self.0.values().filter(|pause| pause.is_some()).count()
        }
    }

    /// Every program of five steps over three descriptors, against a plain queue: a receive
    /// pauses, starts again out of its turn, or closes and gives its number back; the oldest is
    /// taken. The list names exactly the waiting receives, in the order they paused.
    #[test]
    fn the_list_is_the_waiting_receives_in_the_order_they_paused() {
        const FDS: u32 = 3;
        const STEPS: u32 = 5;
        const CHOICES: u32 = 3 * FDS + 1;
        for program in 0..CHOICES.pow(STEPS) {
            let (mut arms, mut list) = (Arms::default(), PausedRecvs::default());
            let mut queue: Vec<RawFd> = Vec::new();
            for step in (0..STEPS).map(|at| program / CHOICES.pow(at) % CHOICES) {
                // Not the order of the numbers: 7, 5, 6.
                let fd = 5 + ((step % FDS + 2) % FDS) as RawFd;
                match step / FDS {
                    0 => {
                        arms.0.entry(fd).or_default();
                        list.link(&mut arms, fd);
                        if !queue.contains(&fd) {
                            queue.push(fd);
                        }
                    }
                    1 => {
                        list.unlink(&mut arms, fd);
                        queue.retain(|&waits| waits != fd);
                    }
                    2 => {
                        list.unlink(&mut arms, fd);
                        arms.0.remove(&fd);
                        queue.retain(|&waits| waits != fd);
                    }
                    _ => {
                        let expected = (!queue.is_empty()).then(|| queue.remove(0));
                        assert_eq!(list.take_oldest(&mut arms), expected, "program {program}");
                    }
                }
                assert_eq!(list.ends.is_none(), queue.is_empty(), "program {program}");
                assert_eq!(arms.waiting(), queue.len(), "program {program}: the pauses");
                let waiting = arms.waiting();
                #[cfg(debug_assertions)]
                list.judge(&mut arms, waiting);
            }
            let left: Vec<RawFd> = std::iter::from_fn(|| list.take_oldest(&mut arms)).collect();
            assert_eq!(left, queue, "program {program}: oldest first");
            assert_eq!(arms.waiting(), 0, "program {program}: a receive is left behind");
        }
    }

    /// A descriptor with no arm is not listed: a completion may outlive its connection.
    #[test]
    fn a_descriptor_with_no_arm_is_not_listed() {
        let (mut arms, mut list) = (Arms::default(), PausedRecvs::default());
        list.link(&mut arms, 5);
        assert!(list.ends.is_none());
        list.unlink(&mut arms, 5);
        assert_eq!(list.take_oldest(&mut arms), None);
    }
}
