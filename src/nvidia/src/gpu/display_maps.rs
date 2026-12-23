//! Identity-keyed tracking of kernel mappings for display DMA buffers.
//!
//! NVKMS maps its display notification surfaces with `NVOS33 MAP_MEMORY`
//! through the kernel modeset client, and the emulated engine tick publishes
//! completion words into confirmed surfaces. A length-only record is unsafe:
//!
//! - RM handles are scoped to a client, so two clients can own the same
//!   numeric handle and retiring by handle alone would drop the other
//!   client's mapping (and vice versa);
//! - a mapping's length is caller-supplied, so a 0x4200-byte *mapping* is not
//!   a notification surface unless the RM memory object itself is one.
//!
//! Records therefore carry the owning owner/client, the GPU, the memory
//! object's own allocated size (`Memory::Length`), the mapping VA and length,
//! and are retired only by exact identity. Publishing visits confirmed
//! notification surfaces only.
//!
//! The slot count is a const generic so tests can instantiate deliberately
//! tiny tables (exhaustion is part of the contract) while the kernel uses the
//! production capacity at the call site.

/// The documented per-subdevice notification-surface allocation size.
pub const NOTIFY_SURFACE_BYTES: u64 = 0x4200;
/// Completion code written into each notification slot (`NVDISP_DONE`).
pub const NOTIFY_DONE: u32 = 0x8000_0000;
/// Notification slot stride inside the surface.
pub const NOTIFY_SLOT_STRIDE: u64 = 0x10;
/// Last notification slot index: slots `0..=16` are written.
pub const NOTIFY_SLOT_MAX: u64 = 16;

/// One kernel mapping of an RM memory object.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct KernelMap {
    pub active: bool,
    /// RM owner of the file the kernel op came through (the kernel modeset
    /// client uses a fixed owner value, distinct from userspace files).
    pub owner: u64,
    /// RM client handle; handles are scoped to this value.
    pub client: u32,
    pub gpu: u32,
    /// `hMemory` as named by the caller (scoped to `client`).
    pub memory: u32,
    /// Kernel VA the RM returned for `NVOS33 MAP_MEMORY`.
    pub va: u64,
    /// Length of the mapping, as requested by the caller.
    pub map_len: u64,
    /// The RM memory object's own allocation size (`Memory::Length`), not the
    /// caller-supplied mapping length.
    pub object_len: u64,
    /// The RM object was allocated as a notifier (`NVOS32_TYPE_NOTIFIER`), which
    /// is the explicit registration that authorises display completion writes.
    pub notifier: bool,
    /// Monotonic registration id. Retirement followed by a remap of the same
    /// `(owner, client, memory, va)` gets a new id, so a completion edge that
    /// cached the old mapping cannot write into the replacement.
    pub generation: u64,
}

impl KernelMap {
    pub const EMPTY: Self = Self {
        active: false,
        owner: 0,
        client: 0,
        gpu: 0,
        memory: 0,
        va: 0,
        map_len: 0,
        object_len: 0,
        notifier: false,
        generation: 0,
    };

    /// A confirmed display notification surface: the RM memory object itself
    /// is a notification-surface-sized allocation and the mapping covers it.
    /// The caller-supplied mapping length never decides this on its own.
    pub const fn is_notify_surface(&self) -> bool {
        self.active
            && self.notifier
            && self.va != 0
            && self.object_len == NOTIFY_SURFACE_BYTES
            && self.map_len >= NOTIFY_SURFACE_BYTES
    }
}

/// Fixed-capacity table of kernel mappings, keyed by object identity.
pub struct KernelMaps<const SLOTS: usize> {
    maps: [KernelMap; SLOTS],
    next_generation: u64,
}

impl<const SLOTS: usize> KernelMaps<SLOTS> {
    /// A const-constructible empty table for `static` storage.
    pub const fn new() -> Self {
        Self {
            maps: [KernelMap::EMPTY; SLOTS],
            next_generation: 1,
        }
    }
}

impl<const SLOTS: usize> Default for KernelMaps<SLOTS> {
    fn default() -> Self {
        Self {
            maps: [KernelMap::EMPTY; SLOTS],
            next_generation: 1,
        }
    }
}

