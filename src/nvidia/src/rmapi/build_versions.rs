//! Process-scoped ABI observations from delivered build-version replies.

use core::num::NonZeroU32;

use super::slab::{DefaultAlloc, RmAlloc, Slab};

struct Entry<P> {
    process: P,
    major: Option<NonZeroU32>,
}

/// A reserved entry holds a process reference across copyout. Only delivered replies
/// become visible to ABI selection.
pub struct BuildVersions<P, A: RmAlloc = DefaultAlloc> {
    entries: Slab<Entry<P>, 0, A>,
}

impl<P: Eq, A: RmAlloc> BuildVersions<P, A> {
    pub const fn new() -> Self {
        Self {
            entries: Slab::new(),
        }
    }

    pub fn lookup(&self, matches: impl Fn(&P) -> bool) -> Option<u32> {
        self.entries
            .iter()
            .flatten()
            .find_map(|entry| entry.major.filter(|_| matches(&entry.process)))
            .map(NonZeroU32::get)
    }

    pub fn reserve(&mut self, process: P, is_alive: impl Fn(&P) -> bool) -> Option<usize> {
        for slot in self.entries.iter_mut() {
            if slot
                .as_ref()
                .is_some_and(|entry| entry.major.is_some() && !is_alive(&entry.process))
            {
                *slot = None;
            }
        }
        self.entries.insert(Entry {
            process,
            major: None,
        })
    }

    pub fn finish(&mut self, reservation: usize, major: Option<NonZeroU32>) {
        let Some(slot) = self.entries.as_mut_slice().get_mut(reservation) else {
            return;
        };
        let Some(mut entry) = slot.take() else {
            return;
        };
        let Some(major) = major else {
            return;
        };
        if let Some(delivered) = self
            .entries
            .iter_mut()
            .flatten()
            .find(|cached| cached.process == entry.process && cached.major.is_some())
        {
            delivered.major = Some(major);
        } else {
            entry.major = Some(major);
            self.entries.as_mut_slice()[reservation] = Some(entry);
        }
    }

    pub fn clear(&mut self) {
        // Kernel slab storage releases its allocation without dropping elements.
        for slot in self.entries.iter_mut() {
            *slot = None;
        }
        *self = Self::new();
    }
}

impl<P: Eq, A: RmAlloc> Default for BuildVersions<P, A> {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_delivered_replies_are_visible_and_concurrent_reservations_do_not_clobber_them() {
        let mut versions = BuildVersions::<u32>::new();
        let first = versions.reserve(1, |_| true).unwrap();
        let second = versions.reserve(1, |_| true).unwrap();
        assert_eq!(versions.lookup(|pid| *pid == 1), None);
        versions.finish(second, NonZeroU32::new(620));
        versions.finish(first, None);
        assert_eq!(versions.lookup(|pid| *pid == 1), Some(620));
        let third = versions.reserve(1, |_| true).unwrap();
        versions.finish(third, NonZeroU32::new(580));
        assert_eq!(versions.lookup(|pid| *pid == 1), Some(580));
        assert_eq!(versions.entries.count(), 1);
    }

    #[test]
    fn live_groups_survive_more_than_32_probes_and_exited_groups_are_reclaimed() {
        let mut versions = BuildVersions::<(u32, u32)>::new();
        for pid in 1..=34 {
            let slot = versions.reserve((pid, 0), |_| true).unwrap();
            versions.finish(slot, NonZeroU32::new(620));
        }
        assert_eq!(versions.lookup(|pid| *pid == (1, 0)), Some(620));
        assert_eq!(versions.lookup(|pid| *pid == (1, 1)), None);
        let pending = versions.reserve((1, 1), |pid| *pid != (1, 0)).unwrap();
        assert_eq!(versions.lookup(|pid| *pid == (1, 0)), None);
        assert_eq!(versions.lookup(|pid| *pid == (1, 1)), None);
        versions.finish(pending, NonZeroU32::new(580));
        assert_eq!(versions.lookup(|pid| *pid == (1, 1)), Some(580));
        assert_eq!(versions.entries.count(), 34);
    }
}
