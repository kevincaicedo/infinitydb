//! A driver's receive arms by descriptor, and which of them wait for a buffer, oldest first, so
//! it resumes those without reading every receive it holds.
//!
//! A pause is its links: they stand beside the arm in one `Option`, which is `Some` exactly while
//! the descriptor is on the list, and no flag stands beside them. A receive that stopped for want
//! of a buffer and is on no list would never start again, and nothing else looks for it, so
//! [`RecvArms::pause`] is the one way to stop one. An arm that is replaced or leaves takes its
//! pause with it, since a neighbour's link names it by its descriptor, a number the next accept
//! takes again.
//!
//! A pause allocates nothing, and the list holds each armed descriptor at most once.

use crate::driver::RawFd;

/// A paused receive's neighbours on the list.
#[derive(Debug)]
struct Links {
    older: Option<RawFd>,
    newer: Option<RawFd>,
}

#[derive(Copy, Clone, Debug)]
struct Ends {
    oldest: RawFd,
    newest: RawFd,
}

/// An arm and its pause, which [`RecvArms`] alone reads and writes.
pub(crate) struct Entry<A> {
    arm: A,
    pause: Option<Links>,
}

/// The container a driver keeps its arms in, by descriptor.
pub(crate) trait ArmMap: Default {
    type Arm;

    fn at(&self, fd: RawFd) -> Option<&Entry<Self::Arm>>;
    fn at_mut(&mut self, fd: RawFd) -> Option<&mut Entry<Self::Arm>>;
    /// Puts `entry` in the place of the one that `fd` has, which it gives back.
    fn put(&mut self, fd: RawFd, entry: Entry<Self::Arm>) -> Option<Entry<Self::Arm>>;
    fn take(&mut self, fd: RawFd) -> Option<Entry<Self::Arm>>;

    #[cfg(any(debug_assertions, test, target_os = "macos"))]
    fn each(&self) -> impl Iterator<Item = (RawFd, &Entry<Self::Arm>)>;
}

#[derive(Default)]
pub(crate) struct RecvArms<M> {
    entries: M,
    ends: Option<Ends>,
}

impl<M: ArmMap> RecvArms<M> {
    pub(crate) fn get(&self, fd: RawFd) -> Option<&M::Arm> {
        self.entries.at(fd).map(|entry| &entry.arm)
    }

    pub(crate) fn get_mut(&mut self, fd: RawFd) -> Option<&mut M::Arm> {
        self.entries.at_mut(fd).map(|entry| &mut entry.arm)
    }

    /// Arms `fd`, in the place of an arm it has, which it gives back.
    pub(crate) fn insert(&mut self, fd: RawFd, arm: M::Arm) -> Option<M::Arm> {
        self.resume(fd);
        self.entries.put(fd, Entry { arm, pause: None }).map(|entry| entry.arm)
    }

    /// Takes `fd`'s arm away. A receive that it names is in flight still, and holds the socket
    /// open behind the descriptor's close until its driver ends it.
    #[must_use = "an arm may name a receive in flight, which nothing else would end"]
    pub(crate) fn remove(&mut self, fd: RawFd) -> Option<M::Arm> {
        self.resume(fd);
        self.entries.take(fd).map(|entry| entry.arm)
    }

    /// Puts `fd`'s receive behind those that wait for a buffer. One that waits already keeps its
    /// place, and a descriptor with no arm has nothing to resume.
    pub(crate) fn pause(&mut self, fd: RawFd) {
        // Canary: the receive stops and is on no list.
        if cfg!(inf_canary_paused_arm_unlinked) {
            return;
        }
        let older = self.ends.map(|ends| ends.newest);
        let Some(entry) = self.entries.at_mut(fd) else { return };
        if entry.pause.is_some() {
            return;
        }
        entry.pause = Some(Links { older, newer: None });
        if let Some(older) = older {
            self.links_mut(older).newer = Some(fd);
        }
        let oldest = self.ends.map_or(fd, |ends| ends.oldest);
        self.ends = Some(Ends { oldest, newest: fd });
    }

    /// Takes `fd`'s receive off the list, wherever it stands; nothing for one that does not wait.
    pub(crate) fn resume(&mut self, fd: RawFd) {
        let Some(links) = self.entries.at_mut(fd).and_then(|entry| entry.pause.take()) else {
            return;
        };
        if let Some(older) = links.older {
            self.links_mut(older).newer = links.newer;
        }
        if let Some(newer) = links.newer {
            self.links_mut(newer).older = links.older;
        }
        self.ends = match (links.older, links.newer) {
            (None, None) => None,
            (None, Some(oldest)) => self.ends.map(|ends| Ends { oldest, ..ends }),
            (Some(newest), None) => self.ends.map(|ends| Ends { newest, ..ends }),
            (Some(_), Some(_)) => self.ends,
        };
    }

    /// Takes the receive that has waited longest off the list, for its driver to arm again.
    pub(crate) fn resume_oldest(&mut self) -> Option<(RawFd, &M::Arm)> {
        let oldest = self.ends?.oldest;
        self.resume(oldest);
        self.get(oldest).map(|arm| (oldest, arm))
    }

    /// The links of a receive that the list names. A named one that holds none would leave those
    /// behind it waiting for ever.
    fn links_mut(&mut self, fd: RawFd) -> &mut Links {
        let entry = self.entries.at_mut(fd);
        entry.and_then(|entry| entry.pause.as_mut()).expect("a listed receive waits")
    }