impl<const SLOTS: usize> KernelMaps<SLOTS> {
    /// Records a kernel mapping. Re-registering the same identity (same
    /// owner, client, handle and VA) replaces its record. Returns `false`
    /// only when the table is full.
    pub fn register(
        &mut self,
        owner: u64,
        client: u32,
        gpu: u32,
        memory: u32,
        va: u64,
        map_len: u64,
        object_len: u64,
        notifier: bool,
    ) -> bool {
        if memory == 0 || va == 0 {
            return false;
        }
        let generation = self.next_generation;
        self.next_generation = self.next_generation.wrapping_add(1).max(1);
        let fresh = KernelMap {
            active: true,
            owner,
            client,
            gpu,
            memory,
            va,
            map_len,
            object_len,
            notifier,
            generation,
        };
        let replace = self.maps.iter().position(|m| {
            m.active && m.owner == owner && m.client == client && m.memory == memory && m.va == va
        });
        if let Some(i) = replace {
            self.maps[i] = fresh;
            return true;
        }
        let vacant = self.maps.iter().position(|m| !m.active);
        match vacant {
            Some(i) => {
                self.maps[i] = fresh;
                true
            }
            None => false,
        }
    }

    /// Retires every mapping of one object `(owner, client, memory)` — its
    /// unmap or free. Equal handle values in other clients are untouched.
    pub fn retire(&mut self, owner: u64, client: u32, memory: u32) -> usize {
        let mut retired = 0usize;
        for m in self.maps.iter_mut() {
            if m.active && m.owner == owner && m.client == client && m.memory == memory {
                *m = KernelMap::EMPTY;
                retired += 1;
            }
        }
        retired
    }

    /// Retires exactly one mapping `(owner, client, memory, va)`.
    pub fn retire_va(&mut self, owner: u64, client: u32, memory: u32, va: u64) -> bool {
        for m in self.maps.iter_mut() {
            if m.active
                && m.owner == owner
                && m.client == client
                && m.memory == memory
                && m.va == va
            {
                *m = KernelMap::EMPTY;
                return true;
            }
        }
        false
    }

    /// Visits the VA of every confirmed notification surface.
    pub fn publish(&self, mut f: impl FnMut(u64)) {
        for m in self.maps.iter() {
            if m.is_notify_surface() {
                f(m.va);
            }
        }
    }

    /// The first confirmed notification surface owned by `client`, if any.
    pub fn first_notifier(&self, client: u32) -> Option<KernelMap> {
        self.maps
            .iter()
            .copied()
            .find(|m| m.client == client && m.is_notify_surface())
    }

    /// Visits exactly one confirmed notification surface owned by `client`.
    /// The emulated engine has no channel-to-surface binding (that needs the
    /// notifier method stream), so it must not write every qualifying surface.
    pub fn publish_client(&self, client: u32, mut f: impl FnMut(u64)) {
        if let Some(m) = self
            .maps
            .iter()
            .find(|m| m.client == client && m.is_notify_surface())
        {
            f(m.va);
        }
    }

    /// True when `(owner, client, memory)` names a confirmed notifier surface.
    pub fn is_notifier_mapping(&self, owner: u64, client: u32, memory: u32) -> bool {
        self.maps.iter().any(|m| {
            m.active
                && m.owner == owner
                && m.client == client
                && m.memory == memory
                && m.is_notify_surface()
        })
    }

    /// True when `(owner, client, memory, va, generation)` names the exact
    /// confirmed notifier surface a pending edge cached. A remap of the same
    /// identity has a different generation and does not match.
    pub fn is_notifier_generation(
        &self,
        owner: u64,
        client: u32,
        memory: u32,
        va: u64,
        generation: u64,
    ) -> bool {
        generation != 0
            && self.maps.iter().any(|m| {
                m.active
                    && m.owner == owner
                    && m.client == client
                    && m.memory == memory
                    && m.va == va
                    && m.generation == generation
                    && m.is_notify_surface()
            })
    }

    /// True when `(owner, client, memory, va)` names a confirmed notifier surface.
    pub fn is_notifier_va(&self, owner: u64, client: u32, memory: u32, va: u64) -> bool {
        self.maps.iter().any(|m| {
            m.active
                && m.owner == owner
                && m.client == client
                && m.memory == memory
                && m.va == va
                && m.is_notify_surface()
        })
    }

