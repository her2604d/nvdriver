//! Typed capability evidence for prospective hardware composition (refs #1034).
//! This is a host-tested, no_std data contract. It does not probe hardware,
//! choose firmware, change dispatch, or certify caller-supplied evidence.

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ComponentKind {
    Memory,
    Scheduler,
    Compute,
    Graphics,
    Media,
    Display,
    Copy,
    PowerThermal,
    Firmware,
    InterruptReset,
    Interconnect,
    /// Explicit namespace and identifier; no wildcard or implicit fallback.
    Extension {
        namespace: u32,
        kind: u32,
    },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ComponentId {
    pub kind: ComponentKind,
    pub instance: u32,
}

/// Version of a declared component interface, not a firmware release or class ID.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct InterfaceVersion {
    pub major: u16,
    pub minor: u16,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Requirement {
    pub component: ComponentId,
    /// Exact equality only. Broader compatibility needs a separately evidenced contract.
    pub version: InterfaceVersion,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Contract<'a> {
    pub component: ComponentId,
    pub version: InterfaceVersion,
    pub requires: &'a [Requirement],
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Activation {
    Disabled,
    Enabled,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Qualification {
    Unqualified,
    Offline,
    /// Caller asserts physical evidence for this exact device/interface context.
    /// This value alone is not independent verification.
    Physical,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Capability {
    /// No authoritative observation of presence or absence.
    Unknown,
    /// Authoritative evidence that the component is absent or unavailable in silicon.
    Absent,
    /// Observed present; implementation status has not been established.
    Discovered,
    /// Implementation exists, but compatibility for this device is not established.
    Implemented,
    /// Compatibility has been established for the declared interface/context.
    Compatible {
        activation: Activation,
        qualification: Qualification,
    },
}

impl Capability {
    /// Activation and physical qualification are distinct. A qualified engine
    /// can be disabled; an enabled engine is not necessarily physically qualified.
    pub const fn enabled(self) -> bool {
        matches!(
            self,
            Self::Compatible {
                activation: Activation::Enabled,
                ..
            }
        )
    }

    pub const fn physically_qualified(self) -> bool {
        matches!(
            self,
            Self::Compatible {
                qualification: Qualification::Physical,
                ..
            }
        )
    }

    pub const fn compatible(self) -> bool {
        matches!(self, Self::Compatible { .. })
    }
}

impl Contract<'_> {
    pub fn matches(&self, requirement: Requirement) -> bool {
        self.component == requirement.component && self.version == requirement.version
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ID: ComponentId = ComponentId {
        kind: ComponentKind::Compute,
        instance: 0,
    };
    const V: InterfaceVersion = InterfaceVersion { major: 1, minor: 2 };

    #[test]
    fn unknown_and_absent_are_distinct_and_never_usable() {
        assert_ne!(Capability::Unknown, Capability::Absent);
        for state in [
            Capability::Unknown,
            Capability::Absent,
            Capability::Discovered,
            Capability::Implemented,
        ] {
            assert!(!state.enabled());
            assert!(!state.compatible());
            assert!(!state.physically_qualified());
        }
    }

    #[test]
    fn activation_does_not_imply_physical_qualification() {
        let state = Capability::Compatible {
            activation: Activation::Enabled,
            qualification: Qualification::Offline,
        };
        assert!(state.enabled());
        assert!(state.compatible());
        assert!(!state.physically_qualified());
    }

    #[test]
    fn qualified_component_can_be_disabled() {
        let state = Capability::Compatible {
            activation: Activation::Disabled,
            qualification: Qualification::Physical,
        };
        assert!(!state.enabled());
        assert!(state.physically_qualified());
    }

    #[test]
    fn requirements_match_exact_interface_and_instance() {
        let c = Contract {
            component: ID,
            version: V,
            requires: &[],
        };
        assert!(c.matches(Requirement {
            component: ID,
            version: V
        }));
        assert!(!c.matches(Requirement {
            component: ID,
            version: InterfaceVersion { major: 1, minor: 3 }
        }));
        assert!(!c.matches(Requirement {
            component: ID,
            version: InterfaceVersion { major: 2, minor: 2 }
        }));
        assert!(!c.matches(Requirement {
            component: ComponentId { instance: 1, ..ID },
            version: V
        }));
    }

    #[test]
    fn extensions_do_not_alias_existing_or_other_namespace_components() {
        let a = ComponentId {
            kind: ComponentKind::Extension {
                namespace: 1,
                kind: 1,
            },
            instance: 0,
        };
        let b = ComponentId {
            kind: ComponentKind::Extension {
                namespace: 2,
                kind: 1,
            },
            instance: 0,
        };
        let c = Contract {
            component: a,
            version: V,
            requires: &[],
        };
        assert!(!c.matches(Requirement {
            component: b,
            version: V
        }));
        assert!(!c.matches(Requirement {
            component: ID,
            version: V
        }));
    }
}