    #[cfg(any(test, target_os = "macos"))]
    pub(crate) fn waits(&self, fd: RawFd) -> bool {
        self.entries.at(fd).is_some_and(|entry| entry.pause.is_some())
    }

    #[cfg(any(test, target_os = "macos"))]
    pub(crate) fn len(&self) -> usize {
        self.entries.each().count()
    }

    /// A debug build's scan of every arm against the list: it names the waiting ones, each once,
    /// in one order from either end. `sound` judges an arm by whether it waits.
    #[cfg(debug_assertions)]
    pub(crate) fn judge(&self, sound: impl Fn(RawFd, &M::Arm, bool)) {
        let mut waiting = 0;
        for (fd, entry) in self.entries.each() {
            sound(fd, &entry.arm, entry.pause.is_some());
            waiting += usize::from(entry.pause.is_some());
        }
        let (mut listed, mut older, mut next) = (0, None, self.ends.map(|ends| ends.oldest));
        while let Some(fd) = next {
            let links = self.entries.at(fd).and_then(|entry| entry.pause.as_ref());
            debug_assert!(links.is_some(), "paused-list-drift: descriptor {fd} does not wait");
            debug_assert!(listed < waiting, "paused-list-drift: more listed than the {waiting}");
            let Some(links) = links else { return };
            debug_assert_eq!(links.older, older, "paused-list-drift: descriptor {fd}'s older");
            (older, next) = (Some(fd), links.newer);
            listed += 1;
        }
        debug_assert_eq!(older, self.ends.map(|ends| ends.newest), "paused-list-drift: its newest");
        debug_assert_eq!(listed, waiting, "paused-list-drift: a waiting receive is not listed");
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::{ArmMap, Entry, RecvArms};
    use crate::driver::RawFd;

    /// Each arm is its own descriptor's number.
    #[derive(Default)]
    struct Fds(BTreeMap<RawFd, Entry<RawFd>>);

    impl ArmMap for Fds {
        type Arm = RawFd;

        fn at(&self, fd: RawFd) -> Option<&Entry<RawFd>> {
            self.0.get(&fd)
        }

        fn at_mut(&mut self, fd: RawFd) -> Option<&mut Entry<RawFd>> {
            self.0.get_mut(&fd)
        }

        fn put(&mut self, fd: RawFd, entry: Entry<RawFd>) -> Option<Entry<RawFd>> {
            self.0.insert(fd, entry)
        }

        fn take(&mut self, fd: RawFd) -> Option<Entry<RawFd>> {
            self.0.remove(&fd)
        }

        fn each(&self) -> impl Iterator<Item = (RawFd, &Entry<RawFd>)> {
            self.0.iter().map(|(&fd, entry)| (fd, entry))
        }
    }

    /// Every program of five steps over three armed descriptors, against a plain queue: a receive
    /// pauses, starts again out of its turn, closes, or is armed anew in its own place; the oldest
    /// is taken. The list names exactly the waiting receives, in the order they paused.
    #[test]
    fn the_list_is_the_waiting_receives_in_the_order_they_paused() {
        const FDS: u32 = 3;
        const STEPS: u32 = 5;
        const CHOICES: u32 = 4 * FDS + 1;
        for program in 0..CHOICES.pow(STEPS) {
            let mut arms = RecvArms::<Fds>::default();
            let mut armed = [true; FDS as usize];
            for fd in 5..5 + FDS as RawFd {
                assert_eq!(arms.insert(fd, fd), None);
            }
            let mut queue: Vec<RawFd> = Vec::new();
            for step in (0..STEPS).map(|at| program / CHOICES.pow(at) % CHOICES) {
                // Not the order of the numbers: 7, 5, 6.
                let at = ((step % FDS + 2) % FDS) as usize;
                let fd = 5 + at as RawFd;
                match step / FDS {
                    0 => {
                        arms.pause(fd);
                        if armed[at] && !queue.contains(&fd) {
                            queue.push(fd);
                        }
                    }
                    1 => arms.resume(fd),
                    2 => {
                        let left = arms.remove(fd);
                        assert_eq!(left, armed[at].then_some(fd), "program {program}: its arm");
                        armed[at] = false;
                    }
                    3 => {
                        let before = arms.insert(fd, fd);
                        assert_eq!(before, armed[at].then_some(fd), "program {program}: its arm");
                        armed[at] = true;
                    }
                    _ => {
                        let expected = (!queue.is_empty()).then(|| queue.remove(0));
                        let taken = arms.resume_oldest().map(|(fd, arm)| (fd, *arm));
                        assert_eq!(taken, expected.map(|fd| (fd, fd)), "program {program}");
                    }
                }
                if (1..=3).contains(&(step / FDS)) {
                    queue.retain(|&waits| waits != fd);
                }
                assert_eq!(arms.get(fd).copied(), armed[at].then_some(fd), "program {program}");
                assert_eq!(arms.waits(fd), queue.contains(&fd), "program {program}: the pause");
                #[cfg(debug_assertions)]
                arms.judge(|fd, _, waits| assert_eq!(waits, queue.contains(&fd)));
            }
            let mut left = Vec::new();
            while let Some((fd, _)) = arms.resume_oldest() {
                left.push(fd);
            }
            assert_eq!(left, queue, "program {program}: oldest first");
        }
    }
}