    /// Retires every mapping created through `owner` (file lifetime).
    pub fn retire_owner(&mut self, owner: u64) -> usize {
        let mut retired = 0usize;
        for m in self.maps.iter_mut() {
            if m.active && m.owner == owner {
                *m = KernelMap::EMPTY;
                retired += 1;
            }
        }
        retired
    }

    /// Retires every mapping owned by `client` when its root is freed. Returns
    /// the number of records dropped.
    pub fn retire_client(&mut self, client: u32) -> usize {
        let mut retired = 0usize;
        for m in self.maps.iter_mut() {
            if m.active && m.client == client {
                *m = KernelMap::EMPTY;
                retired += 1;
            }
        }
        retired
    }

    /// Number of confirmed notification surfaces currently registered.
    pub fn notifier_count(&self) -> usize {
        self.maps.iter().filter(|m| m.is_notify_surface()).count()
    }

    /// Number of live records (any role).
    pub fn active_count(&self) -> usize {
        self.maps.iter().filter(|m| m.active).count()
    }

    /// The live record stored at storage index `index` (diagnostics only).
    pub fn entry(&self, index: usize) -> Option<KernelMap> {
        if index >= SLOTS {
            return None;
        }
        let m = self.maps[index];
        if m.active {
            Some(m)
        } else {
            None
        }
    }

    /// The live record for `va`, if any.
    pub fn get(&self, va: u64) -> Option<KernelMap> {
        self.maps.iter().copied().find(|m| m.active && m.va == va)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const OWNER: u64 = 0x51ee_0000_0000_0001;

    /// Models the kernel publisher: writes DONE into slots `0..=16` of the VA.
    fn publish_words(maps: &KernelMaps<8>, page: &mut [u8]) {
        let base = page.as_ptr() as usize;
        maps.publish(|va| {
            let start = (va as usize)
                .checked_sub(base)
                .expect("publisher targets this page");
            for slot in 0..=NOTIFY_SLOT_MAX {
                let at = start + (slot * NOTIFY_SLOT_STRIDE) as usize;
                page[at..at + 4].copy_from_slice(&NOTIFY_DONE.to_ne_bytes());
            }
        });
    }

    #[test]
    fn ordinary_4k_mapping_is_never_published() {
        let mut maps: KernelMaps<8> = KernelMaps::default();
        let mut page = [0u8; 0x1000];
        let va = page.as_ptr() as u64;
        assert!(maps.register(OWNER, 0x1000, 0, 7, va, 0x1000, 0x1000, false));
        assert_eq!(maps.notifier_count(), 0);
        publish_words(&maps, &mut page);
        assert!(
            page.iter().all(|&b| b == 0),
            "ordinary 4 KiB mapping was modified"
        );
    }

    #[test]
    fn two_clients_same_handle_do_not_collide() {
        let mut maps: KernelMaps<8> = KernelMaps::default();
        let a = [0u8; NOTIFY_SURFACE_BYTES as usize];
        let mut b = [0u8; NOTIFY_SURFACE_BYTES as usize];
        // Same owner and memory handle value, different clients.
        assert!(maps.register(
            OWNER,
            0x1000,
            0,
            7,
            a.as_ptr() as u64,
            NOTIFY_SURFACE_BYTES,
            NOTIFY_SURFACE_BYTES,
            true
        ));
        assert!(maps.register(
            OWNER,
            0x2000,
            0,
            7,
            b.as_ptr() as u64,
            NOTIFY_SURFACE_BYTES,
            NOTIFY_SURFACE_BYTES,
            true
        ));
        assert_eq!(maps.active_count(), 2);
        // Retiring client 0x1000's object must not touch client 0x2000's.
        assert_eq!(maps.retire(OWNER, 0x1000, 7), 1);
        publish_words(&maps, &mut b);
        assert!(
            a.iter().all(|&x| x == 0),
            "retired client's page was modified"
        );
        assert_eq!(u32::from_ne_bytes(b[0..4].try_into().unwrap()), NOTIFY_DONE);
        assert_eq!(maps.get(a.as_ptr() as u64), None);
    }

    #[test]
    fn unmap_retires_only_the_matching_mapping() {
        let mut maps: KernelMaps<8> = KernelMaps::default();
        let first = [0u8; NOTIFY_SURFACE_BYTES as usize];
        let mut second = [0u8; NOTIFY_SURFACE_BYTES as usize];
        let va1 = first.as_ptr() as u64;
        let va2 = second.as_ptr() as u64;
        assert!(maps.register(
            OWNER,
            0x1000,
            0,
            7,
            va1,
            NOTIFY_SURFACE_BYTES,
            NOTIFY_SURFACE_BYTES,
            true
        ));
        assert!(maps.register(
            OWNER,
            0x1000,
            0,
            7,
            va2,
            NOTIFY_SURFACE_BYTES,
            NOTIFY_SURFACE_BYTES,
            true
        ));
        assert_eq!(maps.active_count(), 2);
        assert!(maps.retire_va(OWNER, 0x1000, 7, va1));
        assert_eq!(maps.get(va1), None);
        assert!(maps.get(va2).is_some());
        publish_words(&maps, &mut second);
        assert!(first.iter().all(|&x| x == 0));
        // The object's free retires what is left.
        assert_eq!(maps.retire(OWNER, 0x1000, 7), 1);
        assert_eq!(maps.notifier_count(), 0);
    }

    #[test]
    fn remapped_surface_has_a_new_generation() {
        let mut maps: KernelMaps<8> = KernelMaps::default();
        let va = 0x1000_2000;
        assert!(maps.register(
            OWNER,
            0x1000,
            0,
            7,
            va,
            NOTIFY_SURFACE_BYTES,
            NOTIFY_SURFACE_BYTES,
            true
        ));
        let first = maps.get(va).expect("registered").generation;
        assert!(maps.is_notifier_generation(OWNER, 0x1000, 7, va, first));
        assert_eq!(maps.retire(OWNER, 0x1000, 7), 1);
        assert!(!maps.is_notifier_generation(OWNER, 0x1000, 7, va, first));
        // The same identity registered again must not validate the old edge.
        assert!(maps.register(
            OWNER,
            0x1000,
            0,
            7,
            va,
            NOTIFY_SURFACE_BYTES,
            NOTIFY_SURFACE_BYTES,
            true
        ));
        let second = maps.get(va).expect("re-registered").generation;
        assert_ne!(first, second);
        assert!(!maps.is_notifier_generation(OWNER, 0x1000, 7, va, first));
        assert!(maps.is_notifier_generation(OWNER, 0x1000, 7, va, second));
    }

    #[test]
    fn map_length_alone_is_not_a_surface() {
        let mut maps: KernelMaps<8> = KernelMaps::default();
        // A big mapping of a small ordinary object: not a surface.
        assert!(maps.register(OWNER, 0x1000, 0, 7, 0x1000_1000, 0x4200, 0x1000, true));
        // A small mapping of a surface-sized object cannot cover it either.
        assert!(maps.register(OWNER, 0x1000, 0, 8, 0x2000_2000, 0x1000, 0x4200, true));
        assert_eq!(maps.notifier_count(), 0);
    }

    #[test]
    fn full_size_ordinary_mapping_is_not_a_notifier() {
        // The same 0x4200 bytes and mapping length as a surface, but the object
        // was not allocated as a notifier: publication must not touch it.
        let mut maps: KernelMaps<8> = KernelMaps::default();
        let mut page = [0u8; NOTIFY_SURFACE_BYTES as usize];
        let va = page.as_ptr() as u64;
        assert!(maps.register(
            OWNER,
            0x1000,
            0,
            7,
            va,
            NOTIFY_SURFACE_BYTES,
            NOTIFY_SURFACE_BYTES,
            false
        ));
        assert_eq!(maps.notifier_count(), 0);
        publish_words(&maps, &mut page);
        assert!(page.iter().all(|&b| b == 0));
    }

    #[test]
    fn table_full_is_reported() {
        let mut maps: KernelMaps<2> = KernelMaps::default();
        assert!(maps.register(OWNER, 1, 0, 7, 0x1000, 0x1000, 0x1000, false));
        assert!(maps.register(OWNER, 1, 0, 8, 0x2000, 0x1000, 0x1000, false));
        assert!(!maps.register(OWNER, 1, 0, 9, 0x3000, 0x1000, 0x1000, false));
        // Re-registering an existing identity still works when full.
        assert!(maps.register(OWNER, 1, 0, 7, 0x1000, 0x1000, 0x1000, false));
    }
}
